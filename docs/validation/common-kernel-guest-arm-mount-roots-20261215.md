# AArch64 Guest 挂载树、换根和资源额度

[通用内核计划](../roadmap/trames-kernel-tramix-20261213.md#guest-内核同步与互斥锁) · 2026-12-15

## 挂载和描述符额度

[通用挂载策略](../../crates/trames-kernel-files/src/mount.rs)统一 Hosted 与 Guest 的初始 `fs.mount-max` 为 100,000。[Guest 挂载表](../../guest/common/mounts.rs)按需增加槽位，回收后复用空位。原有位图把挂载、传播接收方、命名空间副本及未发布的树都挤在同一个 32 槽表里。现在[按命名空间计费](../../guest/common/mount_propagation.rs)，包含初始根、内建 proc 和已提供的卷。内部 shmem 不占公开挂载额度。移动已挂载的树不重复计费，分离的树在发布时计费。传播到多个接收者前先检查每个命名空间的新增量。超过配额返回 ENOSPC，降低配额保留已有挂载。物理内存不足仍可能先返回 ENOMEM。

[文件表](../../crates/trames-kernel-files/src/lib.rs)继续按空闲区间分配编号。Guest 初始 RLIMIT_NOFILE 软、硬限制为 1,024 和 1,048,576。两种部署共用 LP64 位图的上下界，`nr_open` 最小 64，最大 2,147,483,584。调低系统上限不关闭已有 FD。移除 epoll 用默认 FD 上限限制注册数量的检查，保留实际内存准入。最高合法编号只验证稀疏分配。

## 绑定、换根与生命周期

- [挂载来源](../../guest/common/mount_backing.rs)覆盖归档、持久卷、内建 proc 和已有挂载。普通文件可绑定到文件，目录可绑定到目录。`mount` 和 `open_tree` 复用视图复制，递归时保留子挂载并剪掉 unbindable 子树。同一文件的绑定共享设备和 inode，各自拥有挂载编号和属性。持久卷的查找、读写、目录游标和元数据操作使用原有授权。
- [pivot_root](../../guest/common/mount_pivot.rs)先验证目录、挂载根、祖先关系和共享传播约束，再交换连接。第一次换根时将隐式挂载变成可移动对象。支持把旧根放在新根下的子目录、连续换根，以及在同一点堆叠后延迟卸载旧根。私有命名空间按新的挂载引用重建工作目录，即使原始归档索引相同。
- [chroot 和 fs_struct](../../guest/aarch64/files/context.rs)检查目录、搜索权限和 CAP_SYS_CHROOT。绝对路径、绝对符号链接和根处的 `..` 使用任务根。工作目录和已打开的外部目录 FD 仍可用。getcwd 对根外的工作目录标记 `(unreachable)`。读取 proc 挂载表时按目标任务的根裁剪视图。
- 本批覆盖 AArch64 单执行 CPU Guest 已有文件系统。用户命名空间及 idmapped mount、外部文件系统驱动和多卷持久化未加入。当前仍有启动归档节点、tmpfs 名称、任务数和物理内存方面的独立约束。未把所有 Linux 挂载选项或全部资源规模列为已验收。

## 验收与剩余问题

- macOS、Linux 各通过 98 项通用文件测试和 107 项 VFS 定向测试，Clippy 与工程边界检查通过。六种 AArch64 镜像通过指令、布局检查。原生 Linux 在独立私有挂载命名空间通过文件绑定、连续换根、同点堆叠、错误与权限、chroot 五组对照。
- HVF 和嵌套 KVM 各覆盖 51 组，三种镜像每端运行 [12 个绑定和换根场景](../../tests/abi/guest/arm_bind.c)。初轮 memfd 仍要求第 33 个挂载失败。改为设置明确配额后，在 128 个显式挂载占满额度时验证内部共享内存。另一次独立回归复现私有命名空间继承错误工作目录引用，修正后两端重跑受影响的 15 组及管理器、发行版启停。其余组沿用本批首轮结果。
- [挂载压力测试](../../tests/abi/guest/arm_mount.c)完成 1,024 层叠挂、满额拒绝、提高限额后同一树 FD 重试、逐层卸载和槽复用。[传播验证](../../tests/abi/guest/arm_propagation.c)覆盖多接收方失败原子性及大命名空间复制。FD 验证包括 65,536 个稠密描述符、默认最后一个编号 1,048,575、提升额度后的 1,999,999 和 LP64 最后一个编号 2,147,483,583。未实测同时驻留 10 万挂载或百万打开文件。
- 两端各 24 次管理器相关启动。共 72 次 Debian 默认目标启停，含可写 /var/lib 48 次、只读 24 次。36 份控制台日志通过，156 份删改事件或注入 `226/NAMESPACE` 的日志均被拒绝。[启动验收](../../tests/abi/guest/arm_default.py)将该错误列为回退。运行器仍记录 ENOSYS 220、230、280。
- Debian 仍有两个失败单元。只读 /var/lib 时 logind 停在 238/STATE_DIRECTORY。可写布局下已通过命名空间初始化，logind 本体以 1/FAILURE 退出。独立 HVF 跟踪确认 `pivot_root(".", ".")` 和 `umount2(".", MNT_DETACH)` 均成功，随后 `socket(AF_NETLINK, SOCK_RAW | SOCK_NONBLOCK | SOCK_CLOEXEC, NETLINK_KOBJECT_UEVENT)` 返回 EPROTONOSUPPORT。logind 的 manager_startup 同时报无法创建 udev 监听器。下一步按协议处理 Netlink 端口、组播订阅、收发、选项、等待和设备事件来源。ldconfig 仍缺发行版二进制。本批未测 Windows WHPX 或 Firefox 性能。

## 复现

沿用[前批](common-kernel-guest-arm-random-20261215.md#复现)的运行器、三种镜像、Debian 输入、探针构建方式与两种启动布局。重新编译 arm_bind、arm_mount、arm_propagation、arm_capacity、arm_sysctl、arm_memfd 对应的 C 探针。原生对照需在具备 CAP_SYS_ADMIN 的 Linux 测试机运行，仅 arm_bind 的五个原生场景使用临时私有挂载命名空间。

```sh
cargo test --locked -p trames-kernel-files --lib
cargo test --locked -p trames-vfs --lib -- mounts:: sysctl:: fd_table:: descriptor_ops::
sudo python3 -B tests/abi/guest/arm_bind.py --native "$runner" "$root" target/bind253-probe
for name in bind mount propagation capacity sysctl memfd
do
    python3 -B "tests/abi/guest/arm_${name}.py" "$runner" "$root" "target/${name}253-probe" "$integer" "$simd" "$clobber"
done
```
