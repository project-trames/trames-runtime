# AArch64 Guest Netlink 设备事件与 logind

[通用内核计划](../roadmap/trames-kernel-tramix-20261213.md#guest-内核同步与互斥锁) · 2026-12-15

M6，Runtime `bb636168`。可写 /var/lib 下 Debian 的 systemd-logind 已能创建监听、进入运行态、响应关机并正常退出。默认传播与私有 /run 都通过。只读布局仍报告 238/STATE_DIRECTORY。

## 协议与资源

- [Guest Netlink](../../guest/aarch64/files/unix/route.rs) 在同一网络命名空间按协议分配端口，绑定、自动分配、连接和断开、单播、组播、订阅、报错、等待都跟随打开的套接字。地址导入允许 128 字节 sockaddr_storage，Unix 地址仍由自己的解析器限制长度。最初 PID 1 在设置回环地址时传 128 字节，过早拒绝使 sd-netlink 触发断言。
- [通用网络层](../../crates/trames-kernel-net/src/netlink/uevent.rs) 编码事件及 ACK。Guest 的 sysfs 以实际挂载树确定 cpu0/uevent 和 kernel/uevent_seqnum，合成事件只在该实例内分发。向内核端口注入事件要求创建时和发送时均具备 SYS_ADMIN，指定用户目的端需要 NET_ADMIN。权限和报文字段参考 Linux [kobject](https://github.com/torvalds/linux/blob/master/lib/kobject_uevent.c) 与 [Netlink](https://github.com/torvalds/linux/blob/master/net/netlink/af_netlink.c)。
- [经典 BPF](../../crates/trames-kernel-net/src/filter.rs) 的验证和执行由 Hosted 与 Guest 共享。接收端过滤后再入队，支持查询、替换、锁定、移除，MSG_PEEK 与控制消息截断沿用同一编码。实测 Linux 单播过滤器返回 4 时，6 字节发送和接收都返回 4。
- 移除 Guest 的 256 个套接字、128 组 SCM_RIGHTS、128 条回复等固定额度。套接字受文件描述符、文件对象和内存额度约束，在途描述符按真实 uid 计数，队列按发送或接收缓冲区、记录开销及 Unix 数据报策略分配。冷页测试显式申请一块大小的发送窗口。普通读写不走宿主套接字。

## 验证

- macOS 和 Linux 各 42 个通用网络测试、17 个 Hosted 定向测试通过。Clippy 与执行边界检查通过。六种 AArch64 镜像通过指令和布局检查。
- Linux 在私有网络和挂载命名空间通过 7 组对照，包含同时打开并绑定 300 个套接字，发送 150 组在途描述符，最后一个引用释放后复用端口。Guest 额外覆盖 cpu0 合成事件、跨进程唤醒、序号、降权和注入 ACK，原生对照不写主机 sysfs。
- HVF 和 KVM 各 53 套回归通过，含每端 27 个事件和 21 个路由场景。首次缓存测试因旧默认窗口假设失败，修正探针后两端均重跑完整缓存套件通过。另有每端 24 次管理器启动检查。
- 两端共 72 次 Debian 默认目标启动和关机，36 份控制台记录及 204 次反向断言通过。可写布局的 24 份控制台记录均确认 logind 正常启动、退出，剩余失败启动单元为 ldconfig。原始根目录缺少该程序。补入匹配的 libc-bin 并挂载可写 /etc 后，独立诊断定位到无 PT_INTERP 的静态 PIE 在 execve 返回 ENOEXEC。
- 当前仍是单 vCPU 和隔离回环网络。覆盖 ROUTE 查询和 KOBJECT_UEVENT，未验证物理设备热插拔、外部网卡、完整 udev 数据库或多网络命名空间。此处的过滤器和挂载事件结果不能代替桌面图形性能验收。

## 复现

沿用[挂载根验证环境](common-kernel-guest-arm-mount-roots-20261215.md#复现)，在 Runtime 目录执行。原生对照只在 Linux 上使用。

```sh
for name in uevent route cache; do
    clang --target=aarch64-linux-gnu -Wall -Wextra -Werror -O2 -ffreestanding -fno-stack-protector -fpie -c tests/abi/guest/arm_$name.c -o target/$name.o
    "$(rustc --print target-libdir)/../bin/rust-lld" -flavor gnu -m aarch64elf -z max-page-size=4096 -pie --dynamic-linker /lib/ld-linux-aarch64.so.1 target/$name.o "$root/usr/lib/aarch64-linux-gnu/libc.so.6" -o target/$name-probe
    python3 -B tests/abi/guest/arm_$name.py "$runner" "$root" target/$name-probe "$integer" "$simd" "$clobber"
done
sudo python3 -B tests/abi/guest/arm_uevent.py --native "$runner" "$root" target/uevent-probe
```
