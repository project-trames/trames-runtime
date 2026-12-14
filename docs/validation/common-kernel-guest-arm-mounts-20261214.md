# AArch64 Guest 挂载生命周期与 UTS 命名空间

[通用内核计划](../roadmap/trames-kernel-tramix-20261213.md#guest-内核同步与互斥锁) · 2026-12-14

实现提交 `c4d9b7a9`。Debian 13 的原版 systemd 257.13 已通过早期 sysfs 和 devtmpfs 挂载。**PID 1 仍未启动目标服务**。本批限于动态单 vCPU 引导环境，共用 Linux 规则，挂载状态保存在 Guest 中。

## 早期启动实测

[上批](common-kernel-guest-arm-systemd-20261214.md)在 mount 返回 ENOSYS 后冻结。本批沿用同一份 20,715,520 字节归档和 5 秒看门狗。开发期间在 HVF 临时记录调用参数和错误码，定位后移除了记录代码。最终镜像在 HVF 和嵌套 KVM 各运行一次独立的 PID 1 诊断，都超时，未实现调用位图中只有 430。

| 调试镜像中的观察 | 结论 |
| --- | --- |
| 两次 mount 的目标均为 `/proc/self/fd/3`，初次解析得到 ENOENT | systemd 已经打开目录，须从当前任务的描述符表取得被引用的路径 |
| 接入描述符路径后两次 mount 成功，后续还看到了 /proc 的挂载和卸载 | 早期挂载已越过，原来的冻结点消失 |
| 尝试创建 /dev/shm 和 /dev/pts 得到 EROFS，检查 /run 后尝试的挂载返回 ENODEV | devtmpfs 目前只提供固定设备。需要可写临时文件系统与 devpts |
| `fsopen("cgroup2")` 得到 ENOSYS，检查 /sys/fs/cgroup 后两次传统挂载均得到 ENODEV | 已观察到回退。需要实际 cgroup 文件系统及任务状态，单加 fsopen 入口无法解决 |
| 后续还有 /sys/fs/pstore 和 /sys/fs/bpf 探测，打开 /dev/console 成功 | 尚未证明哪个失败最终导致停留。控制台空输出不能作为启动成功的证据 |

## 代码边界

- [通用挂载规则](../../crates/trames-kernel-files/src/mount.rs)与 Hosted 共享旧标志格式、访问时间策略、statfs 标志编码和 umount2 参数检查。[Guest 入口](../../guest/aarch64/files/mount.rs)要求初始命名空间的 CAP_SYS_ADMIN，走现有缺页准备和路径重试。无宿主挂载、宿主路径解析或新增服务线程。
- [Guest 挂载表](../../guest/common/mounts.rs)在归档和可写卷之间保留 32 个挂载槽，每棵固定树最多 32 个节点。支持 sysfs、proc、devtmpfs 的引导子集、这些树内目录的非递归绑定、重新挂载、覆盖、嵌套、普通和延迟卸载。绑定别名共享设备与 inode，挂载号单调分配。打开的文件描述、当前目录和活跃子挂载阻止普通卸载。延迟卸载先移除外部入口，旧引用仍可遍历子树。最后一个引用释放后，后续挂载操作可回收槽位。
- [描述符路径](../../guest/aarch64/files/fdinfo.rs)通过打开的节点解析，支持目录枚举、读链接、fdinfo 和 statx 对照。支持节点目标的路径跳转，未提供对任意匿名描述符的重新打开。sysfs 报告动态配置的单个 CPU，devtmpfs 提供 null、console 和交互配置下的 tty。非交互 console 使用引导输入输出。devtmpfs 的 size 记录容量上限，当前没有可分配给用户的文件页。
- [UTS](../../guest/aarch64/process/uts.rs)统一 uname、sethostname、setdomainname。Guest 任务共享初始 UTS 对象，锁内只拷贝固定大小的名称。Hosted 和 Guest 均按低 32 位检查长度，输入失败不发布修改。
- 未实现任意归档或可写卷绑定、挂载传播、新挂载 API、可写 tmpfs、devpts、cgroup2 或独立挂载与 UTS 命名空间的创建。当前没有 Windows WHPX 与 Firefox 性能数据。

## 验证

- HVF 和 Linux 嵌套 KVM 各通过 1,059 次动态场景。沿用上批统计集合，每端增加 12 组[挂载与 UTS 探针](../../tests/abi/guest/arm_mount.c)各三种镜像，覆盖旧句柄、挂载身份、嵌套、延迟卸载、容量与复用、设备、控制台、权限、跨进程共享和可写卷挂载点。每端包含 24 次原版 systemd 离线工具。额外通过 D-Bus、终端、管道、进程、Alpine 和存储等待测试。挂载探针只在隔离 Guest 运行。
- 六种 ARM 镜像通过指令审计和用户程序一致性检查。两端静态单核、双核、抢占、持锁暂停、计时器、内存压力、向量负例通过。amd64 线程及双核并行镜像通过构建和指令审计。
- macOS 和 Linux 各通过 trames-kernel-files 96 项、Hosted 挂载 74 项、通用 query 12 项、Hosted UTS 与布局回归 12 项。trames-kernel-files Clippy 及 trames-vfs、trames-linux 全特性构建检查通过。

## 复现

沿用[上批引导目录与运行器](common-kernel-guest-arm-systemd-20261214.md#复现)。按 [D-Bus 探针](common-kernel-guest-arm-dbus-20261214.md#覆盖与复现)的编译命令将探针名改为 mount。最后一条单独执行，保留真实的非零结果。

```sh
a=target/aarch64-unknown-none-softfloat/release
b=target/aarch64-unknown-none/release
set -- "$a/arm.ram" "$b/arm.ram" "$b/clobber/arm.ram"
python3 -B tests/abi/guest/arm_mount.py "$runner" "$root" target/mount-probe "$@"
python3 -B tests/abi/guest/arm_systemd.py "$runner" "$root" "$@"
python3 -B tests/abi/guest/arm_systemd.py --pid1 "$runner" "$root" "$a/arm.ram"
```
