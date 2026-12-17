# AArch64 Guest 外部命令、子进程与 SIGCHLD

> 历史记录。相关探针已于[第 422 批](common-kernel-session-lifecycle-20261218.md)迁到生产 Session。下文命令对应当时版本。

[通用内核计划](../roadmap/trames-kernel-tramix-20261213.md#guest-内核同步与互斥锁) · 2026-12-14

## 验证范围

Runtime `19c3c34e` 在[异步存储](common-kernel-guest-arm-store-wait-20261214.md)上运行原版 Alpine 3.22.6 的 BusyBox 与 musl。Apple Silicon 上的 HVF 和本机 Linux 虚拟机内的 KVM 各验证整数内核、完整 SIMD 保存、入内核后主动清空向量再恢复三种构建。每次启动独立虚拟机，测试卷位于临时目录。

| 场景 | 两端合计 | 检查内容 |
| --- | ---: | --- |
| 原版 shell | 54 | true 和 false 的退出码、子 shell 变量隔离、嵌套命令和环境、连续创建 8 个子进程、共享文件位置、子进程切换目录、后台等待、空设备、原地 exec |
| Linux ABI 探针 | 6 | 非法等待参数、父子 PID、错误路径和指针、坏 ELF、失败后保留 CLOEXEC 描述符、WNOWAIT、阻塞与恢复信号掩码、寄存器、回收后 ECHILD |
| 固定容量探针 | 6 | 参数过多返回 E2BIG，成功 exec 后关闭 CLOEXEC 描述符并复位处理函数，拒绝第 5 个进程，WNOHANG 清空信息，指定 PID 等待，复用槽位后 EL0 越权读取以 SIGSEGV 结束子进程 |
| 合计 | 66 | 150 次创建、126 次成功 exec、132 次子进程等待停放、150 次消费退出记录。两端都没有出现未实现调用或未释放的启动堆对象 |

在原生 AArch64 Linux 上另跑了 9 组 shell 和 1 组 ABI 对照。原生侧显式指定同一发行版的动态加载器与 BusyBox，文件写入改到临时目录。固定容量和内部物理地址仅适用于 Guest。探针用通用寄存器读取入口参数个数，再对齐 SP，兼容直接启动 musl 时栈偏移一个机器字的情况。

## 文件和状态归属

- `memory/address.rs` 管理私有页表和 64 KiB 用户栈。初始进程沿用原池，另 3 个槽用独立的 2 MiB 物理区。fork 复制已驻留的私有页，空页和共享零页保留缺页行为。切换时先撤销旧映射、完成本地 TLB 失效，再接入新页表和栈。额外 8 MiB 由运行器匿名映射，启动包仍为 14 MiB。
- `files.rs` 管理各进程的描述符表、当前目录和 umask。复制描述符时共享打开对象和偏移，异步打开的完成结果回到发起者的表。根目录提供空设备，供后台任务处理标准输入。
- `files/launch.rs` 和 `common/exec.rs` 先复制调用者参数和环境，检查权限、PIE、解释器、段和新栈布局，成功后替换映射、关闭 CLOEXEC 描述符，重置备用栈、处理函数、TLS、通用与浮点寄存器。每次使用单独的 16 字节随机样本。
- `schedule/family.rs` 将单调 PID 的退出记录与可复用槽位分离。复用通用内核的 clone 准入、Wait、Call 和 Record。被阻塞的父进程保留等待请求，恢复其地址空间后再写出 wait4 或 waitid 结果。子进程退出时可将后代交给初始进程。
- `process/signals.rs` 处理 SIGCHLD 合并、屏蔽、挂起唤醒及信号帧。原生跟踪显示 BusyBox 在后台任务等待中使用 WNOHANG、rt_sigprocmask 和 rt_sigsuspend。信号处理完成后通过 rt_sigreturn 恢复。探针故意改写 X19 和 Q31，检查返回后的标量与向量两端字节。只能从用户帧恢复 NZCV，异常级别和中断屏蔽由 EL1 控制。

## 回归与复现

六种内核构建通过指令检查。两端另通过 90 次只读 Alpine 运行、6 次只读边界检查、84 次异常启动拒绝、168 次持久化应用启动、12 次文件探针与重启读回、42 组异步等待及对应重启读回。静态双核调度、定时、抢占、内存回收和向量破坏对照通过，生成 24 份同构建快照，48 次本地与跨后端恢复通过。

在 Runtime 根目录沿用[存储卷构建步骤](common-kernel-guest-arm-store-20261214.md#复现)，重新构建镜像和运行器，使用相同的 runner、rootfs、native、a 和 b 变量。仅对可信验收包使用原生模式。

```sh
clang --target=aarch64-linux-gnu -c tests/abi/guest/arm_process.S -o target/process.o && "$(rustc --print target-libdir)/../bin/rust-lld" -flavor gnu -m aarch64elf -z max-page-size=4096 -pie --dynamic-linker /lib/ld-musl-aarch64.so.1 target/process.o -o target/process-probe
python3 -B tests/abi/guest/arm_process.py $native "$runner" "$rootfs" target/process-probe \
    "$a/arm.ram" "$b/arm.ram" "$b/clobber/arm.ram"
```

`PROCESS` 行依次统计创建、成功替换、子进程等待停放、消费退出记录、地址空间切换。抢占会改变切换次数。这里的计数用于检查行为，不用于比较后端速度。

## 尚有限制

动态启动仅用一个 vCPU。进程形式限于 SIGCHLD 且不指定新栈的 clone，私有进程与共享地址空间线程组暂不能混用。最多 4 个同时驻留的进程、16 条未回收的子进程记录。初始进程退出会结束启动会话。每个进程的程序窗口为 2 MiB，支持带解释器的动态 PIE。参数与环境合计最多 128 项、4096 字节，每个启动会话最多 256 次成功替换。

信号源目前限于子进程通知，尚未覆盖一般信号发送、任意阻塞调用被信号打断及重启、完整资源用量统计和作业控制。仍需管道、交互终端、按需文件加载、更大地址空间和动态快照。五端只同步 Runtime 引用，产品运行路径未切换。本轮没有测 Windows WHPX、Debian、Firefox 或 Vulkan 性能。
