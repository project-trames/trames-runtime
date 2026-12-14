# AArch64 Guest 身份权限与 Debian D-Bus 通信

[通用内核计划](../roadmap/trames-kernel-tramix-20261213.md#guest-内核同步与互斥锁) · 2026-12-14

## 真实应用验证

代码版本 `c11c6a37`。使用 Debian 13 arm64 的 dbus-daemon 和 dbus-send 1.16.2-2，配套 glibc、动态加载器和发行版共享库。私有 session bus 仅允许当前 UID，以 EXTERNAL 认证。测试程序用管道接收服务端打印的地址和 GUID，依次启动两个独立客户端，检查 ListNames 返回 org.freedesktop.DBus 和 :1.0，NameHasOwner 返回 true。最后发 SIGTERM，校验三个子进程全部成功退出并回收。

| 连接 | 原生 Linux | Apple HVF | Linux 嵌套 KVM | Guest 未实现调用号 |
|---|---:|---:|---:|---|
| UNIX 抽象地址 | 1 | 3 | 3 | 26、43、434、436 |
| /tmp 下的路径 | 1 | 3 | 3 | 26、43、53、434、436 |

Guest 每端覆盖整数、SIMD 和主动覆盖向量寄存器三种镜像。12 次诊断运行回复均与原生一致，最大内核栈占用 20,752 字节。原生 Linux 使用随机抽象名称和独立临时目录，未连接系统总线。

**严格验收仍失败。** 修改前 HVF 两种地址已经能够交换消息，共触发 9 个不同的 ENOSYS。现在 capget、clock_getres、getresuid 和本次触发的 prctl 选项已进入内核。剩余 inotify_init1、statfs、pidfd_open、close_range 和仅路径方式触发的 fchmodat。服务报告无法初始化 inotify，路径套接字不能设置 0777。固定启动配置还限制每个表 64 个描述符，申请提高到 65,536 被拒绝。不能用这些结果推断 systemd、桌面会话或 WHPX 产品已通过验收。

## 身份与权限

- ARM 动态入口接入通用内核 credential_entry 和 credential_call。覆盖 UID/GID、真实、有效、保存和文件系统 ID、附加组、capget/capset 和身份相关的 prctl 选项。跨线程能力查询按存活 TID 定位。受限于引导堆，每任务附加组预算为 16 KiB，4,096 个 ID 以内正常处理，具备权限的更大合法请求返回 ENOMEM，超过 65,536 返回 EINVAL。
- 线程拥有各自的身份与 no_new_privs，地址空间共享 dumpable。普通 fork 复制该标志，exec 成功后根据新身份和程序及加载器可读性重建。私有引导卷按 nosuid 处理。exec 失败或等待存储时丢弃候选状态，辅助向量使用最终身份，真实和有效身份不同时设置 AT_SECURE。跨进程 robust list 查询使用通用检查规则。
- 支持已有实时、单调及启动时钟的 clock_getres，根据虚拟计数器频率向上取整到纳秒。与身份相关的用户缓冲区在执行调用前准备冷页。

## 覆盖与复现

新增 query、capabilities、sharing、groups、restrict、inspection、exec 共 7 组，在两个后端各通过 21 次，最大内核栈 16,624 字节。覆盖无效指针和版本回写、线程共享和子进程隔离、组列表边界和失败回滚、能力撤销、远程读取权限及 exec 成败。前三组另在原生 Linux 上执行。macOS 和 Linux 分别通过 7 项通用身份测试及对应 Clippy。

两端各通过缓存与加载 213 次、目录与路径 132 次、UNIX 套接字 84 次、事件与等待 93 次、Debian 程序 39 次、Alpine 可写卷 162 次，以及终端、进程、管道、存储等待和 Alpine 应用回归。六种镜像完成构建和指令检查，用户程序二进制比较一致。

沿用 [Debian 引导步骤](common-kernel-guest-arm-debian-20261214.md) 和 [存储运行器](common-kernel-guest-arm-cache-20261214.md#复现)。在原 root 上增加同一发行版的 dbus-bin、dbus-daemon、libdbus-1-3、libapparmor1、libaudit1、libcap-ng0、libcap2、libexpat1、libsystemd0，保留 libselinux1 和 libpcre2-8-0。在 Runtime 根目录执行，root 为发行版解包路径，runner 为支持 --store 的本机运行器。

```sh
for name in credentials bus; do
    clang --target=aarch64-linux-gnu -Wall -Wextra -Werror -O2 -ffreestanding \
      -fno-stack-protector -fpie -c "tests/abi/guest/arm_$name.c" -o "target/$name.o"
    "$(rustc --print target-libdir)/../bin/rust-lld" -flavor gnu -m aarch64elf \
      -z max-page-size=4096 -pie --dynamic-linker /lib/ld-linux-aarch64.so.1 \
      "target/$name.o" "$root/usr/lib/aarch64-linux-gnu/libc.so.6" -o "target/$name-probe"
done
a=target/aarch64-unknown-none-softfloat/release
b=target/aarch64-unknown-none/release
set -- "$a/arm.ram" "$b/arm.ram" "$b/clobber/arm.ram"
python3 -B tests/abi/guest/arm_debian.py --credentials "$runner" "$root" target/credentials-probe "$@"
python3 -B tests/abi/guest/arm_bus.py --diagnose "$runner" "$root" target/bus-probe "$@"
```

Linux arm64 加 --native 做原生对照。移除 --diagnose 可以复现严格检查失败。诊断选项只允许上述已知缺口，仍检查回复、退出码、异常、栈和子进程计数。
