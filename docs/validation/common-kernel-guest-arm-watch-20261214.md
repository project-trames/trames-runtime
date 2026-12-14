# AArch64 Guest 定时器、信号文件描述符和 pselect6

[通用内核计划](../roadmap/trames-kernel-tramix-20261213.md#guest-内核同步与互斥锁) · 2026-12-14

## 验证结果

代码版本 `11d9ab18`。同一个 arm64 PIE 使用 [Debian 13 的加载器和 libc](common-kernel-guest-arm-debian-20261214.md)，在原生 Linux 与两个 Guest 后端运行。每个 Guest 后端跑整数、SIMD 和内核主动覆盖向量寄存器三个版本。每次检查进程返回值、输出、异常报告、栈界限和未实现系统调用集合。

| 用例 | 原生 Linux | macOS HVF | Linux 嵌套 KVM | Guest 内核栈最大观测值 |
|---|---:|---:|---:|---:|
| 定时器、信号文件描述符、pselect6 和 glibc 调用 | 31 | 93 | 93 | 11,952 字节 |
| UNIX 套接字、批量消息、eventfd 和 epoll | 28 | 84 | 84 | 11,952 字节 |
| Debian shell、coreutils、ABI 和连续 260 次 exec | 沿用上批对照 | 39 | 39 | 20,104 字节 |

表中各项均通过。统计覆盖指定用户程序和断言，未测应用吞吐或桌面交互延迟。

## 等待与恢复

- AArch64 的 85、86、87 号调用分别创建、设置和查询 timerfd。复用通用内核的参数解析、时长饱和、累计次数、周期相位和边缘状态。实现 TFD_IOC_SET_TICKS。读、查询和改期时依据 Guest 时钟结算，未读的周期定时器保持可读，避免每个周期都唤醒边缘触发的等待者。
- 74 号 signalfd4 的掩码跟随打开文件描述，信号来自读取任务的待处理队列。支持更新掩码、标准信号合并、实时信号排队、SIGCHLD、向量读取以及同一次读取返回多条完整记录。屏蔽中的信号可以唤醒订阅任务，普通信号处理仍遵守任务掩码。子进程改动共享掩码后，父进程下次收到信号会按新掩码重新判断。
- 72 号 pselect6 与 ppoll 共用等待和恢复逻辑，分别处理读、写、异常集合以及剩余时间。读写集合可对同一个描述符分别计数。仅等待异常时，单独的管道挂断不会提前结束等待。无超时的空集合可以让出执行槽，等待信号。
- 直接读取、ppoll、pselect6 和嵌套 epoll 都在 Guest 内运行。调度器为一个任务只保留一个硬件计时期限，从所有关注的定时器和调用自身超时中取最早值。改期、信号或其他事件到达后，原任务恢复地址空间并重新检查就绪条件。没有增加宿主计时线程或轮询循环。

## 原生对照捕获的差异

- Linux 在进入设备读取之前拒绝超出用户地址范围的缓冲区。用全一地址读取时，EFAULT 后仍能读到原有计数或信号。地址范围内未映射的指针在实际复制时失败，已取出的事件会被消费。普通缓冲区和向量导入共用 AArch64 地址上限。终端探针同时验证越界向量不消耗输入，Guest 另外验证第二段在复制时缺页只返回第一段。
- fork 后改变共享 signalfd 的掩码不能直接唤醒另一个进程的信号等待队列。最初只有子进程改掩码的原生实验超时，正式用例增加了后续信号和有限等待，验证父进程能够按新掩码接收信号。
- timerfd 和 signalfd 的 lseek 返回 0，指定偏移读取返回 ESPIPE。测试还检查 fstat、非阻塞切换、执行时关闭标志、信号打断和 SA_RESTART。

## 回归与边界

macOS 和 Linux 的 `trames-kernel-files` 各通过 69 项单元测试。macOS 的 Clippy 与格式检查通过。两端的 Alpine 交互终端、进程、管道、异步存储、v4 写入并重启读回均通过。静态双核抢占、压力与回收、暂停、同后端与双向跨后端快照恢复通过，负例检测到向量破坏。

本批覆盖单 vCPU 动态入口。文件描述符上限仍为 64，pselect6 每个集合占一个 LP64 字。进程与共享地址空间线程仍使用各自的启动配置。已对照 REALTIME、MONOTONIC 和 BOOTTIME。墙钟从启动样本推进，尚无运行时跳变来源，未验证 CANCEL_ON_SET 的真实时钟跳变、系统休眠期间的计时或物理唤醒。动态进程快照、文件系统套接字节点、完整 Debian 服务、amd64 和 WHPX 应用验证仍待完成。本批没有切换产品入口。

## 复现

按 [Debian 文件与运行器准备步骤](common-kernel-guest-arm-debian-20261214.md) 准备 `root` 和三个启动镜像。在 Runtime 根目录构建并运行。原生 Linux 测试环境需要支持 TFD_IOC_SET_TICKS。

```sh
clang --target=aarch64-linux-gnu -Wall -Wextra -Werror -O2 -ffreestanding \
  -fno-stack-protector -fpie -c tests/abi/guest/arm_watch.c -o target/watch.o
"$(rustc --print target-libdir)/../bin/rust-lld" -flavor gnu -m aarch64elf \
  -z max-page-size=4096 -pie --dynamic-linker /lib/ld-linux-aarch64.so.1 \
  target/watch.o "$root/usr/lib/aarch64-linux-gnu/libc.so.6" -o target/watch-probe
a=target/aarch64-unknown-none-softfloat/release
b=target/aarch64-unknown-none/release
if [ "$(uname)" = Darwin ]; then
    set -- target/arm-hvf
else
    set -- --native target/arm-kvm
fi
python3 -B tests/abi/guest/arm_watch.py "$@" "$root" target/watch-probe \
  "$a/arm.ram" "$b/arm.ram" "$b/clobber/arm.ram"
```
