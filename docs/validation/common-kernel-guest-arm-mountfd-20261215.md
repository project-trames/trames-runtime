# AArch64 Guest 描述符挂载接口与 tmpfs 共享视图

[通用内核计划](../roadmap/trames-kernel-tramix-20261213.md#guest-内核同步与互斥锁) · 2026-12-15

## 结果

Guest 可以通过描述符创建 tmpfs，在未挂载的目录树内写入文件、挂载子树，再把整棵树移入可见目录。克隆的目录与原目录共享 inode、数据、文件映射和容量。两个视图能分别设置挂载属性，原挂载卸载后克隆仍可访问。

Debian systemd 作为 PID 1 启动时，HVF 和 Linux 嵌套 KVM 均在 5 秒超时，运行器记录的 ENOSYS 列表均为空。临时 HVF 跟踪观察到 devpts 挂载成功，`fsopen("cgroup2")` 从 ENOSYS 变为 ENODEV，传统挂载 cgroup2 与 cgroup 也返回 ENODEV。跟踪仅保留有限的调用和路径前缀，无法确定最后等待的原因。没有观察到测试服务完成，诊断插桩未提交。

## 文件系统与生命周期

- [通用挂载层](../../crates/trames-kernel-files/src/mount.rs)统一 fsconfig 的参数形态检查、fsmount 和 mount_setattr 的属性位转换。区分传统 MS_*、新接口的时间属性字段、只读与符号链接限制。Hosted 与 Guest 分别负责凭据、内存、描述符与发布。
- [Guest 描述符接口](../../guest/aarch64/files/mount_fd.rs)接入 open_tree、move_mount、fsopen、fsconfig、fsmount、fspick、mount_setattr。文件系统上下文由打开文件对象持有，dup 和 fork 共享进度。能够从挂载中取回上下文并更新容量或只读状态。读取用户参数时涵盖冷页，二进制数据、路径和 fd 类型的配置参数没有被当成字符串处理。
- [挂载树](../../guest/common/mounts.rs)把文件系统实例和各个挂载视图分开。挂载上下文保留文件系统，打开文件、映射和 cwd 同时保留实际访问的挂载。递归克隆在私有树内构造边，移动前拒绝循环。递归切换只读先检查所有子挂载的写者，遇到忙碌的子树时不修改已检查的父挂载。
- [tmpfs](../../guest/common/ramfs.rs)在一个实例内维护名字和页，按访问它的挂载返回目录项。绑定和克隆复用实例，不复制文件数据。局部只读属性与通过 fsconfig 更改的文件系统只读状态分别生效。重新配置时保留未指定的额度，低于已使用容量的请求失败。

## 原生 Linux 对照

本地 AArch64 Linux 使用独立私有挂载命名空间和临时目录。对照确认了三项之前容易误判的行为。

1. fsconfig 的负描述符返回 EINVAL，未打开的正描述符返回 EBADF。
2. fsmount 因描述符耗尽返回 EMFILE 后，原上下文的创建阶段已经结束。即使恢复描述符上限，再调用 fsmount 仍返回 EBUSY，使用新上下文能成功。
3. 有写者时，通过 fsconfig 把 tmpfs 改为只读返回 EBUSY。即使之后关闭写者，旧上下文继续拒绝设置与提交。再次 fspick 后可以完成更改，所有绑定视图都能看到结果。

[Hosted 挂载实现](../../crates/trames-vfs/src/mounts/fd.rs)和 Guest 同步调整了这些行为。Hosted 覆盖别名、保留的写者及 overlay 上层映射。

## 验证

- [14 个场景](../../tests/abi/guest/arm_mountfd.c)覆盖创建、移动、局部与递归属性、重配置、耗尽、非法参数、静态子树、fork、devpts、回收、共享映射、递归克隆和绑定。原生 Linux 通过其中 11 组。HVF 与嵌套 KVM 各在整型、SIMD 和向量破坏检查镜像上通过 42 次挂载启动，存储请求为零，最大内核栈用量 17,216 字节。
- 按[上一批](common-kernel-guest-arm-pty-20261214.md)口径，每端通过 1,410 次动态场景，包含 24 次 systemd 离线工具测试。另通过 D-Bus、终端、管道、进程、Alpine 和等待回归。PID 1 超时单列。
- 两端静态单核与双核、抢占、时钟、压力、持锁暂停与向量负例通过，各恢复 8 次双核快照并检测出快照和向量损坏。六种 AArch64 和两种 amd64 镜像通过指令审计。
- macOS 和 Linux 各通过 trames-kernel-files 103 项、trames-vfs 82 项和 trames-linux 4 项，通用文件层 Clippy 和 trames-linux 全特性检查通过。macOS 另通过 trames-vfs 库与测试 Clippy。

## 范围

针对单执行 CPU 的 AArch64 动态引导环境。当前支持 tmpfs、devtmpfs、devpts、sysfs 和 proc 的挂载构造。没有实现 devpts 克隆、文件级克隆、共享传播、用户命名空间 ID 映射或特殊文件系统的二进制配置。最大 AArch64 镜像的初始化段末端为 `0xed008`，距保护页 `0xef000` 只余 8,184 字节。后续先扩展映像布局再接入 cgroup2。未切换产品默认后端，未测 WHPX 或 Firefox。

## 复现

按[前批说明](common-kernel-guest-arm-tmpfs-20261214.md#复现)构建探针，名称改为 mountfd。原生对照需在允许创建独立挂载命名空间的 AArch64 Linux 测试环境中使用 `--native`。探针对照仅在临时目录创建挂载。

```sh
a=target/aarch64-unknown-none-softfloat/release
b=target/aarch64-unknown-none/release
python3 -B tests/abi/guest/arm_mountfd.py "$runner" "$root" target/mountfd-probe \
    "$a/arm.ram" "$b/arm.ram" "$b/clobber/arm.ram"
python3 -B tests/abi/guest/arm_systemd.py --pid1 "$runner" "$systemd_root" "$a/arm.ram"
```
