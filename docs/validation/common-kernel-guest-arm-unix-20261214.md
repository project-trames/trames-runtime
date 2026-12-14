# AArch64 Guest 本地套接字、批量消息与事件等待

[通用内核计划](../roadmap/trames-kernel-tramix-20261213.md#guest-内核同步与互斥锁) · 2026-12-14

## 结果

测试代码版本 `0b364bd9`。使用[上一批的 Debian 13 arm64 文件和运行器](common-kernel-guest-arm-debian-20261214.md)，同一个动态 PIE 由 Debian glibc 启动。分别运行直接调用 Linux ABI 的用例和经 libc 运行的跨进程事件通知用例。原生对照运行于 Linux arm64，Guest 分别运行于 macOS HVF 和 Linux 嵌套 KVM。

| 用例 | 原生 Linux | HVF | KVM | Guest 内核栈最大观测值 |
|---|---:|---:|---:|---:|
| UNIX 套接字、eventfd、epoll | 28 | 84 | 84 | 11,792 字节 |
| Debian shell、coreutils、ABI 与连续 260 次 exec | 13 | 39 | 39 | 20,008 字节 |

全部通过。每个后端各跑整数、SIMD 和内核主动覆盖向量寄存器三种构建。逐次检查返回码、输出、异常报告、内核栈界限和未实现调用集合。删除了 Bash 对 198 号调用的豁免。名字服务缓存的路径在测试归档内不存在，连接按 Guest 路径查找结果返回，未启动 nscd。

## 实现与对照

- 在 AArch64 动态入口接入 198 至 212、242、243、269 号调用。涵盖 AF_UNIX 的流、数据报和顺序包，支持匿名对、抽象名称、自动命名、监听队列及 accept4。套接字共享文件描述符表、打开文件描述、读写向量和信号处理路径。描述符通过 SCM_RIGHTS 传递，支持 PEEK、CLOEXEC、控制区截断与凭据。Hosted 与 Guest 共用地址解析、通道、控制消息和批次进度逻辑。
- 收发阻塞时保留当前记录、用户缓冲区游标和必要的对象引用，让出执行槽。套接字和事件等待在 Guest 内订阅和唤醒，无须宿主锁。用 4 KiB 发送预算传输 24 KiB，MSG_WAITALL 分段消费并核对每个字节。批量传输覆盖零长度记录、截断、部分成功、跨调度点继续、MSG_WAITFORONE 及剩余超时写回。
- 原生对照发现 recvmmsg 的第二条记录因无效地址失败时，Linux 返回首条成功记录的数量，同时保存 EFAULT。Guest 现通过 poll 报告错误，SO_ERROR 读取一次后清零。还验证了监听端在 accept 前关闭时的 ECONNRESET、普通信号打断、SA_RESTART、接收超时禁止重启和 SIGPIPE。
- 19 至 22 和 441 号调用共用事件计数器和 epoll 观察状态。监听项弱引用打开文件描述，处理 dup、关闭与 fd 复用。覆盖边缘触发、单次触发与重新启用、嵌套和环检测、错误输出指针、临时信号掩码及跨进程唤醒。ppoll、管道和终端复用事件订阅。
- 动态入口将原已保留的 24 到 26 MiB 管理区用作额外的小对象分配池。编译期校验页表和映射元数据边界。压力用例同时保持 12 对流套接字，每端积压 6,000 字节，再逆序读回与关闭。

## 范围与限制

动态入口仍限单 vCPU，每个进程最多 64 个描述符。该命名空间最多 32 个套接字，每端发送预算上限 8 KiB，最多保留 128 组在途描述符。可能形成引用环的传递返回 EOPNOTSUPP，尚无 UNIX 套接字环回收。epoll 不支持 EPOLLEXCLUSIVE。批量接收的 timespec 按记录间隔检查，空队列阻塞时使用套接字的接收超时。

文件系统路径连接按 Guest 目录和权限解析。只读归档不能建立套接字节点，v4 可写目录目前只授权创建普通文件。未接入 IP 网络、宿主套接字、完整 Debian 服务或动态进程快照。未切换产品执行入口，本批没有 WHPX、Firefox 或图形性能结论。

## 回归与复现

macOS 和 Linux 各通过 32 项通用网络测试、69 项 VFS IPC 相关测试和 4 项分配器测试。两端通过 Alpine、交互终端、进程与管道、v4 写入及重启读回、异步存储等待。静态双核抢占、压力与回收、暂停、同后端及双向跨后端快照恢复通过，向量负例均被检测到。amd64 整数和 SSE 构建及指令检查通过，未运行 amd64 虚拟机。

在 Runtime 根目录设置 `root` 指向上一批解包的 Debian 树。使用同一份 PIE 在两个后端运行。Linux 端额外加原生对照。

```sh
clang --target=aarch64-linux-gnu -Wall -Wextra -Werror -O2 -ffreestanding \
  -fno-stack-protector -fpie -c tests/abi/guest/arm_unix.c -o target/unix.o
"$(rustc --print target-libdir)/../bin/rust-lld" -flavor gnu -m aarch64elf \
  -z max-page-size=4096 -pie --dynamic-linker /lib/ld-linux-aarch64.so.1 \
  target/unix.o "$root/usr/lib/aarch64-linux-gnu/libc.so.6" -o target/unix-probe
a=target/aarch64-unknown-none-softfloat/release
b=target/aarch64-unknown-none/release
if [ "$(uname)" = Darwin ]; then
    set -- target/arm-hvf
else
    set -- --native target/arm-kvm
fi
python3 -B tests/abi/guest/arm_unix.py "$@" "$root" target/unix-probe \
  "$a/arm.ram" "$b/arm.ram" "$b/clobber/arm.ram"
```
