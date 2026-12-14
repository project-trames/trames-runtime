# AArch64 Guest 挂载传播与 systemd 根目录共享

[通用内核计划](../roadmap/trames-kernel-tramix-20261213.md#guest-内核同步与互斥锁) · 2026-12-15

## 结果

Debian systemd 257 在 PID 1 设置根挂载递归共享时，先前会收到 EOPNOTSUPP。这批在 HVF 和 Linux 嵌套 KVM 均通过服务内的行为验证。

[测试服务](../../tests/abi/guest/arm_propagation.c)直接在根目录的两个挂载点创建 tmpfs 和绑定视图。服务自身不设置传播类型。在第一处新挂载子目录并写入标记，第二处必须看得到。再从第二处卸载，第一处的标记必须消失。只有成功退出，PID 1 才会主动关机。重新挂卷后检查服务保存的 cgroup 路径。另在三种 HVF 镜像的默认私有根下绕过 PID 1 直接运行同一探针，三次都在跨视图读取标记处返回 204，符合负例预期。

## 挂载语义

- [通用文件层](../../crates/trames-kernel-files/src/mount/propagation.rs)统一转换 shared、slave、private、unbindable，处理同组最后一个成员退出和上游关系变化。[Hosted](../../crates/trames-vfs/src/mounts/propagation.rs)保留原有命名空间同步和组引用。[Guest](../../guest/common/mount_propagation.rs)在现有文件执行上下文内维护本地组号，普通读写路径无需查传播关系，也不调用宿主挂载服务。
- [mount](../../guest/aarch64/files/mount.rs) 和 [mount_setattr](../../guest/aarch64/files/mount_fd.rs)共用递归选择与状态更新。递归操作只选当前树，根目录不包含分离树和内部 shmem。先检查所有写者再提交只读及传播属性。绑定视图可分别设为只读。
- 新挂载、绑定、递归克隆、移动和卸载按父挂载关系传播。同组双向接收，下游只接收上游事件，子目录绑定只接收所在范围内的事件。禁止直接克隆 unbindable，递归绑定时剪去该子树。参考 [Linux 共享子树文档](https://docs.kernel.org/filesystems/sharedsubtree.html) 和 [mount_namespaces(7)](https://man7.org/linux/man-pages/man7/mount_namespaces.7.html)。
- 发布前计算所需槽位并暂时保留所有副本。已有局部覆盖挂载时，将收到的挂载插在它下方，卸载后恢复原挂载点。普通卸载检查目标和受影响视图的使用情况。延迟卸载保留打开描述符仍能访问的子树。

## 验收

1. [传播探针](../../tests/abi/guest/arm_propagation.py)在原生 AArch64 Linux 上通过 17 组，每组使用独立的私有挂载命名空间和临时目录。Guest 另测根递归和 32 个公开挂载槽位的边界。三处共享挂载仅剩两个空槽时，连续 50 次返回 ENOSPC 且三个原目录均可见，释放一个槽位后再次挂载成功。每端三种镜像各 19 组，合计 57 次，均无存储请求，内核栈最高 21,864 字节。
2. [systemd 验收](../../tests/abi/guest/arm_systemd.py)增加传播失败日志检查和独立的服务探针。每端三次常驻服务检查通过。默认、共享密钥环、系统参数和挂载传播四组服务分别跑有终端和无终端模式，合计每端 24 次主动关机及 24 次重新挂卷读回。常驻 PID 1 的单独诊断仍由五秒看门狗结束，该窗口与主动关机期间只记录到 bpf（280）返回 ENOSYS。
3. 按上一批口径，HVF 与 Linux 嵌套 KVM 每端通过 1,863 次动态场景，含本批 57 次。另通过 D-Bus、Alpine、终端、管道、存储等待、静态多核、抢占、向量负例及每端八次双核快照恢复与损坏检测。
4. macOS 和 Linux 各通过公共文件层 95 项、Hosted VFS 挂载相关 239 项、公共文件层 Clippy 和 Session 全特性检查。六种 AArch64 和两种 amd64 镜像通过指令审计。AArch64 栈保护页前最少余 32,848 字节，常量区最少余 5,448 字节。

## 范围

动态 Guest 仍是单 vCPU、单启动挂载命名空间。此批不提供跨命名空间传播、用户命名空间 ID 映射、启动归档目录的绑定克隆或 devpts 的多视图复制。启动根接受传播设置，尚不支持用 mount_setattr 改写归档根的普通挂载属性。仍有 O_TMPFILE、netlink、内存压力通知等缺口。未验证完整发行版启动、WHPX、code-server 或 Firefox。

## 复现

沿用[前批构建和运行器](common-kernel-guest-arm-keys-20261215.md#复现)，将探针源文件换成 arm_propagation.c，输出为 propagation-probe。第一条 Python 命令可在有挂载权限的 AArch64 Linux 测试机增加 `--native`，先对照私有命名空间内的相对路径用例。

```sh
a=target/aarch64-unknown-none-softfloat/release
b=target/aarch64-unknown-none/release
set -- "$a/arm.ram" "$b/arm.ram" "$b/clobber/arm.ram"
python3 -B tests/abi/guest/arm_propagation.py "$runner" "$root" target/propagation-probe "$@"
python3 -B tests/abi/guest/arm_systemd.py --poweroff --propagation target/propagation-probe "$runner" "$systemd_root" "$@"
```
