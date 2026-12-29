# `trames-jit-v2` 架构设计：面向 Android AArch64 的同构直通与 Fastmem 执行引擎

## 2026 年 12 月 30 日更新　多进程窗口复用

当前实现以[窗口分配](../../crates/trames-memory/src/fastmem.rs)、[执行租约](../../crates/trames-jit-v2/src/native/shared.rs)与[地址翻译](../../crates/trames-jit-v2/src/native/emit.rs)为准。下方早期 RFC 中的整窗对齐和 `bfxil` 属于旧方案。真机启动、按进程数轮换和指针链数据见[验证记录](../validation/jit-v2-arena-20261230.md)。

* JIT v2 保留完整的 16 GiB 窗口和两端各 64 KiB 的保护区。窗口基址只需按 2 MiB 对齐，减少地址空洞，也保留大页对齐。申请期间，临时对齐空间一起计入宿主虚拟地址预算。guest 的物理内存额度仍按页和块独立计费。
* 对新的普通访存基址先检查位 34 至 55，再把 guest 寄存器加到 `x27`。Linux AArch64 的用户态数据访问支持[忽略地址顶字节](https://docs.kernel.org/arch/arm64/tagged-pointers.html)。若宿主报告 [HWCAP2_MTE](https://docs.kernel.org/arch/arm64/memory-tagging-extension.html)，发射器先显式提取低 34 位。寄存器写入会清除原有的范围证明，控制流汇合点丢弃额外的直线代码证明。每次实际访存仍受保护区和映射权限约束。
* 同一地址空间的 worker 在整个执行期间持有窗口。只有缺少窗口时才考虑回收。Android 上超过常驻目标后，优先复用上次借出距今至少 32 ms 且已无人使用的最老窗口，同时释放已冷却的多余窗口。无合格窗口时可以暂时扩容。没有定时扫描线程，32 ms 也不保证到期立即释放。
* 达到硬上限或新映射内存不足时，可以复用更近的空闲窗口。此时借到窗口的地址空间要等到第二次使用才提升保留优先级。回收时仍以久未使用的窗口为先。若所有候选都在最近 32 ms 内使用过，先选尚未提升的窗口，同级按上次借出时间从早到晚选择。这样能缓解工作集刚超出容量时每次都淘汰下一个进程的问题。
* 回收前在原地址空间的锁内核对时间戳和持有者。页和代码缓存归原地址空间所有，窗口复用前清掉旧别名并交还直存数据。向启用 Fastmem 的并行视图交接时，先放下本地软件 MMU 的访问缓存，避免页改用硬件存储后仍从旧地址读取。

## 2026 年 12 月 29 日更新　私有匿名页的顺序首次访问

Linux 和 Android AArch64 的 4 KiB 宿主页路径支持[按块投影与窗口主存储](../validation/jit-v2-anon-20261229.md)。16 KiB 宿主页、普通软件读零页、文件、共享映射和可执行数据保持各自的准入路径。下面早期 RFC 中逐页投影的描述适用于没有取得块授权的访问。

1. [JIT 的扫描检测](../../crates/trames-jit-v2/src/native/fastmem_scan.rs)在每个分片内分别跟踪正向或反向的读、写缺页。读缺页必须先按原读权限准入并获得已计费、能直接写的私有页，才能开始训练。第 3 页先尝试覆盖 16 页，走到授权边缘才扩到 64 页。持续扫到下一个 2 MiB 区域的边缘，最多覆盖一个完整区域。发现以空洞分隔的短串后，下一串多确认一页。相邻分片只用非阻塞提示，提示不能授予权限。
2. [原地址空间](../../crates/trames-memory/src/anonymous/fastmem_block.rs)在映射读作用域内确认同一私有匿名 RW 区间。请求在区域边界、VMA 末端、已有页、已有范围、正在准备的区间和剩余额度处截断。局部和总额都按完整授权长度付费。未实际访问的邻页也会占用 guest 额度。发布竞争失败时回退到原有逐页路径。
3. [存储所有权](../../crates/trames-memory/src/fastmem_run.rs)按块管理。短块从共享 Slab 取一段连续槽并建立一次别名。至少 256 KiB 的块用 `mprotect` 放开窗口内原有的零填充匿名映射。Slab 只保留退回所需的空槽。完整对齐的 2 MiB 块向内核提示可以使用透明大页。是否分配大页以及内核怎样处理缺页由宿主决定。
4. 已生成的普通访存直接使用窗口。短的检查式 CPU 操作数只有在一个活动块内才能直接读写。跨块写先固定两端，任一端不可用就交回整条指令。需要稳定页身份的借用、软件独占、共享和写时复制会先撤销块授权。直接存储先禁止写入，再复制到保留的 Slab 槽。整块丢弃无需复制，部分释放按页交还额度。回收窗口前必须撤掉所有授权。

可执行页的数据读走单独的准入路径。不可变常量有独立的指令身份。对可能包含代码的 RX 私有页，先让加载器通过检查式访问读数据，包括尚未载入的文件页。4 KiB 宿主上，普通私有页累计 4,096 次读准入、已有指令观察者的页累计 32,768 次读准入后，才尝试按已有硬件导出协议撤销证明、建立只读 Slab 镜像。热度只是提示，竞争可能推迟投影。失去证明的指令仍然要在原有校验点核对。可写代码、大宿主页中的可变 RX 页继续走检查式访问。

[外部映射的只读投影](../../crates/trames-memory/src/fastmem_storage.rs)先在 CPU 窗口外临时建立一个宿主页的别名，将它设为只读，再克隆到 CPU 窗口。即使原映射可写，已运行的其他线程也不会短暂得到写权限。导入存储仍由原提供方持有，原有宿主借用与软件独占协议会撤销这些别名。

## 早期设计及阶段记录

> **2026 年 12 月 26 日性能冲刺**　[P0 至 P14 的实现、成绩与未达目标](../validation/jit-v2-sprint-20261226.md)记录了共享执行、任务栈边界、短路径拼接和代码发布的变化。P14 保留 25 个常驻寄存器、7 个冷槽和原跳板 ABI。Android 的 16 KiB 页覆盖仍限于布局测试，产品默认后端未变。

> **状态**：设计草案（RFC）
> **实现进度**（2026-12-05）：已实现 M2 的私有链接执行主干、RW LinkSlot、RAS、worker 私有 IBTC、回边 Safepoint 和 16 GiB 进程布局；性能门禁尚未全部通过，M3 共享执行主干已落地但完整验收未完成，M4 已完成旧源码与开关清理，Android 产品切流和真机验收待完成。清理记录见 [M4 清理](../validation/jit-v2-m4-cleanup-20261205.md)。M3 的共享 Arena/代码缓存、标量原子、撤销唤醒及并发压力记录见 [M3 共享执行](../validation/jit-v2-m3-shared-20261205.md)。slab/撤销竞态、直接跳转、局部基址证明和热点指令的最新实测见 [M2 热路径修复](../validation/jit-v2-m2-hotpaths-20261205.md)；持久 Fastmem、epoch 链接与无计数热回边的修复见 [M2 生命周期修复](../validation/jit-v2-m2-residency-20261205.md)，初始范围与实测见 [M2 实现记录](../validation/jit-v2-m2-20261205.md)，M1 基线见 [首批实现记录](../validation/jit-v2-bootstrap-20261205.md)。以下性能数字仍是目标，不能视作当前实现的测量结果。
> **真机进展**（2026-12-05）：moto X40 / 4 KiB / SELinux Enforcing 已通过 30 原生单测、35 差分及独立非 debuggable App UID 的 Fastmem、Alpine Session/gzip smoke；[证据与边界](../validation/jit-v2-android-device-20261205.md)。16 KiB 与正式 Android 产品切流仍待验收。 同机速度：3,677,216 字节 gzip 为 571.1 ms / 2.167× native，目标尚未通过；[真机速度与方法](../validation/jit-v2-android-speed-20261205.md)。
> **实现目录**：`runtime/crates/trames-jit-v2`；旧 `runtime/crates/trames-jit` 已在 M4 清理阶段移除。
> **定位与平台矩阵**：
> - **唯一生产目标**：**Android AArch64**（无 root / 无 `/dev/kvm` 的标准 Android App 沙箱，兼容 4 KiB 与 Android 15+ 16 KiB 宿主页、39-bit / 48-bit VA、SELinux W^X 与 ART 信号链）。
> - **开发与 CI 宿主机**：Linux AArch64（仅用于本地开发、差错测试、TSan 与基准验证；Linux AArch64 生产环境走 **KVM**）。
> - **其他平台**：macOS 走 HVF、iPadOS 走 `trames-interpreter`、x86_64 走 KVM/WHPX；均通过 `cfg` 静态隔离，不链接任何可执行代码生成模块。

---

## 1. 背景与动机

### 1.1 现有 `trames-jit` 的结构性瓶颈

现有 `trames-jit` 经过多个阶段的增量演化，代码量已膨胀至约 **33,100 行**，但仍然存在 5 个难以通过局部补丁根治的架构问题：

1. **五套并存的编译与执行子系统**：crate 内同时维护 Legacy 非驻留块 JIT（`native.rs` / `MixedFrame` / `abi_class = 0/1/2`）、Pinned 块 JIT（`pinned.rs`）、Region CFG + `SpanCache` + `RegMap`（`region.rs` / `pinned_registers.rs`）、独立 Affine Loop Tracer（`affine_loop.rs`）以及 `exclusive.rs` / `mops.rs`。每次新增优化都必须在多套路径之间重复处理 ABI、重定位和回退边界。
2. **每条访存代价过高**：未命中特化 span/affine 的普通 `ldr`/`str` 每次需执行 **11–14 条宿主指令 + 1 次 Soft-TLB L1 访存 + 1 个条件分支**。在 `gzip` 这类指针追踪与多分支负载中，特化覆盖率低，实测 3.67 MiB 仍停留在 **2.64x–2.67x native**（见 `jit-35c-20261130.md`、`jit-35d-20261130.md`）。
3. **多线程/共享模式内联 64B Stripe 锁**：共享 VM 的标量访存每条都要做原子争抢/释放 64B region stripe bit，导致 `cold-registers / guarded` 退化至 **14.8x native**。
4. **冷寄存器选型违背 AAPCS64**：旧 ABI 将 `x24..x28` 划为永久冷寄存器，而 C/Rust 编译器恰恰将循环变量与热基址集中在 callee-saved 的 `x19..x28`。
5. **控制流缺乏直接修补与 RAS 借用，且代码缓存按线程私有**：块间跳转每次查 `links` 表间接分支，`bl`/`ret` 退化为 512-slot IBTC 查表，无法利用 CPU 硬件 Return Address Stack (RAS)；多线程重复编译同一可执行文件，浪费 CPU、RSS 与 I-Cache。

### 1.2 设计目标与非目标

#### 目标

- **专注 Android AArch64 → AArch64 同构翻译**：充分利用源/宿指令集一致的优势，直接重写寄存器号与访存模板，不做重型 SSA IR 优化器；把 Android 特有约束（39-bit VA、16 KiB 页、SELinux 禁可执行 `memfd`、W^X、ART `SIGSEGV` 链、`x18` Shadow Call Stack）作为一等设计前提，而非事后降级路径。
- **支持 Fastmem Arena**：借助 `trames-kernel` 掌控 guest 虚拟地址分配的能力，将 99.9% 的普通访存降为 **1–4 条纯寄存器 ALU + 硬件直访**，多线程共享内存直接利用宿主 ARM 硬件原子性与弱内存序，彻底移除 per-access 64B stripe 锁。
- **极简代码规模与清晰边界**：核心实现控制在 **5,000–7,000 行**；只有一套执行 ABI、一套强类型汇编器、一套块缓存模型；精确单步与极冷门指令交由 `trames-interpreter` 兜底。
- **量化性能目标**（同源基准对照，Linux AArch64 CI 回归 + Android AArch64 真机验证）：
  - 单线程 `gzip 3.67 MiB`：从 **2.67x native** 降至 **≤ 1.35x native**；
  - 单线程典型微基准（标量/访存/冷寄存器）：**1.00x–1.25x native**；
  - 多线程共享模式（`guarded` / `readonly`）：从 **14.8x native** 降至 **≤ 1.30x native**。
- **完全遵循仓库工程原则**（`AGENTS.md`）：不叠加额外全局锁、不模拟强于宿主 ARM 的普通访存一致性、保留原函数线程安全契约、所有 `unsafe` 边界给出明确架构与编译器影响分析、同时维护 Apple/Linux/Android 编译与隔离。

#### 非目标

- 不作为 Linux AArch64 生产后端（Linux AArch64 生产统一走 KVM）。
- 不支持跨 ISA 翻译（如 x86_64 guest → AArch64 host，或 AArch64 guest → x86_64 host）。
- 不在 JIT 内部实现精确每指令调度计数或完整调试器单步；这类需求统一路由至 `trames-interpreter`。
- 不在 iPad / iOS 上启用任何可执行代码生成。

---

## 2. 总体架构与模块划分

### 2.1 执行架构总览

```mermaid
flowchart TD
    Sess["trames-session / Executor"] -->|"precise=true / single-step"| Interp["trames-interpreter::Cpu"]
    Sess -->|"precise=false (生产调度)"| JitCpu["trames_jit_v2::Cpu (impl trames_engine::Cpu)"]

    JitCpu --> Tramp["trampoline.S (唯一进出跳板 & 哨兵栈底)"]
    Tramp --> CodeCache["VM 共享 CodeCache (RX 代码 + RW LinkSlot)；worker 私有 IBTC"]
    CodeCache -->|"Fastmem 硬件直访 (x27 + gva)"| Arena["Arc<FastmemArena> (Android 16/8 GiB PROT_NONE + 按需投影)"]

    Arena -->|"SIGSEGV (缺页/COW/SMC/Revoke)"| Fault["fastmem::handle_fault"]
    Fault -->|"可投影 granule"| Alias["clone_alias + mprotect 投影并重试"]
    Fault -->|"混合权限/write-only/特殊页"| MemFb["CpuMemory 精准单条执行"]
    Fault -->|"真实 guest fault"| CpuFault["返回 CpuFault::Memory"]

    CodeCache -->|"Arena 越界 / 冷门指令"| Bail["fallback::bail_to_interpreter"]
    Bail --> Interp
    CodeCache -->|"SVC / HLT / stop_flag"| Exit["返回 SliceOutcome (Syscall / NativeCall / Yield)"]
```

### 2.2 Crate 与模块布局

新建独立 crate `runtime/crates/trames-jit-v2`，与旧版完全解耦，模块职责严格单一：

| 模块 | 预估行数 | 职责 |
| :--- | :---: | :--- |
| `src/lib.rs` | ~450 | 实现 `trames_engine::Cpu<Aarch64Abi>`、`Registers`、`SyscallRegisters`；路由 `precise`/single-step 到内置 `trames_interpreter::Cpu`；对外暴露冷配置与统计。 |
| `src/asm.rs` | ~900 | 强类型 AArch64 机器码编码器（寄存器、移位、逻辑立即数、分支、访存、原子、系统指令与编码期断言），杜绝手写 16 进制魔法数。 |
| `src/abi.rs` | ~300 | 唯一 `Context` 布局定义（`#[repr(C, align(64))]`）、25 常驻 / 7 冷寄存器静态映射表、编译期字段偏移断言。 |
| `src/trampoline.S` | ~220 | 唯一进出跳板（`enter`/`leave`）、FP/NEON 懒加载桩、Rust helper 桥、RAS 栈底哨兵 `ibtc_trampoline`、精确 CFI unwind 信息。 |
| `src/fastmem.rs` | ~1,100 | `FastmemArena` 生命周期管理、前后 guard page 保留、按需缺页投影（复用 `trames-memory` 的 `clone_alias`）、`SIGSEGV` 恢复表、SMC 只读代码页与 revoke 协议。 |
| `src/code_cache.rs` | ~950 | VM 共享 Code Arena（面向 Android SELinux W^X 的成对 `[RX 代码区 \| RW LinkSlot 区]`，已发布 RX 页永不回写）、无锁原子链接、worker 私有 4096-slot IBTC、页级块索引与失效回收。 |
| `src/emit.rs` | ~1,600 | AArch64 同构直通翻译器：通用寄存器重映射表、Fastmem 访存模板、块内基址复用缓存、PC 相对/控制流/RAS/高频系统寄存器/`SVC`/`HLT` 发射。 |
| `src/fallback.rs` | ~450 | Arena 越界指令、不可投影页单条执行、极冷门指令的解释器 bail-out 桥接。 |

### 2.3 与现有 Runtime Crates 的接口对接

`trames-jit-v2` 尽量复用 `trames-engine` 和 `trames-memory` 已为硬件后端（HVF/KVM）打通的冷接口：

- **`trames-engine::Cpu`**：
  - `const EXACT_INSTRUCTIONS: bool = false;`（与 HVF 一致，合作调度不承诺每指令精确计数；`run()` 与 `run_scheduled(..., precise=true)` 直接走内置 `trames_interpreter::Cpu`）。
  - `fn shared_raw_memory(&self) -> bool { true }`（声明所有共享原子均采用硬件/类型化共享协议）。
  - `fn execution_interrupt` / `begin_execution` / `finish_execution`：绑定当前 worker 线程的 `stop_flag: Arc<AtomicU32>`，支持毫秒/微秒级异步抢占。
  - `fn prepare_hardware_memory` / `prepare_hardware_view` / `take_hardware_wait`：复用硬件后端的物理页准备与 host borrow 停驻唤醒机制（`HardwareWait`）。
  - `fn run_scheduled_native` / `native_return`：直接承接 `HLT` 触发的 `trames-accel` 原生函数加速。
- **`trames-memory`**：
  - 复用 `mmu::host::clone_alias`（Linux `mremap(src, 0, len, MREMAP_MAYMOVE|MREMAP_FIXED, dst)` 与 Android `SYS_mremap`）。
  - 复用 `mmu::fault` 的 `SIGSEGV`/`SIGBUS` 链式信号处理器框架（扩展一条轻量 Fastmem 恢复查询路径）。
  - 复用 `host_mapping_granule()` 统一适配 4 KiB 与 16 KiB 宿主页。
- **`trames-linux`**：
  - 为 `trames-linux/src/image.rs` 的初始栈顶与 `trames-memory` 的默认匿名 `mmap` 区间增加可配置的 VA 上限（`va_limit`），在 JIT 模式下默认为 `ARENA_SIZE - 1 MiB`。

---

## 3. Fastmem Arena 内存架构

### 3.1 虚拟地址几何布局与 VA 预算管理

```text
低地址                                                                高地址
+------------------+----------------------------------------+------------------+
| 64 KiB Guard     |           ARENA_SIZE (PROT_NONE)       | 64 KiB Guard     |
| (PROT_NONE)      |   [0, ARENA_SIZE) 按需投影 guest 页     | (PROT_NONE)      |
+------------------+----------------------------------------+------------------+
                   ^
                   |
            x27 = membase (逻辑 guest VA 0x0 对应地址)
```

1. **面向 Android 39-bit VA 的自适应 Arena 容量（`ARENA_BITS` / `ARENA_SIZE`）**：
   - 大多数商用 Android AArch64 内核配置为 **39-bit 用户态 VA（总计 512 GiB）**，且同一 App 进程还需为 ART/JVM、GPU/Vulkan/SurfaceFlinger、Bionic/Scudo allocator 留足连续虚拟地址空间。
   - 运行时初始化一次探测宿主用户态有效 VA 位数与 `SYS_mremap` 可用性：
     - **Android 39-bit VA（一等默认场景）**：默认 `ARENA_BITS = 34`（**16 GiB**），低内存或高进程数场景可配 `ARENA_BITS = 33`（**8 GiB**）；
     - **48-bit VA（高端 48-bit Android 机型及 Linux CI 机）**：自动放宽至 `ARENA_BITS = 35`（**32 GiB**）。
   - `mmap(PROT_NONE | MAP_PRIVATE | MAP_ANONYMOUS | MAP_NORESERVE)` 仅消耗虚拟地址空间，**零物理页分配、零 RSS 增长**，不触发 Android LMK 压力。
   - **紧凑多进程 VA 预算（`ArenaPool`）**：39-bit Android 下全局 Arena 总预算默认封顶 **128 GiB**（例如最多同时驻留 8 个活跃 16 GiB VM 或 16 个 8 GiB VM，绝不挤占 ART 与 GPU 空间）。仅**活跃调度中的 VM** 持有 Arena；后台休眠子进程超过预算时直接 `munmap` 回收其 Arena VA（物理页完好保存在 `trames-memory` 中），再次调度时按需缺页重建。
   - **启动期 `SYS_mremap` 自检**：虽然 Android Linux 内核 UAPI 支持 `SYS_mremap(old_size=0)` 原地克隆物理页（见 `trames-memory/src/mmu/host.rs`），为防个别厂商定制 seccomp 策略拦截，初始化时做一次单页自检；若被拦截则自动退回精简 Soft-TLB 模式，确保永不崩溃。
2. **前后 64 KiB Guard Padding**：
   - 无符号缩放立即数的标量 8-byte 访存最大偏移为 32,760；**16-byte 向量 `ldr/str q, [rn, #65520]` 的最大偏移为 65,520**。成对 Q 访存的有符号偏移范围为 `[-1024, +1008]`，总宽度 32；普通 unscaled 的最小偏移为 -256。
   - 以清除 TBI 后的基址 `b ∈ [0, A)`（`A = ARENA_SIZE`）和半开字节区间 `[b + offset, b + offset + width)` 证明：所有这些立即数形式的下界至少为 `-1024`；最大 `offset + width = 65520 + 16 = 65536`，因此上界至多为 `(A - 1) + 65536 = A + 65535`，落在保留范围 `[-65536, A + 65536)` 内。**64 KiB 前后 guard 已足够**，无需为普通立即数访存另加范围检查或增加到 128 KiB。
   - 这只证明访问不会逸出保留区；跨 guard、不可投影页或权限边界的访问由 fault 慢路径处理。寄存器偏移必须先形成有效 guest 地址再验证；变长 MOPS 不适用此固定宽度证明。以后新增访存形式必须复核 `offset` 和**整个 operand 宽度**，不能只检查起始字节。
3. **与 Guest VA 分配器协同**：
   - JIT 模式下，新 `exec` 进程的 `STACK_TOP` 设为 `ARENA_SIZE - 1 MiB`（如 32 GiB 模式为 `0x7_fff0_0000`），`mmap` 默认分配在 `[0x0010_0000, STACK_TOP - RLIMIT_STACK)` 内。
   - 紧凑布局需要逐类验证实际二进制及其大 VA 预留需求；不能由 ELF 合规性推导所有运行库都能满足 16 GiB 自动分配上限。显式高地址映射仍保留原有语义并走慢路径。
   - 若 guest 显式使用 `MAP_FIXED` 在 `>= ARENA_SIZE` 的高地址映射，内核照常允许映射，JIT 访问该地址时自动走 `cbnz slow_path` 回退 `CpuMemory`，**功能 100% 兼容**。

当前 M2 通过 backend 的 `Cpu::VA_LIMIT` 把 16 GiB 配置传到初次加载与后续 `exec`，包括 ELF interpreter、栈、signal trampoline、vDSO、自动 mmap 和 AIO ring。其他 backend 默认布局不变。配置约束自动放置而非 guest 指令地址范围，显式高位固定映射仍合法。

### 3.2 访存指令生成序列

以 Android 默认 `ARENA_BITS = 34`（16 GiB，`x27 = membase`）为例（32 GiB 模式仅把位移常量 `#34`/`#22` 改为 `#35`/`#21`）：

M2 的保留区将 `membase` 按 Arena 大小对齐。在 x30 已保有同一 Arena 的高位、且源寄存器为 resident GPR 时，低位提取与地址加法可合为 `bfxil x30, Rn, #0, #34`；第一次使用先 `mov x30, x27`。高位 `ubfx/cbnz` 检查仍保留，TBI 高字节不参与地址；只有不改写 x30 的已验证整数形式能延续该前缀证明。冷基址占用 x30 时沿用下面的提取/加法路径。为对齐而临时多保留的 VA 也计入 128 GiB 预算，裁剪后退还；预算不足仍使用既有回退。

#### 情况 A：立即数偏移 `ldr/str Rt, [Rn, #imm]`
```asm
ubfx x16, Rn, #34, #22          // 提取 [55:34]，天然跳过 TBI [63:56]；不修改 NZCV！
cbnz x16, .Lslow_site_k         // 若高位非零（超 Arena / 非规范高地址）跳慢路径
ubfx x16, Rn, #0, #34           // 清理 TBI [63:56]，得到 [0, 16GiB) 偏移
add  x16, x27, x16              // 计算宿主地址
ldr  Rt, [x16, #imm]            // 硬件直访！记录此 PC 到块内 FastmemSite 表
```
> **关键设计点**：整段序列**零次修改 NZCV 标志位**，因此无需做活跃标志位分析即可安全插入在任意 `cmp`/`subs` 与 `b.cond`/`csel` 之间。

#### 情况 B：无偏移 `[Rn]` 或缩放寄存器偏移 `[Rn, Rm, ext #s]`
- 对 `ldr Rt, [Rn]`（无偏移且为单寄存器普通标量/向量访存）：可省略 `add`，直接用 **`ldr Rt, [x27, x16]`**（仅 3 条额外指令）。
- 对 `[Rn, Rm, ext #s]`：先用 `add x16, Rn, Rm, ext #s` 算出有效 guest 地址（或对带 writeback 的 pre/post-index 先验证地址，**写回 `Rn` 严格放在访存指令之后**，保证 fault 时 `Rn` 未被污染）。

#### 情况 C：块内基址复用缓存（Intra-Block Host-Base Cache）
在同一个基本块内，编译器维护一个零堆分配的小状态表（例如缓存最近 1–2 个已验证的 `(guest_reg, host_scratch_reg)`，利用暂闲的 `x30` 或 `x17`）：
- 当连续多条指令以同一未修改的基址寄存器访存（典型如函数序言/尾声连续 `stp`/`ldp [sp, #off]`、结构体指针连续字段读写）：
  - 第 1 条：计算 `x_cached = membase + (Rn & mask)`（并做 `ubfx + cbnz` 校验）；
  - 第 2..N 条：直接发射 **1 条原生 `ldr/str/ldp/stp [x_cached, #imm_i]`**！
  - 一旦块内出现写 `Rn` 的指令、分支、helper 调用或该 scratch 被征用，立即失效缓存项。
- 实效：栈帧操作和结构体密集代码的访存指令膨胀率趋近 **1.0x**。

### 3.3 按需缺页投影与 4 KiB / 16 KiB 宿主页兼容

#### 信号处理路径与 Android ART 信号链共处（Signal-Safe Contract）
Android App 进程内同时运行着 ART（Android Runtime），ART 依赖 `SIGSEGV`（`libsigchain`）处理 Java `NullPointerException`、堆栈溢出与 GC 屏障。Fastmem 复用 `trames-memory` 的 `SIGSEGV`/`SIGBUS` 链式处理器，并严格保证与 ART 和平共处，**绝不吞掉任何非本引擎的信号**；同时**不再**为每条访存指令向全局 1M 槽静态哈希表注册（避免编译/失效开销），改为两级 O(1) 无锁查找：

1. 检查信号是否由硬件访存引起（`si_code == SEGV_MAPERR || SEGV_ACCERR || BUS_ADRERR`），且 `fault_addr` 落在全局活跃 `FastmemArena` 注册表中；
2. 检查 `ucontext.pc` 是否落在全局活跃 `CodeArena` 区间内；若是，通过该 `CodeArena` 的只读页/块索引定位所属块的紧凑 `FaultTable`（按 `host_pc_offset` 排序，二分查找），得到对应的 `cold_fault_stub_pc`；
3. 将 `ucontext.regs[16] = fault_addr`（或写入 `ctx.fault_addr`），将 `ucontext.pc = cold_fault_stub_pc`，直接返回内核 `rt_sigreturn`。
4. 上述任一条件不满足（例如 ART 的 Java 空指针、GC 读屏障或原生库崩溃）→ **立即原样转发给前序注册的 `sigaction`（即 ART / `libsigchain`）**。

> 信号处理函数内部**零堆分配、零锁获取、零 Rust unwind、零 `longjmp`**，且全程保留 `SA_ONSTACK`（复用独立信号栈），与 `hardware-mmu.md` 及 Android ART 契约完全一致。

#### Cold Fault Stub 与缺页分类处理
`cold_fault_stub` 经 `trampoline.S` 保存上下文，调用 Rust 函数 `handle_fastmem_fault(ctx, site_meta, fault_addr)`：

1. **计算 guest 地址**：`gva = fault_addr.wrapping_sub(arena.membase)`。
   - 若 `fault_addr` 落在前/后 64 KiB guard padding 内（即 `gva` 下溢或 `>= ARENA_SIZE`），直接对当前 `guest_pc` 走 `CpuMemory` 精准单条执行（必然触发精确对齐/未映射错误或越界访问处理）。
2. **宿主页粒度对齐与一致性校验**：设 `G = trames_memory::host_mapping_granule()`（Linux/多数 Android 为 4 KiB，Android 15 16KB 设备 / Apple VM 为 16 KiB），`granule_gva = gva & !(G - 1)`。
3. **查询与物化 `trames-memory`**：
   - 若请求为写操作且 `granule_gva` 处于 **SMC 只读代码页状态** → 先失效该页关联的翻译块并更新代码 epoch，再检查原 guest 权限是否可写。
   - 调用 `trames-memory` 对该 granule 的所有 `G / 4096` 个 guest subpage 执行标准缺页/配额/COW 准备：
     - **全部 subpage 存在、同为可投影物理存储（匿名 RAM / 已分离私有页 / `MAP_SHARED` 文件或共享匿名页）、权限完全一致、非 write-only、且无活跃软件 exclusive monitor**：
       - 计算宿主权限 `prot`（若该页存在已翻译代码则强行剥离 `PROT_WRITE`）；
       - 调用 `clone_alias(canonical_host_ptr, arena.membase + granule_gva, G)` + `mprotect(..., prot)`；
       - 在 `FastmemArena` 位图/元数据中登记该已投影 granule；
       - **直接返回原指令 `host_pc` 重试！**（后续该 granule 上所有访存永久全速硬件命中。）
     - **不可投影情形**（16 KiB 宿主页内 4 KiB 权限混合或存在未映射洞、write-only 页、自定义未导出物理页的 backing、跨页访问且跨过权限不同边界）：
       - 保持该 granule 在 Arena 内为 `PROT_NONE`；
       - 调用 `fallback::execute_single_memory_insn(cpu, memory, guest_pc)` 精准执行这一条指令，随后将 `guest_pc` 推进至 `guest_pc + 4`（跳过该条原生指令）继续执行。
     - **真实 guest 内存错误**（未映射、`PROT_NONE`、写只读页、对齐错误、`MemoryError::Pending` userfaultfd）：
       - 不推进 `guest_pc`，直接以 `SliceOutcome::Fault(CpuFault::Memory { pc: guest_pc, error })` 退出到内核。

### 3.4 多线程共享内存、原子指令与 Revoke 协议

- **同 VM 共享一个 `Arc<FastmemArena>`**：
  - 同一地址空间（`CLONE_VM` / 多线程进程）的所有 worker 线程拿到同一个 `membase`。
  - **普通读写与原子指令零软件锁**：普通 `ldr`/`str`、LSE 原子（`LDADD`, `SWP`, `CAS`, `CASP`）、释放/获取（`LDAR`, `STLR`）、屏障（`DMB`, `DSB`, `ISB`）直接执行原生 AArch64 指令，共享物理页的一致性与弱内存序完全由宿主 ARM 硬件保证。
- **硬件 LL/SC（`LDXR`/`STXR`/`LDAXR`/`STLXR`）**：
  - Fastmem 翻译序列仅使用寄存器 ALU 指令（`ubfx`/`cbnz`/`add`），**在 `LDXR` 与 `STXR` 之间零额外内存访存**，不会打断 CPU 本地 exclusive monitor，因此可以直接发射硬件 `LDXR`/`STXR`！
  - 仅当某页无法投影进 Fastmem（如 16 KiB 混合权限页或特殊 backing）时，才会触发 `SIGSEGV` 退回软件 exclusive monitor；此时该页在 Arena 中保持 `PROT_NONE`，保证同页上的普通写也会经过同一软件路径，避免出现硬件/软件混用 monitor 协议的不一致。
  - 软件 monitor 的历史存在不能永久禁止该页恢复 Fastmem。冷导出持有整张逻辑页的 region/host-borrow guard，使此前的软件 reservation token 全部失效，再归还该 subpage 的硬件访问权；后续软件 reservation 每次重新撤销原生别名。STXR 允许因该交接而失败，保留中的本 CPU 软件 LL/SC 窗口仍完整走参考路径，避免自身每次 SC 都被交接打断。16 KiB 宿主页用每个 4 KiB subpage 独立的所有权 bit；全部归还后才允许整 granule 激活，普通生成访存不增加锁、版本计数或检查。
- **Host Borrow / `fork` / `mprotect` / `munmap` / `mremap` 的 Revoke 边界**：
  - **常态内核访存**：`user_copy` 等常规 syscall 拷贝优先走 `trames-memory` 无 Rust slice 的 raw/atomic 字节拷贝（`copy_read`/`copy_write`），与运行中的 Fastmem 线程直接并发，**无需停顿或 revoke**。
  - **需要映射变更或独占 Rust `&mut [u8]` 借用时**（`munmap`、`mprotect` 降权、`mremap`、`fork` 建立 COW、需要借出 `&mut [u8]` 的原生回调）：
    1. 对受影响区间调用 `arena.revoke(range)`：对该区间执行 `mprotect(PROT_NONE)`（若卸载物理页引用则用 `mmap(MAP_FIXED | MAP_PRIVATE | MAP_ANON, PROT_NONE)` 覆盖），宿主 Linux 内核在 `mprotect`/`mmap` 返回前自动完成跨核 TLB shootdown，确保任何仍在运行的 JIT 线程在返回后绝不可能再触碰旧页；
    2. 执行映射变更或借用；期间若其他 JIT 线程恰好触发该区间缺页，在 `handle_fastmem_fault` 上复用 `trames-memory::HardwareWait` 挂起交还执行槽，绝不忙等轮询。

### 3.5 自修改代码（SMC）与代码页一致性

1. 翻译器从某个 guest 代码页编译出第一个块之前，先在 `FastmemArena` 中将该代码页对应 granule 降权为 **`PROT_READ`**（剥离 `PROT_WRITE`），并登记 `code_pages` 标记。
2. 绝大多数只读 `.text` 页本来就没有写权限，这一步零额外成本。
3. 若 guest 对可执行可写页（RWX，常见于 guest 内运行 V8/PyPy/LuaJIT 或动态自修改代码）执行写入：
   - 写指令命中 `PROT_READ` → 触发 `SIGSEGV` → `handle_fastmem_fault`：
     1. 通知共享 `CodeCache` 失效该页上的所有已编译块（清空块表项 + 解除指向该页的 Direct Patch + 递增 `code_epoch`）；
     2. 清除该页的 `code_pages` 标记，恢复 `PROT_READ | PROT_WRITE`；
     3. 重试该写指令。
   - 后续 guest 再次跳入该页执行时，重新按最新字节编译并再次设为 `PROT_READ`。
4. 遇到 guest `IC IVAU` 指令：同步递增对应页的失效版本并清理关联翻译块（轻量检查，仅在目标页确实存在已翻译块时生效）。

---

## 4. 统一执行 ABI、寄存器映射与 Safepoint

### 4.1 寄存器映射表（彻底解放 `x19..x28`）

新版仅有一套寄存器映射，覆盖所有块与调用边界，**彻底删除旧版 `RegMap` 与 `MixedFrame`**：

| 宿主物理寄存器 | 角色 / 映射对象 | 备注 |
| :--- | :--- | :--- |
| `sp` | 宿主栈指针 | 16-byte 对齐，供硬件 `bl`/`ret` RAS 与 helper 栈帧使用 |
| `x18` | 平台保留寄存器 | **Android Shadow Call Stack (SCS) 指针**，JIT 永不读写（测试含金丝雀校验） |
| `x28` | `ctx: *mut Context` | 固定基址，所有溢出槽/状态/helper 均在正偏移 `[0, 4096)` 内 |
| `x27` | `membase: usize` | 当前 VM 的 Fastmem Arena 逻辑 0 地址 |
| `x16`, `x17` | Scratch 1, 2 | Fastmem 地址计算、冷寄存器读写、IBTC 查表 |
| `x30` | 宿主 LR / Scratch 3 | 用于硬件 `bl`/`ret` 与少量三操作数临时中转 |
| `x0..x11` | **Guest `x0..x11`** | 1:1 直映（参数、返回值、热临时） |
| `x19..x26` | **Guest `x19..x26`** | 1:1 直映（前 8 个 callee-saved 全部常驻） |
| `x12` | **Guest `x27`** | callee-saved 常驻 |
| `x13` | **Guest `x28`** | callee-saved 常驻 |
| `x14` | **Guest `x29` (FP)** | 帧指针常驻 |
| `x15` | **Guest `x30` (LR)** | 返回地址常驻 |
| `x29` | **Guest `SP`** | 栈指针常驻（`trampoline.S` 用 `.cfi_def_cfa sp` 描述宿主栈帧） |
| `q0..q31` | **Guest `v0..v31`** | 1:1 直映，按需懒加载 |

- **仅剩 7 个冷寄存器**：**Guest `x12, x13, x14, x15, x16, x17, x18`**，存于 `Context.cold[0..7]`（偏移 `0..56`）。在真实 AAPCS64 代码中，这 7 个寄存器是编译器最后才分配的高编号临时寄存器和平台保留寄存器，动态访问占比极低（通常 < 3%）。
- **指令级冷寄存器自动装卸**：翻译单条指令时，若源操作数为冷寄存器，从 `[x28, #cold_off]` 加载到 `x16`/`x17`/`x30`；若目标操作数为冷寄存器，执行后立刻写回 `[x28, #cold_off]`。指令间无需任何跨块映射同步。

### 4.2 `Context` 结构体与 `trampoline.S`

```rust
#[repr(C, align(64))]
pub struct Context {
    // Cache line 0 (offset 0..64): 最高频访问区
    pub cold: [u64; 7],             // Guest x12..x18
    pub stop_flag_ptr: *const u32,  // 指向当前 worker/assignment 的 AtomicU32（单次解引用或直接内联）

    // Cache line 1 (offset 64..128): 寄存器与系统状态
    pub tpidr_el0: u64,             // MRS/MSR TPIDR_EL0 单条 ldr/str 直访
    pub tpidr2_el0: u64,
    pub ibtc: *const IbtcEntry,     // 当前 worker 独占的 4096-slot 表
    pub sp_guard_min: usize,        // 宿主栈 RAS 递归防爆下界
    pub pc: u64,                    // 退出/helper 时的 guest PC
    pub nzcv: u64,                  // 保存的 guest NZCV
    pub sp_guest: u64,              // 离开 JIT 时保存的 guest SP (来自宿主 x29)
    pub exit_reason: u64,           // Syscall / NativeCall / Yield / Bailout / Fault

    // Cache line 2 (offset 128..192): FP 懒加载 & 宿主保存区
    pub gpr_bank: *mut [u64; 31],   // 指向 Aarch64State.registers
    pub vec_bank: *mut [u128; 32],  // 指向 Aarch64State.vectors
    pub fp_active: u64,             // 0 = 未激活, 1 = q0..q31 已加载为 guest 状态
    pub guest_fpcr: u64,
    pub guest_fpsr: u64,
    pub host_fpcr: u64,
    pub host_fpsr: u64,
    pub host_fp_saved: u64,

    // Cache line 3+: 冷边界与 helper 指针
    pub ras_base: usize,            // 入口哨兵帧，用于 mismatch/触底重置
    pub helper_link: usize,         // Direct Patching 链接器入口
    pub helper_ibtc_miss: usize,    // IBTC miss 查找/编译入口
    pub helper_fastmem_fault: usize,// Fastmem SIGSEGV 缺页/回退处理入口
    pub helper_bailout: usize,      // 解释器单步兜底入口
    pub leave_trampoline: usize,    // 退出 JIT 返回 Rust
    pub ensure_fp: usize,           // FP 懒加载桩
    pub fault_addr: u64,            // 信号处理器写入的 fault 宿主地址
    pub exit_aux: u64,              // HLT 立即数 / fault site 元数据等
    pub runtime_ptr: *mut (),       // 指向当前切片的 Rust 运行时借用上下文
}
```

**`trampoline.S` 约束**：
- 进入时保存 AAPCS64 callee-saved（`x19..x30`、`d8..d15`），在真实宿主栈可用范围内设置 `sp_guard_min`（另受例如 128 KiB RAS 预算限制），分配含哨兵返回地址的 16B 栈帧并记录 `ras_base`，随后加载 25 个 guest GPR 与 `nzcv`，`br entry_pc`。每个嵌套调用的返回地址必须保存到栈帧，不能依赖可被 scratch 使用覆盖的 `x30`；详见 §5.3。
- 所有进入 Rust 的 helper 桥先保存 guest GPR（及若 `fp_active != 0` 则保存向量与恢复宿主 `fpcr`/`fpsr`），并在退出 helper 时恢复；**纯整数切片永不触碰 `q0..q31` 与 `fpcr`/`fpsr`**。

### 4.3 Safepoint 抢占与精确模式分离

- **生产模式（`run_scheduled(..., precise = false)`）**：
  - 彻底移除每块扣减 `remaining` 的开销与寄存器占用。
  - 在**静态向后跳转（循环回边，target ≤ pc）**与间接控制流 safepoint 插入 2 条不碰 NZCV 的检查；长直线块也保留检查以限制中断延迟：
    ```asm
    ldr  w17, [x28, #stop_flag]
    cbnz w17, .Lyield_stub
    ```
    当前实现由同一个 `Arc<Stop>` 分配持有 worker 私有 `UnsafeCell<Context>` 与其后的 `AtomicU32`。x28 指向分配起点；异步 interrupt 只接触独立原子字段，绝不取得 Context 的可变引用。合作结果的 instruction count 为 0，不能当成精确退休数。有限预算/显式 deadline 的开发入口仍使用单独的计数编译模式；切换模式会清理代码缓存和 IBTC。
  - Session 在现有 host wait 上跟踪排队需求与实际 deadline。合作 backend 的 assignment 绑定既有 interrupt；有 eligible ready 任务且对应槽位超过 250 µs 时，仅请求满足该需求所需的忙槽位退出。空闲槽位和已请求返回的槽位优先覆盖需求；无排队／deadline 时不设置周期量子。deadline 到期且所有槽位忙时返回一个执行槽位，由原 worker 处理资源。该机制不向生成代码加入计数、时钟读取或新线程；零计数的物理 Yield 必须重新排队并取得新 interrupt token。
  - 外部 `ExecutionInterrupt` 触发中断、定时器到期或信号投递时，仅执行一次 `stop_flag.store(1, Ordering::Release)`（纳秒级，零系统调用，零跨核 IPI）。
- **精确模式（`run()` / `run_scheduled(..., precise = true)` / `set_single_step(true)`）**：
  - 直接委托 `trames_jit_v2::Cpu` 内置的 `trames_interpreter::Cpu` 执行，保证与现有精确指令预算测试、ptrace 单步和 debugger 100% 兼容，同时让 JIT 编译器彻底摆脱精确计数分支的污染。

---

## 5. VM 共享代码缓存与控制流优化（面向 Android SELinux W^X 一等设计）

### 5.1 共享 Code Arena：成对 `[RX 代码区 | RW LinkSlot 区]`（零运行期 `mprotect` 竞态）

Android `untrusted_app` 的 SELinux 策略通常**禁止 `memfd` 映射为 `PROT_EXEC`**，仅允许匿名映射做 W^X 切换。如果在多线程共享代码缓存中，为了修补一条分支指令就把正在被其他线程执行的 RX 页切回 `PROT_WRITE`，会导致并发执行线程立刻 `SIGSEGV`。

因此，v2 将 **“已发布 RX 页永不回写 + 成对相邻 RW LinkSlot 区”** 设计为 Android 一等主路径（Linux CI 同样直接跑这套主路径，保证测试与生产行为 100% 一致）：

```text
每个 1 MiB CodeChunk（一次 mmap 保留 1 MiB 连续虚拟地址，任意代码到任意槽位距离均 <= 1 MiB - 8，严格满足 PC-relative ldr ±1 MiB 编码范围）：
+---------------------------------------+---------------------------------+
|   RX 代码区 (前 768 KiB, 按页分块发布)  |   RW LinkSlot 区 (后 256 KiB)   |
|   发布前 RW -> 写完切 RX -> 永不回写    |   永远 PROT_READ | PROT_WRITE   |
+---------------------------------------+---------------------------------+
       |                                              ^
       +---- PC-relative `ldr x16, [pc, #delta]` -----+  (100% 覆盖全 Chunk！)
```

1. **新块发布零竞态（按页打包提交）**：
   - 在锁外把一批块编译到私有 `Vec<u32>`，以 16B 对齐顺序打包到**尚未公开**的页，所有块写完后统一进行 D-cache clean、`mprotect(RX)`、I-cache invalidate 和屏障。一旦发布，整页永不回写；运行中的线程持有整批发布对象的生命周期引用。
   - 同页多个块共用一份紧凑 `FastmemCode` 表；fault/recovery offset 在发布时加上块在页内的偏移。恢复索引按**实际宿主页**登记，且只登记有 fault site 的页，16 KiB 宿主页不再按 4 KiB 拆成四个槽。
   - 当前冷路径沿静态后继做有界预编译（至多 32 块、512 个 guest words，装入首块所需的发布页容量），未到达的取指错误不对 guest 报错。不为等待填页引入后台线程；无可打包后继时允许部分填充页提交，大块可独占多页。不能承诺任意随机 PC 工作集都达到满页利用率。
   - `enter` / FP helper 入口使用 `bti c`，`leave` 使用 `bti j`，生成块入口使用 `bti jc`，兼容普通 BR 分发和未来 BLR 链接。支持 `HWCAP2_BTI` 的 Linux/Android 宿主在发布 RX 页时同时设置 `PROT_BTI`。BTI 是否强制检查由受保护映射决定，不能仅由处理器型号推断。参见 [Arm BTI 说明](https://developer.arm.com/-/media/Arm%20Developer%20Community/PDF/Learn%20the%20Architecture/Providing%20protection%20for%20complex%20software.pdf) 与 [Linux arm64 UAPI](https://github.com/torvalds/linux/blob/master/arch/arm64/include/uapi/asm/mman.h)。
2. **无锁并发链接（PC-relative Link Slot）**：
   - 每个静态块出口（`B`, `B.cond`, `CBZ/CBNZ`, `TBZ/TBNZ`, `BL`）都在同 Chunk 的 **RW LinkSlot 区**分配一个 8 字节原子槽位，初始值直接写入对应的 **Link Stub 地址**（永远非空，**无需 `cbz` 空检查**）。
   - 由于 RX 代码区与 RW LinkSlot 区同在 1 MiB 连续映射内，任意代码位置到任意槽位都在 `LDR (literal)` 的 ±1 MiB 寻址范围内，跳转指令只需 **2 条指令**：
     ```asm
     ldr  x16, [pc, #link_slot_off]  // 1 条 PC-relative literal load，L1 热命中，不碰 NZCV！
     br   x16                        // 单目标间接跳，ARM64 现代大核 BTB 命中率 > 99.5%
     ```
   - 首次命中 Link Stub 时，Rust 侧无锁编译目标块并发布，随后对 RW 槽位执行一次 **`AtomicUsize::store(target_rx, Release)`**——**100% 无锁、零 `mprotect`、零 `ic ivau`、完全遵守 Android SELinux W^X**！
   - **块内/短 Trace 内部循环回边**：同一个翻译单元内部的后向回边（如紧循环）在编译期即生成原生 `b.cond rel19` / `b rel26`，连这 1 次 `ldr` 都省掉！
3. **Arena 上限与 Epoch 回收（Android 内存友好）**：
   - 单 VM／执行模式共享 Code Cache 按需分配，上限 **256 MiB**（192 MiB RX + 64 MiB RW LinkSlot 虚拟区；小程序不预分配整池）；满载或大量页面因 `munmap`/SMC 失效时，切至新一代 `CodeCache`，旧代在所有 worker 退出当前切片边界后自动 `munmap`，无需 Stop-The-World 锁。

### 5.2 可选增强：原地分支修补（仅限允许双映射的环境）

在检测到允许 `memfd` RW+RX 双映射的环境时（可作为可选编译/启动优化，非 Android 必需依赖），可通过 `rw_base` 对单条 32-bit `B`/`BL`/`B.cond` 执行原子原地修补 + `dc cvau` / `dsb ish` / `ic ivau` / `isb`（符合 ARMv8-A B2.2.5 并发修改规范）。但 **Android 生产性能门禁必须仅凭 §5.1 的成对 RX+RW LinkSlot 路径达标**。

### 5.3 哨兵栈底 + 硬件 RAS 借用（`BL` / `RET` 优化，零 `mprotect`）

`BLR` 写入宿主 `x30` 并向硬件 RAS 提交返回预测，但**不会自动把 LR 压入内存栈**。x30 同时是本 ABI 的 scratch，不能依赖其值跨普通块、FP helper 或 IBTC 查找存活。采用以下单一帧协议，既保留预测机会又保证嵌套和不匹配返回的正确性（命中率需实测）。

1. **入口哨兵**：分配 16B 帧，`[sp] = trames_jit2_ibtc_trampoline`，记 `ctx.ras_base = sp`。当前激活的返回地址始终存在 `[sp]`；guest SP 仍在 x29，和宿主栈独立。
2. **Guest BL / BLR**：读取 guest 目标后再写 guest LR=x15；检查 `sp - 16 >= sp_guard_min`，成功则分配下一层 16B 帧，通过 RW slot `blr` 到目标块的 **call-entry veneer**。每个可调用块提供两个入口：
   ```asm
   .Lcall_entry:
       bti c
       str x30, [sp]                // 在任何 scratch 使用之前保存新 LR
       b .Lbody
   .Lbody:
       bti jc                       // 普通 BR 直接进入这里，不覆盖 [sp]
       // 块代码；x30 可自由用作 scratch
   ```
   外层 LR 已在上一层帧保存，所以内层 `blr` 覆盖 x30 不会丢失外层返回地址。BL/BLR 的链接槽指向 call-entry，普通 B/BR/IBTC 命中指向 body；间接调用解析也必须区分两类入口。
   ```asm
   ldr  x16, [x28, #sp_guard_min]
   sub  x17, sp, #16
   sub  x17, x17, x16
   tbnz x17, #63, .Lreset_ras_and_jump_body
   sub  sp, sp, #16
   ldr  x16, [pc, #call_link_slot]
   blr  x16
   .Llanding:
       ldr x17, .Lconst_next_pc
       eor x17, x16, x17             // x16 是实际 guest RET 目标
       cbnz x17, .Lreset_ras_and_lookup
       // 匹配后继续 guest next_pc
   ```
3. **Guest RET Rn**：先把实际 guest 目标放入 x16，再弹出本层 LR；操作均不修改 NZCV：
   ```asm
   mov x16, Rn                      // RET x30 读取 guest LR，即宿主 x15
   ldr x30, [sp], #16
   ret
   ```
   这样读出的 LR 才能和硬件 RAS 的预测对应，不能对 scratch x30 直接执行 RET。
4. **不匹配 / 溢出 / 触底**：返回验证失败或栈预算不足时，恢复 `sp = ctx.ras_base`、重建哨兵并转到实际 guest 目标的 body/IBTC。触底哨兵自身也重建该帧，防止连续非配对 RET 读到宿主保存区。栈预算不足时不保留无法对应的新层，也不消费外层帧来假装配对。
5. **退出**：SVC/HLT/Yield/Fault 直接恢复最初保存的宿主 SP 和 callee-saved 状态；所有尚存 RAS 帧一次丢弃。CFI 必须覆盖 veneer/helper/landing 的真实栈状态。

### 5.4 Worker 私有的扁平 4096-Slot IBTC

用于 `BR`、`BLR`、虚表派发、switch 跳转表以及 RAS 校验失败时的间接跳转：
- **每个 worker 独占一张表**，不随 Cpu task 在 worker 间传递；共享的是 RX CodeCache。仅当前 worker 在退出生成代码后的冷路径更新自己的 tag/target；信号处理器和其他 worker 不写此表。因此 `ldp` 不需要跨字段原子性，也无需在 IBTC 查询上增加原子、锁或间接描述符加载。
- 换 VM、代码代际/SMC epoch 变化、代码回收时，在重新进入 JIT 前由所有者清空本表；当前执行期保留被引用代码代际。共享失效通知仍由既有 epoch/stop/safepoint 协议处理，不能从其他线程直接清除本 worker 的表，也不能把 worker 私有表当成无需失效协议的缓存。未命中项使用不可匹配的无效 tag 和常驻 miss stub，不能允许零地址命中后跳空指针。
- 每条目 16 字节：`struct IbtcEntry { guest_pc: u64, host_target: usize }`，总大小 64 KiB；私有表避免并发写入和跨核争用，实际 L1/L2 驻留依宿主缓存容量测量。
- Rust 回退后的冷分发也先查询该表，命中时跳过共享 `Mutex<HashMap>`；另用 4 KiB worker 私有标记区记录空 BAIL 入口。Rust 冷边比较代码池代际 ID，并持有该代全部 publication 的 `Arc`，代际变化才清表；生成代码的 16-byte 条目和查询序列不变。
- 内联查找序列（8 条指令，不破坏 NZCV）：
  ```asm
  ldr  x17, [x28, #ibtc]
  eor  x30, x16, x16, lsr #12
  ubfx x30, x30, #2, #12          // slot = ((pc >> 2) ^ (pc >> 14)) & 4095
  add  x17, x17, x30, lsl #4
  ldp  x30, x17, [x17]            // x30 = tag, x17 = host_target
  eor  x30, x30, x16
  cbnz x30, .Libtc_miss_helper
  br   x17
  ```

---

## 6. AArch64 同构直通翻译器设计

### 6.1 通用寄存器重映射表（覆盖 ~90% 指令集）

由于源/宿同为 AArch64，除控制流、访存、PC 相对与系统指令外，绝大多数指令（整数算术/逻辑/移位/位域/乘除/条件选择 `CSEL`/标量浮点/NEON 向量/AES·SHA·CRC 密码指令）只需**替换寄存器编码字段**即可原样发射：

1. 将指令按操作数格式分类为有限几种寄存器槽模板（如 `Rd+Rn+Rm`、`Rd+Rn+imm`、`Rd+Rn+Rm+Ra`、`VecOnly`、`Vec+Gpr` 等）；
2. 对每个涉及 GPR 的槽位查静态映射 `PHYS_MAP[reg]`：
   - 命中常驻寄存器 → 直接写入对应物理寄存器号（若全为常驻，**1 条 guest 指令 = 1 条 host 指令**）；
   - 命中冷寄存器（`x12..x18`）→ 源操作数在指令前插入 `ldr x_tmp, [x28, #cold_off]`，目标操作数在指令后插入 `str x_tmp, [x28, #cold_off]`；
   - 特殊注意 `SP` 与 `XZR` 编码复用 `31` 的区分（如 `ADD/SUB (imm/ext)` 中 `Rd`/`Rn` 的 `31` 表示 `SP` 即宿主 `x29`，而逻辑指令 `AND/ORR/EOR` 中 `31` 表示 `XZR` 保持 `31`）。
3. **FP/NEON 懒激活**：仅当块内包含浮点/向量指令时，在块头插入 2 条检查：
   ```asm
   ldr  x16, [x28, #fp_active]
   cbz  x16, .Lcall_ensure_fp      // 仅首次冷分支调用，平时不跳
   ```

### 6.2 专用发射模板清单

| 指令类别 | 翻译策略 |
| :--- | :--- |
| `ADR`, `ADRP` | 编译期直接计算常量 `guest_addr`，用 `movz/movk` 写入目标寄存器。 |
| `LDR (literal)` | 编译期计算常量 `guest_addr`，直接套 Fastmem 模板加载。 |
| `B`, `B.cond`, `CBZ/CBNZ`, `TBZ/TBNZ` | 结束基本块；回边插入 Safepoint 检查；发射可 Direct Patching 的跳转指令。 |
| `BL` / `RET` | 走 §5.3 硬件 RAS 模板；`BLR` 先存 `next_pc` 至 `x15` 后走 IBTC（或同样套 RAS）。 |
| `BR` | 目标地址装入 `x16`，跳扁平 IBTC。 |
| 普通/成对/向量/原子/独占访存 | 走 §3.2 Fastmem 模板 + 块内基址缓存；writeback 严格位于访存指令之后。 |
| `SVC #0` | 写回 `ctx.pc = pc + 4`、`exit_reason = Syscall`，跳 `leave_trampoline`。 |
| `HLT #imm` | 检查 Trames NativeCall 签名，写回 `ctx.pc = pc`（保留未退休语义）、`exit_reason = NativeCall`，跳 `leave_trampoline`。 |
| `MRS/MSR TPIDR_EL0` / `TPIDR2_EL0` | 单条 `ldr/str reg, [x28, #tpidr_el0]`。 |
| `MRS CNTVCT_EL0` / `CNTFRQ_EL0` | 直通宿主 `mrs`（保持与 `Cpu::clock_sample()` 同域）。 |
| `MRS/MSR FPCR` / `FPSR` | 确保 `fp_active == 1` 后直通并同步 `Context` 掩码字段。 |
| `DC ZVA` | 经 Fastmem 校验后展开缓存行对齐清零（或直通宿主 `dc zva` 当行宽一致时）。 |
| `DMB` / `DSB` / `ISB` | 执行宿主对应的显式屏障。 |
| `NOP` / `YIELD` / `HINT` / guest `BTI` / `PRFM` / `PRFUM` | 按既有 guest profile 的可忽略提示语义编译为 NOP；不执行 guest PAC/GCS 等宿主控制 HINT，也不为预取获取内存权限或投影。 |
| 短无条件跳转合并 | 编译块时若遇到短距离无条件静态 `B`（非回边且当前块指令数 < 64），直接沿目标内联解码，消除无谓跳转。 |

### 6.3 精确 Bail-Out 边界（解释器兜底）

凡属于以下类别的指令，**不在 JIT 中编写复杂模拟代码**，而是直接发射 `bail_to_interpreter(guest_pc)`：
- 异常/调试陷阱指令：`BRK`, `UDF`, `HVC`, `SMC`；
- 罕见或模拟的系统寄存器（`ID_AA64*`、性能计数器等）；
- 变长内存指令（`MOPS`: `CPY*` / `SET*`）及需要软件模拟的扩展特性（如宿主缺失但 guest 请求兼容的 PAC/MTE/SME 指令）；
- 编译期静态无法直译的罕见编码。

Bail-Out 路径将全部 guest 状态刷回 `Aarch64State`，调用 `trames_interpreter::Cpu` 精准执行 **1 条指令**（精确处理所有异常、syscall、fault 或状态更新），若无异常且未退出切片，立即以更新后的 `pc` 切回 JIT 继续执行。

### 6.4 可选的 Phase 2 加餐：轻量 Hot Trace（按需引入）

只有在 M2 实测 `gzip` 等真实负载仍未达到性能目标（如 > 1.35x native）时，才引入约 300–500 行的 **Hot Trace**：
- 仅对高热循环回边触发，沿热分支拉直最多 8 个基本块形成单入口 Trace；
- 对循环内不变的基址寄存器做一次 **Fastmem 地址检查外提（LICM）**，循环体内直接原生 `ldr/str` 零翻译开销；
- 绝不重新引入旧版 `affine_loop`、`SpanCache` 或 `RegMap` 这类脆弱特化。

---

## 7. 安全性、并发不变量与平台兼容性

### 7.1 `unsafe` 边界与影响分析（遵循 `AGENTS.md`）

| `unsafe` 边界 | 核心不变量 | 编译器/架构前提 | 最坏情况界定 |
| :--- | :--- | :--- | :--- |
| **Fastmem 裸指针读写** | 仅通过 `membase + (gva & mask)` 访问已保留的 Arena 区间；前后 64 KiB `PROT_NONE` 吸收立即数偏移；未授权页均为 `PROT_NONE`。 | 汇编生成代码，不构造任何 Rust `&[u8]`/`&mut [u8]` slice，规避 Rust aliasing UB。 | 越界或未授权访问必触发硬件 `SIGSEGV` 被捕获，无法触碰宿主内存。 |
| **多线程共享页并发访问** | 多核通过 Fastmem 执行原生 ARM 读写/原子；内核/native 仅使用 raw/atomic 拷贝或在 `arena.revoke()` 后借用 Rust slice。 | AArch64 宿主硬件保证单指令原子性与弱内存序；`mprotect` 触发内核跨核 TLB shootdown。 | 仅允许真机 ARM 允许的 guest 竞态结果；宿主边界与元数据绝不损坏。 |
| **信号恢复修改 `ucontext.pc`** | 仅当 `fault_addr ∈ ActiveArenas` 且 `pc ∈ ActiveCodeArenas` 且精确命中块 `FaultTable` 时才改写 PC 到预生成 cold stub；handler 内零锁、零分配、零 unwind。 | Linux / Android AArch64 `ucontext_t` ABI 稳定；`SA_SIGINFO \| SA_ONSTACK`。 | 非本引擎触发的宿主段错误原样转发给前序信号处理器或默认终止，绝不吞掉宿主 bug。 |
| **成对 `[RX 代码区 \| RW LinkSlot 区]`** | 已切为 RX 的代码页永不切回可写；仅 RW LinkSlot 区执行 64-bit 原子目标更新；旧代 `CodeCache` 需待所有 worker 离开当前切片后才 `munmap`。 | 严格遵守 Android SELinux W^X（永无 RWX，不依赖可执行 `memfd`）；新页在暴露给其他线程前完成 `dc cvau` + `mprotect(RX)` + `ic ivau` + `isb`。 | 不存在多线程运行期 `mprotect` 竞态、未初始化代码执行或悬空代码页执行。 |
| **宿主栈 RAS 哨兵与栈下界** | 每次 `blr` 前检查 `sp - 16 >= sp_guard_min`，call-entry 保存 LR 到本层 16B 帧，RET 弹出；超界/不匹配先重建哨兵再转 body；退出 JIT 时由 `trampoline.S` 直接恢复入口保存的 `sp`。 | AAPCS64 16B 栈对齐；哨兵地址常驻可执行段且永不释放。 | 即使恶意 guest 构造无限递归或篡改 `x30`，也不会发生宿主栈溢出或跳入非法地址。 |
| **可选原地分支修补（仅双映射环境）** | 仅对 4 字节对齐的单条 `B`/`BL`/`B.cond`/`NOP` 执行 32-bit 原子写，随后执行 `dc cvau` + `dsb ish` + `ic ivau` + `isb`。 | ARMv8-A B2.2.5 规范明确保证上述分支指令并发修改安全。 | 其他核只可能执行旧桩或新目标，语义等价。 |

### 7.2 平台与构建兼容性矩阵

| 宿主机平台 | 宿主页粒度 | 生产执行后端 | `trames-jit-v2` 角色 |
| :--- | :---: | :---: | :--- |
| **Android AArch64** | 4 KiB / 16 KiB | **`trames-jit-v2`** | **唯一生产目标**：Fastmem（`SYS_mremap`，39/48-bit VA 自适应）+ 成对 `[RX \| RW LinkSlot]` 严格 W^X + ART 信号链兼容 |
| **Linux AArch64** | 4 KiB / 16 KiB | **KVM** | **开发与 CI 宿主机**：复现 Android 主路径，跑 differential、TSan、gVisor 与微基准对照 |
| **macOS AArch64** | 16 KiB | **HVF** | `#[cfg]` 静态隔离，不编译任何原生 JIT 代码 |
| **iPadOS / iOS** | 16 KiB | **`trames-interpreter`** | `#[cfg]` 静态隔离，不编译任何原生 JIT 代码 |
| **Linux / Windows x86_64** | 4 KiB | **KVM / WHPX** | `#[cfg]` 静态隔离，不编译任何原生 JIT 代码 |

---

## 8. 分阶段实施计划与验收门禁

### Milestone 1：最小闭环与架构精确性（预计 1 周）
- **交付物**：
  - 创建 `runtime/crates/trames-jit-v2` 并接入 workspace；
  - 完成 `asm.rs`、`abi.rs`、`trampoline.S`（25 常驻 + 7 冷寄存器、FP 懒加载）；
  - 完成单线程 `fastmem.rs`（Arena 保留、按需缺页投影、`SIGSEGV` 恢复、不可投影回退）；
  - 完成 `emit.rs` 基础同构直通翻译 + `fallback.rs` 解释器单步兜底。
- **验收标准**：
  - 复用并跑通现有全套 differential 测试（逐条对比 `trames-interpreter` 的 31 个 GPR、SP、PC、NZCV、32 个向量、FPCR/FPSR 与内存字节完全一致）；
  - Linux AArch64 与 Apple 宿主双端 `cargo check` / `cargo clippy` 全绿。

### Milestone 2：单线程性能打穿（预计 3–5 天）
- **交付物**：
  - 接入成对 `[RX 代码区 | RW LinkSlot 区]` 无锁链接、哨兵栈底硬件 RAS（`blr`/`ret`）、worker 私有 4096-slot 扁平 IBTC；
  - 接入块内基址复用缓存与 `stop_flag` 回边 Safepoint；
  - 对接 `trames-linux` / `trames-memory` 的 JIT `va_limit` 配置（按 Android 39-bit 16 GiB 默认测试）。
- **验收标准**：
  - Linux AArch64 开发机同源 32 进程对照微基准（标量/访存/冷寄存器/指针扫描）达 **1.00x–1.25x native**；
  - `gzip 3.67 MiB` 从 **2.67x native** 降至 **≤ 1.35x native**（若仍有热点缺口再评估 §6.4 轻量 Hot Trace）。

### Milestone 3：多线程无锁共享与 Android 真机完备性（预计 1 周）
- **交付物**：
  - VM 共享 `CodeCache`（锁外编译、单页隔离 W^X 提交、Epoch 回收）；
  - 多核共享 `Arc<FastmemArena>`（硬件原子与 LL/SC、SMC 代码页只读失效、`fork`/COW/`mprotect`/`munmap`/revoke 与 `HardwareWait` 对接）；
  - 16 KiB 宿主页混合权限回退测试、`SYS_mremap` 自检回退、Android 真机 SELinux W^X + ART 信号链 + `x18` SCS 金丝雀验证。
- **验收标准**：
  - 多线程共享模式微基准（`guarded` / `readonly`）从 **14.8x native** 降至 **≤ 1.30x native**；
  - 多线程原子/LL-SC/SMC/fork 并发压测 1,000 次零失败；
  - 完整 Session 一致性测试、gVisor 关键回归集与 Android 真机 4 KiB / 16 KiB 实测全绿。

### Milestone 4：Android 切流与旧版清理（预计 2–3 天）
- **交付物**：
  - 将 Android 产品构建切换至 `trames-jit-v2`（或重命名为 `trames-jit`），跑通完整 Android 产物构建与真机端到端 smoke；
  - 完整移除旧版 `trames-jit` 的 33,100 行代码及相关废弃标志位（`regions`、`memory_groups`、`index_spans`、`shared_batches` 等），更新 `runtime/docs/architecture/` 索引与 paired pin。
- **回滚策略**：M1–M3 期间旧 `trames-jit` 保持未改动；M4 切流通过单个配对 Runtime/产品 commit 实现，如发现回归可按 paired pin 整提交回退，无持久化格式或磁盘 ABI 变更。

原生 CPU 的运行期扩展宣告取宿主 HWCAP/HWCAP2、参考 CPU 上限与原生已实现扩展的交集，
auxv 与 `/proc/cpuinfo` 使用同一份冷路径缓存配置，避免 libc 选择仅软件实现的
MOPS 等扩展。静态 FP/NEON/Crypto 编码表按宿主能力在编译时放行；不在生成热边
探测能力。未知代码页仍按字节验证，源指令在发布时按页排序去重，避免逐指令哈希。

共享 Arena 的 joined dirty 交接按既有 `HardwareWriteFrame` 分类维护写入发布集合：
私有常驻 RAM 每轮只发布一次 VM dirty 位，只有共享 provider 页保留逐页发布；
仅映射/COW 版本变化才重新校验受影响 binding。不得在每个 dirty 轮次扫描整个私有堆。

硬件资源等待被 pressure/统计 lease 包装时，包装后的等待须同时持有原始等待的 Arc，
直到唤醒或取消；资源端可以只注册 Weak。原始回调只持有包装等待的 Weak，避免环。
该生命周期规则仅位于实际阻塞边界，既不改变 guest futex 语义，也不增加热访存同步。

代码页的可选共享凭据变化/撤回时，先比较已编译的源指令；只有实际字节或执行权限
失效才因该页淘汰代码。连续已知源指令通过统一 `instruction_words_equal` 在原页借用
内批量核对，硬件页仍不提供不可变共享身份。追加块只修补本批次新增目标的历史
入边，新 slot 可在发布前直接指向旧目标，避免每次发布遍历/重写整个入边表。

代码源页元数据按不可变快照发布；worker 只在取得快照时短暂持有发布锁，
整池代码验证、页查询与 host borrow 均在锁外执行。可选代码页凭据归 worker
私有，稳定页索引允许追加时复用未变页凭据；源字集合变化的页须先撤回旧凭据。
快照不授予不可变 RAM 身份，也不延长 RX 执行指针寿命；后者仍由既有 Generation
持有和 reset/SMC 协议管理。禁止跨整次验证持有 VM 共享发布 Mutex 来串行化 worker。

SIGSEGV 恢复索引使用按代码 VA 展开的稀疏 radix，取代全进程固定槽位哈希表。
冷注册按需建立节点，每个 4 KiB leaf 覆盖 2 MiB 代码 VA；16 KiB 宿主页仍只注册
一个宿主 granule 槽。signal 路径只做固定深度原子指针读取和原有精确 site 二分。
索引节点驻留至进程退出，代码 VA 重用时复用；代码代退休即清空 leaf 槽并释放恢复
payload 与 RX 页。不得为普通访存添加索引操作、计数或屏障。

休眠、解释执行或资源等待中的 worker 仅持有代码代 Weak。使用私有 IBTC 的原生
入口前升级为强引用并核对代码代，强引用保持至汇编及恢复 stub 完全返回，随后释放。
失效 Weak/代码代变化须丢弃旧 IBTC 地址；代码编译只比较唯一代 ID，不为编译或私有
缓存的休眠生命周期额外保留退休 RX 池。

原 32 MiB 原型池只有 24 MiB RX，面对编译器等大型代码工作集会反复整池轮换。
通用上限调整为 256 MiB，并保持按 1 MiB chunk 需求分配；这是缓存驻留/内存占用的
取舍，Android LMK 与内存压力回收仍需真机验收。源页快照改为 256 页一组的不可变
chunk：发布只复制根指针表和改动的页组／源字集合，避免池扩大后每批复制所有页引用。

AdvSIMD 单结构访存（lane LD/ST1..4、LD1R..LD4R）按完整编码族验证并复用已有
structure 访存路径；仅重写地址 GPR，原样执行向量操作。写回在成功访存后更新 guest
基址。整数 LDP 用 scratch 暂存完整结果后更新 guest，无需跨页 Bail；向量 LDP／LD1..4 跨页冷端探测末字节后原生传输，并注册探测与实际传输各自的恢复表项。冷端仅保存受影响 Q 寄存器，在探测后并发 revoke 导致传输 fault 时恢复原值与宿主栈。跨页 store 仍沿既有检查边界处理部分写；1-byte 传输不发射跨页检查。非写回 pair／structure 复用已验证基址，写回或整数 load 覆盖基址时撤销该证明。

2026-12-06 并发与冷边修正：VM 强所有权归原 guest Memory／执行快照，fork 重新准备，
worker 结束 assignment 时释放 Arena／Cache 强引用，仅保留 VM／代码代 Weak 与私有
IBTC；源页证明也仅保留弱页身份和证明数值，不钉住已退出地址空间的源缓冲区。
`membase` 在正常 VM 生命周期内不变，热分发用 relaxed 原子读取（仅内核撤页失败时
置零禁用），不为读基址进入 Arena mutex；未变的映射／joined-write token 在锁外返回。
读投影升级同一物理分配的写权限时原地 mprotect，不先 PROT_NONE 再重建别名。

LL/SC 编译可跨至多 16 个后继指令查找配对 SC，允许跳出窗口的条件分支和普通访存，
不在窗口内调用 FP helper；未证明的序列仍交给既有软件 monitor。常规 64 条 fetch 在块尾出现 LR 时最多延至第 80 条以容纳完整窗口；跳出窗口的后向冷分支也必须检查 stop，前向出口不新增热检查。LDXP/STXP 与宿主
LSE CASP 原样执行并重写整数槽位，常见组合不借用额外宿主寄存器；少数 CASP 组合
使用同时覆盖正常／故障恢复的 64B 局部帧。检查型原子／acquire／release 使用同一
region 所有权内的裸指针 ARM 指令，不构造 guest 切片、不撤销硬件别名。

缺页投影使用信号报告的实际地址；PC-relative 整数／S/D/Q literal load 在编译期计算
地址。RAS 触底在汇编内重压哨兵、检查 stop 并查 IBTC，保持 NZCV。共享 active 索引
使用独立读写锁，读者不等待代码池分配／发布；persistent NEXT 不重新做整池验证。
RCpc/RCpc2、FlagM/FlagM2、CSSC 按宿主能力原生放行；MOPS、CMPBR、HBC、LSE128
在没有完整原生降低时不宣告。IC IVAU 检查翻译后发布 VM 局部 IC epoch，经 backend
state 钩子失效代码并通知执行者退出，覆盖 RW 写／RX 执行的双别名；该计数不使用
全会话共享代码 epoch，避免使其他进程的不可变代码失效。


2026-12-06 调度／冷边成本修正：抢占 token 与已武装的最早截止时间由原 queue mutex
统一管理。候选计算先扣除空闲槽位与已请求返回的容量；只有所需 deadline 比已武装
时间更早（包括从未武装变为有实际需求）才唤醒 embedding。owner 消费事件后在同一
mutex 内重算并替换 deadline，关闭发布／等待间隙；不为一般 rebind、已有空闲容量或
未提前的 timer/protocol deadline 发 socket 消息。生成代码仍是两指令 stop 检查。

worker 持久保留 instruction identity、epoch 数值和代码代三元证明；未变的 persistent
View 在 syscall／yield 重入时不扫描整池源页。源表发布另有低频 revision，追加／变化
的源记录才纳入验证。真正没有 byte observer 的硬件代码页保留小范围字节核对，不让
其迫使所有已证明页面重查；可执行普通存储首次迁为硬件存储时发布 VM 局部 IC epoch
撤销旧证明。证明与源表引用均不强持有已退出 VM 的 guest RAM。

宿主页大小按进程缓存。Arena resident 以 BTreeMap 按合并后的变更区间查询，仅核对
命中的宿主 granule；journal 失效或完整 fork/COW 快照仍执行必要的完整比较。连续
待撤销 alias 合为范围 mmap(PROT_NONE)：原 canonical gate 去重后按固定地址顺序取得，
全部物理别名撤除后再删除 gate 成员、释放 owner。已退役句柄不能重新激活，也不能在
目标地址复用后迟到撤页；跨 VM 共享 gate 的并发批次使用同一锁序。Vm::sync 在取得
Arena mutex 后再次核对版本，避免竞争者重复进行同一次同步。

Android BTI 代码区必须保持可合并的匿名映射来源：整个尚未发布的 chunk 最初为 RW，
在拆分权限前只写首字节以建立共同匿名页关系，之后各发布范围仅转为 RX|PROT_BTI。
已发布范围永不恢复可写，未发布尾部与链接区继续为 RW，任何范围均不同时 W+X。
不能让每个批次分别从 PROT_NONE 转 RW 后首次写入：真机 BTI 内核会保留每批独立
VMA，256 MiB 池尚未用满就可能撞到映射数上限。首字节按需触页，不预填整个代码池；
生成代码、guest 内存路径和回边检查均不增加指令。
