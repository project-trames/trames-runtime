# AArch64 Guest 匿名临时文件与只读挂载

[通用内核计划](../roadmap/trames-kernel-tramix-20261213.md#guest-内核同步与互斥锁) · 2026-12-15

## 结果

Debian systemd 257 先前在 `/run/systemd/propagate/.os-release-stage/os-release` 使用 O_TMPFILE 时收到 EOPNOTSUPP。HVF 和嵌套 KVM 的控制台中这条失败日志已消失。[服务内探针](../../tests/abi/guest/arm_tmpfile.c)另外在 /run 创建零链接的临时文件，写入后用 linkat 发布，关闭原描述符，再通过新路径读取、核对内容并删除。以上步骤和 cgroup 归属检查都成功后，PID 1 才主动关机。

## 生命周期和只读挂载

- [公共打开规则](../../crates/trames-kernel-files/src/open.rs)与 [Hosted 文件系统](../../crates/trames-vfs/src/tmpfile.rs)共享首次链接的条件。创建时带 O_EXCL 的临时文件不能发布。目标已存在或跨挂载时仍可重试。成功发布后可继续创建普通硬链接，最后一个名字删除后不能借旧描述符恢复。参照 [open(2)](https://man7.org/linux/man-pages/man2/open.2.html) 与 [linkat(2)](https://man7.org/linux/man-pages/man2/link.2.html)。
- [Guest tmpfs](../../guest/common/ramfs.rs)直接创建匿名 inode。它占用原文件系统的 inode 和数据额度，创建时没有可查找或可枚举的目录项。原路径引用跟随父目录改名，proc 描述符链接显示 `#<ino> (deleted)`。通过描述符、映射或 fork 保留的引用继续有效。最后一次释放时记录槽位，在已有回收点释放。命名别名独立计数，关闭临时描述符不会删除已发布的文件或提前结束 inode 监听。
- [只读切换](../../guest/common/mounts.rs)按原生对照修正。仍有写者时，切换绑定视图只读返回 EBUSY。普通 remount 还要检查整个 tmpfs 的写者。只读文件系统不能通过单独清除一个视图的只读标记恢复写入。旧的 tmpfs 和文件句柄测试允许持有可写描述符时切换只读，现改为验证先失败、最后一个写者关闭后成功。
- 范围限于 Guest 内存文件系统。独立持久卷与 procfs 均用 EOPNOTSUPP 拒绝匿名创建。尚未给持久存储协议增加匿名对象操作。动态应用仍为单 vCPU，本批没有切换产品执行后端。

## 验证

1. [原生对照](../../tests/abi/guest/arm_mount_cases.py)每个用例独占 Linux 私有挂载命名空间和临时目录。通过临时文件 19 组、挂载传播 17 组和挂载描述符 11 组。Guest 每种镜像另测不支持的文件系统和初始只读挂载。三种镜像每端合计 60 次临时文件场景，均无存储请求，最高内核栈占用 21,640 字节。
2. HVF 与 Linux 嵌套 KVM 各通过 1,923 次动态场景，含上述 60 次。额外检查 D-Bus、Alpine、终端、管道、存储等待、静态多核、抢占、向量破坏检测以及每端八次双核恢复和损坏检测。
3. [systemd](../../tests/abi/guest/arm_systemd.py)每端三次常驻服务检查通过。默认、共享密钥环、系统参数、传播和临时文件五组服务分别运行有终端及无终端模式，每端 30 次主动关机及 30 次重新挂卷读回。独立常驻 PID 1 诊断仍由五秒看门狗结束，该窗口和主动关机期间只记录到 bpf（280）返回 ENOSYS。
4. macOS 和 Linux 各通过公共文件层 96 项、Hosted VFS 相关 38 项、公共文件层 Clippy 与 Session 全特性检查。六种 AArch64 和两种 amd64 镜像通过指令审计。AArch64 栈保护页前最少余 28,752 字节，常量区最少余 6,304 字节。

## 下一阶段的实际输入

本地 code-server 4.141.0 Linux arm64 验收包的 `lib/node` 为 122,893,672 字节，SHA-256 为 `0f8949d1028f6d61506b2d5bc57e7e6fe893d7b1997509b7847294fc9c616584`。在原生 ARM64 Linux 以普通用户运行，版本为 v24.21.0，表达式计算、定时器回调和异步 stat 均通过。

仅将此程序、加载器和六个运行库装入启动归档就需要 128,327,680 字节。[打包器](../../tests/abi/guest/arm_alpine.py)在启动 VM 前按 67,108,864 字节上限拒绝。ELF 为 ET_EXEC，首段起点 0x400000，两个加载段总跨度 103,225,992 字节，入口 0x7dbd34。[现有加载器](../../guest/common/exec.rs)面向从 512 MiB 开始的 64 MiB 动态 PIE 窗口。后续需要处理固定虚拟地址与内核映射的隔离、用户地址范围及归档容量。尚未进入 Guest Node 用户态，未测 code-server 就绪时间、WHPX 或 Firefox。

## 复现

沿用[探针构建与运行器](common-kernel-guest-arm-keys-20261215.md#复现)，构建 arm_tmpfile.c、arm_tmpfs.c、arm_handle.c，输出为 tmpfile-probe、tmpfs-probe、handle-probe。原生 AArch64 Linux 测试机可在第一条 Python 命令加 `--native` 并省略镜像参数，仅运行原生参考组。

```sh
a=target/aarch64-unknown-none-softfloat/release
b=target/aarch64-unknown-none/release
set -- "$a/arm.ram" "$b/arm.ram" "$b/clobber/arm.ram"
python3 -B tests/abi/guest/arm_tmpfile.py "$runner" "$root" target/tmpfile-probe "$@"
python3 -B tests/abi/guest/arm_systemd.py --poweroff --tmpfile target/tmpfile-probe "$runner" "$systemd_root" "$@"
```
