# 原 Session 在 amd64 KVM 与 WHPX 运行 Alpine

[通用内核计划](../roadmap/trames-kernel-tramix-20261213.md#guest-内核同步与互斥锁) · 2026-12-16

代码提交 `e58f0ecb`，第 383 批。

## 接管范围

[原 Session](../../crates/trames-session/src/lib.rs) 与 [VFS 启动](../../guest/common/launch.rs) 在 ARM64 EL1 和 amd64 CPL0 各自运行。两个后端都从原 Runtime 创建 Linux 任务，按原系统调用表处理调用、等待、信号与退出。此次没有新增 Guest 系统调用表或文件、任务状态机。

| 原调用方 | 现在的实现 | 保留与移除 |
| --- | --- | --- |
| ARM64 Session 的 Cpu、Timer、Space、Tables | [通用执行层](../../guest/common/cpu.rs) 和原 Memory | 删除 ARM64 私有的执行循环外层、页表遍历、租约、写发布和计时策略。由各 ISA 提供寄存器和页描述符、刷新与异常入口 |
| 两端启动镜像 | [同一链接布局](../../guest/common/session.ld)、[同一打包工具](../../tests/abi/guest/arm_session.py) | 分开引导跳板、常驻代码、只读数据、带保护页的栈和堆。架构参数选择高地址基址和页表格式 |
| 原 ARM64 随机页 | [共用设备](../../guest/common/entropy.rs) | ARM64 用 MMIO，amd64 用端口。消耗一页后请求下一页，进程没有独立游标 |
| Hosted amd64 KVM 的异常分类 | [原 Linux 分类器](../../crates/trames-kernel/src/signal/x86_64.rs) | 继续由 Memory 决定修复缺页或交付错误。用户页无法指向内核页表或监控器提供的缓冲区 |

[amd64 入口](../../guest/amd64/session/entry.S) 在进入 Rust 前撤掉低地址恒等映射。通过 TSS 切换内核栈，经 SYSCALL 或 IDT 保存用户状态，经 IRETQ 返回。只在内核态使用整数指令，基线任务状态包含 x87、MXCSR、XMM0–15、FS 和 GS。每次完成用户运行回到 Session 时捕获段选择子和隐藏基址。启用 NX 和内核写保护，用户根只共享最后一个 supervisor PML4 项。用户地址空间退出后写回空用户区的内核 CR3，之后才释放旧页租约。定时器按绝对 TSC 截止时间和虚拟 APIC 频率换算，空闲时 STI/HLT。

两端首次载入都在 Memory 返回 InvalidRange。原因是 amd64 的 Linux 地址上限扣除了最后一个保护页，不能直接用作要求为二次幂的硬件窗口大小。现在由 ABI 上限取覆盖它的二次幂，具体页的准入仍受 Linux 上限约束。未改动 Hosted JIT 的窗口。

## 验收证据

| 测试 | amd64 KVM | Windows Dev WHPX | ARM64 HVF | ARM64 嵌套 KVM |
| --- | --- | --- | --- | --- |
| Alpine 3.22.6 minirootfs | 22/22 | 22/22 | 22/22 | 22/22 |
| 静态程序、访问隔离和寄存器 | 11/11 | 11/11 | 9/9 | 9/9 |
| Debian 13 arm64 程序子集 | 未运行 | 未运行 | 15/15 | 15/15 |

- 每份输入单独启动，逐字节比对退出码、标准输出和标准错误。原生 Linux amd64 同机对照通过发行版 15 项、静态 init 和 10 项[架构探针](../../tests/abi/guest/amd64_session.S)。其余 7 项发行版扩展与预期输出对照。原生对照用未提权的进程，访问异常通过终止信号核对。
- amd64 内核读、写、执行，未映射、只读写入和 NX 取指均得到 SIGSEGV。UD2、INT3 和除零分别得到 SIGILL、SIGTRAP 和 SIGFPE。静态 init 包含线程、futex、权限变更、代码发布与文件描述符复用，输出 `Trames init`，退出 37。
- 复合探针切换 FS/GS、读取 9,000 字节随机数、发送信号并在处理程序清空向量，随后经历无系统调用的长循环。返回后核对两个通用寄存器、TLS、x87、MXCSR、所有 16 个 XMM。整个用例 KVM 记录 159 次用户抢占，WHPX 记录 28 次。计数覆盖整个程序，未独立计量循环内的次数。
- 每端 32 项仅调用一次 KVM_RUN 或 WHvRunVirtualProcessor。复合探针调用三次，其中两次补充随机页。这是用户态监控器的进入次数，不能计作硬件 VM exit 总数。
- Release 指令审计覆盖 amd64 3,945,248 条、ARM64 3,541,131 条。统一链接脚本前后两架构的静态 RAM 镜像逐字节相同。最终打包代码重新生成的全部 33 份 amd64 输入均与实测输入相同。原启动路径仍可在 HVF、amd64 KVM 和 WHPX 启动原静态程序。

## 时间与剩余工作

计时从首次进入虚拟处理器前至最终返回，包含内核启动和适用时的内存根目录导入，排除创建 VM 和打包。下表为不同机器的单次观测，单位为毫秒。

| 程序 | amd64 KVM | WHPX | 两端用户访存或取指异常数 |
| --- | ---: | ---: | ---: |
| 静态 init | 14.63 | 11.44 | 21 |
| Alpine shell 参数 | 125.20 | 67.53 | 221 |
| Alpine shell 20,000 次循环 | 224.55 | 93.97 | 227 |
| 64 KiB 二进制输入输出 | 149.02 | 77.98 | 521 |

单 vCPU、可信输入、128 MiB 临时内存板。基线档案尚未启用 AVX。多核失效、物理内存动态授予、持久存储、外部唤醒和网络图形设备仍有原启动路径的调用方，尚未切换产品默认值。缺页和 CR3 重载的成本还需单独测量。没有验收完整 Debian amd64、Windows 桌面、浏览器、Vulkan 或 Hosted 产品性能。

## 复现

在 Runtime 根目录使用安装了 x86_64-unknown-none、LLVM 工具和 clang 的构建机生成镜像。监控器使用 [KVM](../../tests/abi/guest/kvm.c) 或 [WHPX](../../tests/abi/guest/whpx.c)，同时保留同目录 timing.h、extent.h、session.h。KVM 端使用下列命令。Windows 开发者终端用 `cl /W4 /WX /O2 tests\abi\guest\whpx.c WinHvPlatform.lib` 构建，监控器路径改为 whpx.exe。每个程序都应在带超时的外层运行。

```sh
python3 -B tests/abi/guest/arm_session.py target/session-x86 --amd64
cc -pthread -std=gnu11 -Wall -Wextra -Werror -O2 tests/abi/guest/kvm.c -o session-kvm
timeout 30 ./session-kvm target/session-x86/session.ram --capture
python3 -B tests/abi/guest/arm_session_check.py --kernel target/session-x86/kernel --monitor ./session-kvm --amd64-probes
python3 -B tests/abi/guest/arm_session_check.py "$alpine_x86_64" --kernel target/session-x86/kernel --monitor ./session-kvm
```

Alpine 官方 minirootfs 3.22.6 x86_64 的 SHA256 为 `27694aaa55fd7a9e3ef596e0ad4eb66802308bb20172b17030cd5f4d8ae9bac2`。发行版原生对照可在 Linux amd64 上为最后一条命令加 `--native`。跨主机时也可在构建机生成每个输入的 RAM 文件，传给目标机的监控器加 `--capture` 后比对原始结果。本轮 Windows 使用此方式。
