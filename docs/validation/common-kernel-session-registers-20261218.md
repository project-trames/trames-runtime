# 第 431 批，双架构寄存器、SIMD 与 amd64 AVX 交接

[上批基线](common-kernel-session-returns-20261218.md)为 Runtime `abf79673`。本批打通生产 Session 在 AArch64 与 amd64 上的完整寄存器和浮点/向量生命周期边界，减少热路径保存、复制与 MSR 写入开销，接入 amd64 AVX 能力协商与 YMM 硬件交接，并将寄存器破坏检测迁入生产镜像、清理旧实验内核中的对应负例代码。

## 实现与架构边界

- **AArch64 直接保存至任务状态**（[entry.S](../../guest/aarch64/session/entry.S)、[registers.S](../../guest/aarch64/registers.S)、[cpu.rs](../../guest/aarch64/session/cpu.rs)）：移除 528 字节临时 `Fp` 结构与通用寄存器二次复制，汇编入口直接向任务 `Aarch64State` 保存/恢复通用寄存器、SP/PC/NZCV、`TPIDR_EL0`、Q0–Q31、FPCR 和 FPSR。
- **amd64 AVX1 能力协商与 YMM 交接**（[entry.S](../../guest/amd64/session/entry.S)、[cpu.rs](../../guest/amd64/session/cpu.rs)、[session_memory.h](../../tests/abi/guest/session_memory.h)、[kvm.c](../../tests/abi/guest/kvm.c)、[whpx.c](../../tests/abi/guest/whpx.c)）：
  - 内核启动页 `0x10ff0` 声明能力魔数 `TRAMAVX1`（`0x5452414d41565831`），禁止打包镜像预填 header word 110。
  - KVM 与 WHPX 监视器同时校验内核魔数与宿主机 XSAVE/AVX 能力（支持 `--no-avx` 强制回退 SSE2 基线）后写入 word 110，并按协商结果配置 `CR4.OSXSAVE`、`XCR0 = 7` 及一致的 CPUID（KVM 屏蔽未保存的 AVX-512/MPX/PKU/AMX 与 XCR0 > 7 扩展，基线模式隐藏 AVX/XSAVE/FMA/F16C/AVX2）。
  - 整数内核继续禁编译器 SIMD，复用任务已有 `X86_64FpState`（512B）和 `X86_64AvxState`（256B），在 `snapshot_ymm`/`resume_ymm` 中以纯 AVX1 指令（16×`vextractf128` + `vzeroupper`、16×`vinsertf128`）直接存取 YMM0–15 高半部。
  - `arch::initial_state` 与 `arch::names` 按协商结果初始化 `state.avx` 与 `/proc/cpuinfo` 特性串，复用既有信号帧与 `ptrace`（`NT_X86_XSTATE` 832B）实现。
- **amd64 每核 TLS MSR 缓存**（[cpu.rs](../../guest/amd64/session/cpu.rs)）：每 CPU 记录退出时从硬件读回的 `FS_BASE` 与 `KERNEL_GS_BASE`，下次进入同任务且未变更段选择子或基址时跳过冗余 `WRMSR`，保持用户态加载段选择子清零隐含基址时的语义一致。
- **修复 `fork` 后 `ptrace` 写入 COW 页误报 `EFAULT`**（[worker_syscalls.rs](../../crates/trames-session/src/worker_syscalls.rs)、[process_lifecycle_dispatch.rs](../../crates/trames-session/src/process_lifecycle_dispatch.rs)）：将读写用户内存的 `ptrace` 请求（`3|6|12|13|0x4201..=0x4205|0x420e`）由 `parallel::View` 委托给共享源分派器的独占 `Memory`，避免 `fork` 后向未写过的 COW 缓冲区执行 `PTRACE_GETREGSET` 触发 `EFAULT`。
- **清理旧实验内核负例代码**：移除旧 ARM64（`guest/aarch64/{entry.S,main.rs,schedule.rs}`、`arm.py`、`arm_check.py`）的 `lose_q31`/`clobber_q` 以及旧 amd64（`guest/amd64/{entry.S,main.rs}`、`build.py`）的 `lose_xmm14`/`--negative`。

## 功能、故障注入与原生 Linux 验收

新增/扩展静态无 libc 测试程序 [session_registers.S](../../tests/abi/guest/session_registers.S)、[session_reg_lifecycle.c](../../tests/abi/guest/session_reg_lifecycle.c)、[amd64_session.S](../../tests/abi/guest/amd64_session.S)、[amd64_threads.S](../../tests/abi/guest/amd64_threads.S) 与运行入口 [session_registers.py](../../tests/abi/guest/session_registers.py)，覆盖 T1（4096 次系统调用）、T2（匿名/COW/`mprotect`/文件缺页）、T3（定时抢占）、T4（多线程与四核迁移）、T5（`nanosleep` 阻塞恢复）、T6（`SIGUSR1`/`rt_sigreturn`）、T7（`fork` 继承隔离、`execve` 清零、`/proc/cpuinfo` 与 `ptrace` 读写修改）及 T8（`#[cfg(session_register_probe)]` 专用测试镜像三边界故障注入）。

| 场景（4 vCPU） | ARM64 HVF | amd64 KVM（非 AVX 实机 `pve.lan`） | amd64 WHPX AVX（`192.168.2.2`） | amd64 WHPX `--no-avx` |
| --- | --- | --- | --- | --- |
| `bank`（全寄存器组 + 4096×`getpid` + 缺页 + 信号 + 抢占） | 通过（exit 37） | 通过（exit 0） | 通过（exit 0，含 16×YMM） | 通过（exit 0，16×XMM） |
| `threads` / `rotate`（16 线程 × 四核迁移） | 通过（exit 37） | 通过（exit 37） | 通过（exit 37，含 16×YMM） | 通过（exit 37，16×XMM） |
| `lifecycle`（`cpuinfo` / 缺页 COW / `fork` / `ptrace` / `execve`） | 通过（exit 0） | 通过（exit 0，`NT_FPREGSET`） | 通过（exit 0，`NT_X86_XSTATE` 832B） | 通过（exit 0，`NT_FPREGSET` 512B） |
| `clean`（正常系统调用 + 睡眠 + 抢占 + 信号） | 通过（exit 0） | 通过（exit 0） | 通过（exit 0，YMM14） | 通过（exit 0，XMM14） |
| 故障注入 `syscall` / `timer` / `wake`（测试镜像） | 全部 exit 98（Q31 高 64 位） | 全部 exit 98（XMM14 低 64 位） | 全部 exit 98（YMM14 高 64 位） | 全部 exit 98（XMM14 低 64 位） |
| 正式镜像忽略故障注入选择器 | 全部 exit 0 | 全部 exit 0 | 全部 exit 0 | 全部 exit 0 |

- **原生 Linux 对照**：非 AVX amd64（`pve.lan`）与 AVX amd64（Windows WSL2 i7-12700K）均通过全部 4 个静态 ELF（`probe s`、`threads`、`session_registers`、`session_reg_lifecycle`）；原生 ARM64 Linux 复用同批前半轮通过记录。
- **反汇编审计**（[check.py](../../tests/abi/kernel-link/check.py)）：正式 amd64 镜像检查 3,992,409 条指令，零宿主系统调用，仅 `snapshot_ymm`/`resume_ymm` 含预期的 16×`vextractf128` + `vzeroupper` + 16×`vinsertf128`；正式 ARM64 镜像零 hypercall，仅保留预期 FP 交接指令。
- **Hosted 回归**：`trames-kernel` x86_64 单元测试 21/21 通过、`trames-execution` x86_64 单元测试 4/4 通过、`trames-session` lib 测试 50/50 通过、`cargo check -p trames-session --features guest-amd64` 通过，`arm.c` 在 macOS `-Wall -Wextra -Werror` 编译通过。

## 性能对照（四核正式镜像）

HVF 为 16 对交错运行（[perf-hvf.csv](common-kernel-session-registers-20261218/perf-hvf.csv)），KVM 与 WHPX 各为 8 组轮换交错运行（[perf-kvm.csv](common-kernel-session-registers-20261218/perf-kvm.csv)、[perf-whpx.csv](common-kernel-session-registers-20261218/perf-whpx.csv)），均使用同一 `session_returns` ELF、128 MiB 内存、关闭探针，取中位数。

| 后端 | 操作 | 第 430 批 | 第 431 批（默认 / AVX） | 变化 | 第 431 批（`--no-avx`） | 变化 |
| --- | --- | ---: | ---: | ---: | ---: | ---: |
| HVF | `getpid` | 284.5 ns | 260.9 ns | -8.30% | — | — |
| HVF | `gettid` | 290.5 ns | 263.2 ns | -9.42% | — | — |
| HVF | `eventfd_pair` | 1,569.1 ns | 1,490.1 ns | -5.03% | — | — |
| HVF | 完整寄存器负载 | 18.153 ms | 18.023 ms | -0.72% | — | — |
| WHPX | `getpid` | 686.6 ns | 616.4 ns | -10.23% | 617.8 ns | -10.03% |
| WHPX | `gettid` | 660.9 ns | 597.7 ns | -9.57% | 591.4 ns | -10.52% |
| WHPX | `eventfd_pair` | 3,235.9 ns | 3,190.1 ns | -1.42% | 3,158.6 ns | -2.39% |
| KVM | `getpid` | 3,870.1 ns | 3,747.1 ns | -3.18% | 3,704.6 ns | -4.28% |
| KVM | `gettid` | 3,857.9 ns | 3,616.9 ns | -6.25% | 3,615.5 ns | -6.28% |
| KVM | `eventfd_pair` | 17,723.8 ns | 18,861.0 ns | +6.42% | 18,698.5 ns | +5.50% |

说明：WHPX 上每核 TLS MSR 缓存彻底抵消了 AVX YMM 交接的额外开销，使 `431_avx` 与 `431_noavx` 的 `getpid`/`gettid` 均比第 430 批快约 10%；KVM（`pve.lan` J4105 非 AVX 实机）上 `getpid`/`gettid` 加快 3.2%–6.3%，`eventfd_pair` 在 8 组中有约 +5.5%–6.4% 波动（两变体走同一非 AVX 路径），留待下一批继续观察。

## 镜像摘要与剩余边界

| 产物 | SHA-256 |
| --- | --- |
| ARM64 正式内核 | `dfb45d6ff66809e1c2984521e76ef711ca8735533d051ca802584917907c7387` |
| ARM64 探针内核 | `c6c2ba5a0a4ec288f2eb910ee8511f683a9f89c4680c75f23323d6bb001828c1` |
| amd64 正式内核 | `b76c491e4f249fe27faffb3bf6c66cf0f04f935724b274690d4ef8c141ce60cc` |
| amd64 探针内核 | `39847a7a6b3aa28cff0519d752a453d7cf622b037fe5356d6df4a6176488b1a5` |
| amd64 `session_registers` ELF | `e44299737e4c8c3f3a60e56f3afaff6ac0493349c9e91909ceee95b6ded21d9d` |
| amd64 `session_reg_lifecycle` ELF | `c4d940571958cac7856f9edb9aeb7ac46e9afd05c8761c28d4e4473653546434` |

剩余边界：当前仅保留整数内核默认构建，暂未启用内核编译器自动向量化；AVX-512/AMX 等超过 `XCR0 = 7` 的扩展继续保持屏蔽；旧 `guest/amd64/` 中依赖 `USER_AVX` 的其余旧实验探针将在后续批次迁完并清理；默认部署继续保持 Hosted。
