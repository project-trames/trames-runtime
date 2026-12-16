# 原 Session 启动 Alpine 和 Debian 动态程序

[通用内核计划](../roadmap/trames-kernel-tramix-20261213.md#guest-内核同步与互斥锁) · 2026-12-16

代码提交 `a3d33afe`，第 382 批。

## 一份内核和一次根文件系统导入

从 [trames-distro](../../crates/trames-distro/src/rootfs.rs) 抽取原有的 [VFS 导入器](../../crates/trames-vfs/src/rootfs.rs)。两种部署都在未发布的文件系统中检查路径、容量、源文件范围和链接，按目录、文件、硬链接的依赖顺序创建 inode，逆序恢复权限、所有者和时间戳。Hosted 继续读取原 tar 流。测试打包工具解码 tar 并传入不可变记录，不在宿主文件系统展开 Guest 路径。

[通用启动代码](../../guest/common/launch.rs) 从原 VFS 查找可执行文件，用 `Runtime::load_file_with_options` 取得原执行租约。由 Session 加载 musl 或 glibc、建立进程、处理文件和信号。输入及标准输出、标准错误分别通过已有 CapturedOutput 发送和回收。监控器验证终止时仍存活的内存范围，无固定长度输出截断。运行过程中无需宿主代理 Linux 系统调用。

## 调度、时钟和共享内存

- 旧入口的 [GIC 与虚拟计时器](../../guest/aarch64/gic.rs) 提取为共用 ARM64 适配。沿用调度器的时间片与更早的执行截止时间。短系统调用复用已设置的绝对截止时间。EL0 IRQ 保存原用户上下文并向 Session 返回 Yield。执行器等待截止时间时使用 WFI，离开任务前解除本地定时器。
- `ls` 在两个后端均触发 SIGBUS。现场为 vDSO 读取共享时钟数据时页表适配返回 BackingIo(95)。现在 [原页导入](../../guest/common/session.rs) 校验完整页、地址对齐及 RAM 区间，保留原共享页租约。时钟取样与计时器使用相同的 CNTVCT 时域。memfd 的共享别名和私有写时复制也走这一入口。
- 初始随机页用尽曾导致 9,000 字节的 getrandom 失败、连续 exec 误报参数过长。抽取旧入口的[随机页设备](../../guest/aarch64/entropy.rs)，按需整页补充。每个 VM 有独立游标，用户程序无法映射设备或供给页。设备补充会进入监控器。

## 运行证据

[验收脚本](../../tests/abi/guest/arm_session_check.py) 使用同一份 ARM64 softfloat Release 内核。静态审计覆盖 3,542,713 条指令，无宿主系统调用或超调用。逐次启动 VM，对照退出状态和两路输出。

| 程序 | Apple HVF | Linux ARM64 嵌套 KVM |
| --- | --- | --- |
| Alpine 3.22.6 完整 minirootfs，原 15 项和 7 项扩展 | 22/22 | 22/22 |
| Debian 13 arm64 用户程序子集，13 项和 2 项 memfd | 15/15 | 15/15 |
| 静态 ELF、7 项访问隔离与抢占后寄存器检查 | 9/9 | 9/9 |

- 原生 ARM64 Linux 对照通过 Alpine 的 15 项发行版用例和 Debian 的 15 项用例。其余 Alpine 扩展直接比对预期结果，含管道、后台子进程、进程替换、硬链接后修改、标准错误、连续计算和二进制 64 KiB 输入输出。
- Debian 覆盖 dash、bash、glibc、260 次连续 exec、信号恢复、线程注册、robust futex、文件映射、共享页别名、封印与 fork。ABI 探针按原测试关闭 glibc 的自动 rseq 注册，单独检查用户注册。
- 静态程序保持 Q0–Q31、FPCR、FPSR、TLS 有效，在无系统调用的计算段后校验全部状态。HVF 记录 68 次用户抢占，KVM 记录 67 次。Alpine sleep 的硬件等待计数分别为 1、1。
- macOS 与 Linux 各通过 3 项原发行版测试和 4 项新增 VFS 导入测试。旧 ARM64 入口重建并在 HVF 通过启用 GIC 的静态启动、Alpine 参数传递与 sleep 检查。

## 性能观察

260 次 exec 这一项包含启动、根文件系统导入和运行。单次观测 HVF 为 287 ms，嵌套 KVM 为 3.59 s。两端均记录 80,649 次用户访存或取指异常，分别记录 0 和 2,391 次抢占。测试环境和虚拟化层次不同，不能据此归因，仍需分开测量导入、页表退役、重建与定时器开销。

## 复现和边界

在 Runtime 根目录按[上批步骤](common-kernel-session-el1-20261216.md)生成 Release 内核和监控器。Debian 使用[原引导目录及探针](common-kernel-guest-arm-debian-20261214.md)和 [memfd 探针](common-kernel-guest-arm-memfd-20261215.md)。Linux 可另加 `--native`。

```sh
python3 -B tests/abi/guest/arm_session_check.py "$alpine" --kernel target/session/kernel --monitor ./session-monitor
python3 -B tests/abi/guest/arm_session_check.py "$debian" --debian-probe "$probe" --memfd "$memfd" --kernel target/session/kernel --monitor ./session-monitor
./session-monitor target/session/session.ram preempt-fp
```

单独运行自选的动态程序时，传入 tar 根目录镜像、环境变量和参数。监控器在 `CAPTURE` 行报告退出码、标准输出和标准错误的字节数，随后按顺序输出两段原始数据。

```sh
python3 -B tests/abi/guest/arm_session.py target/session-alpine --rootfs "$alpine" --env PATH=/bin:/usr/bin --argv /bin/sh -c 'cat /etc/alpine-release'
./session-monitor target/session-alpine/session.ram --capture
```

当前是可信单 vCPU 启动环境，测试板内存 128 MiB。启动档案与导入后的可写 VFS 都占用 RAM。无截止时间的外部唤醒、多核、持久卷、网络设备、图形与 amd64 特权部署仍待接入。原入口仍有存储、设备和多核调用方。这里没有验证完整 Debian 桌面、Windows WHPX 或产品性能。
