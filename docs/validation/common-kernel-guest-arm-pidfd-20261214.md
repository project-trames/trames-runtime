# AArch64 Guest 进程描述符、等待与 fdinfo

> 历史记录。相关探针已于[第 422 批](common-kernel-session-lifecycle-20261218.md)迁到生产 Session。下文命令对应当时版本。

[通用内核计划](../roadmap/trames-kernel-tramix-20261213.md#guest-内核同步与互斥锁) · 2026-12-14

## 功能范围

代码版本 `32e4a1d7`。M6 的 AArch64 单 vCPU 动态入口使用通用内核的 [Descriptor 和 WaitKey](../../crates/trames-kernel-files/src/pid/descriptor.rs)、信号输入和等待协议。进程和线程在 Guest 内创建、通知和唤醒。读取冷文件映射仍使用存储队列。

| 接口 | 本批实现与验证 |
|---|---|
| 434 pidfd_open | 进程与线程、NONBLOCK、CLOEXEC、重复打开、退出后回收前再打开、错误编号 |
| 424 pidfd_send_signal | 权限、信号 0、指定线程、线程组、进程组、排队信号、停止与继续、跨页输入。调页时保留已接受的对象和复制进度 |
| 438 pidfd_getfd | 在进程间复用凭据、能力和 dumpable 检查。复制的描述符设置 CLOEXEC，共享位置和可变状态，源进程退出后仍可用 |
| 220 clone、435 clone3 | 支持现有 fork、vfork 和共享地址空间线程组合的 CLONE_PIDFD。legacy 复用 parent_tid 地址，clone3 允许两个不同的输出。验证失败回滚、表满、父子隔离和线程共享 |
| 95 waitid、260 wait4、ppoll、epoll | P_PIDFD、WNOWAIT、WNOHANG、非阻塞 EAGAIN、自动回收、边沿通知及槽位复用 |

[创建与退出](https://github.com/project-trames/trames-runtime/blob/65c827283b9a8e7e946aa0006219d1833c018caa/guest/aarch64/schedule/family/pidfd.rs)按进程记录保存身份。fork 在发布 pidfd 前完成父地址检查、子地址空间及文件表复制。非组长线程退出后直接进入已回收状态。进程退出后可以读到就绪状态，信号 0 仍成功，获取文件描述符返回 ESRCH。父进程回收后 poll 额外报告 HUP，旧句柄无法作用于复用执行槽的新任务。Hosted 的线程创建策略保持原样。

## 真实应用中发现的差异

- 原生 Linux 跟踪确认 Debian 的 libdbus 在 pidfd_open 后读取 /proc/self/fdinfo。仅接入系统调用时，Guest 的服务日志将 PID 打印成了 18446744073709551615。加入[动态 fdinfo](../../guest/aarch64/files/fdinfo.rs)后，原版服务报告 pid=2 和 pidfd=4。数字目录项按已发布描述符生成。支持相对目录、枚举、stat、statfs、分段和定位读取。pidfd 的 Pid 和 NSpid 在回收后为 -1，重新从头读取会刷新。
- 原生 signalfd 记录中线程定向信号的 si_code 是 -6，进程定向是 0。libc 等待接口显示的结果不同，探针直接检查内核输出。另补齐普通文件 F_SETFL 共享状态和 O_NOATIME 权限检查。
- [D-Bus 诊断](../../tests/abi/guest/arm_bus.py)不再接受任何 ENOSYS。两种地址在两端三种镜像共 12 次均完成两个客户端请求和进程回收。诊断模式只允许一条附带正确进程身份的限额警告。严格模式仍受描述符上限 64 无法提升至 65,536 影响。

## 验证与限制

- Apple 和 Linux 各通过 28 项通用内核 clone、pidfd、信号与等待测试及 Clippy。六种 ARM 构建通过指令检查和用户程序二进制比较。共用线程校验改动还通过 amd64 线程和双 vCPU 并行镜像编译与指令检查。
- [同一程序](../../tests/abi/guest/arm_pidfd.c)在原生 Linux arm64 通过 17 组。Guest 另含降权、execve 继承和跨页信号输入。HVF 与 Linux 嵌套 KVM 各执行 20 组乘三种镜像，共 120 次，pidfd 场景最高内核栈占用 16,928 字节。
- 两端各覆盖 942 次场景运行，含 pidfd 60、inotify 63、元数据 24、文件系统信息 30、缓存 213、路径 132、UNIX 套接字 84、事件等待 93、Debian 应用 39、身份权限 21、描述符 21、Alpine 可写卷 162。另通过终端、管道、进程、Alpine 应用和存储等待回归。最后修正线程信号来源码后，HVF 复跑受影响的组，复用其余通过结果。
- 本批仅提供 self/fdinfo 子树和基础字段、pidfd 与信号掩码字段。更完整的 procfs、命名空间类 pidfd ioctl、通用 clone3 资源组合、进程与线程混合调度、多 vCPU 动态入口仍待推进。没有测量 Windows WHPX 或 Firefox 性能。

## 复现

使用[存储运行器](common-kernel-guest-arm-store-20261214.md)和[Debian 引导目录](common-kernel-guest-arm-debian-20261214.md)。按[第 205 批编译命令](common-kernel-guest-arm-dbus-20261214.md)将 name 设为 pidfd。在 Runtime 根目录运行以下命令。支持线程 pidfd 的原生 Linux arm64 可额外传入 --native。

```sh
a=target/aarch64-unknown-none-softfloat/release
b=target/aarch64-unknown-none/release
python3 -B tests/abi/guest/arm_pidfd.py "$runner" "$root" target/pidfd-probe \
    "$a/arm.ram" "$b/arm.ram" "$b/clobber/arm.ram"
```
