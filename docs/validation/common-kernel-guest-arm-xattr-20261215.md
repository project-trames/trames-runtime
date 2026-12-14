# AArch64 Guest 扩展属性与跨引导持久化

[通用内核计划](../roadmap/trames-kernel-tramix-20261213.md#guest-内核同步与互斥锁) · 2026-12-15

## 已实现的范围

源码 `e5c3cba8`。单 vCPU AArch64 Guest 接入 5–16 和 463–466，覆盖 set、get、list、remove 四组操作的路径、不跟随末尾符号链接、文件描述符以及相对目录接口。[入口和恢复逻辑](../../guest/aarch64/files/xattr.rs)处理空路径、间接参数、二进制值、长度查询、短缓冲区和错误返回。Linux 原生对照确认，O_PATH 描述符即使配合 AT_EMPTY_PATH 也会被 listxattrat 拒绝。

- [通用文件层](../../crates/trames-kernel-files/src/xattr.rs)与 Hosted VFS 共用名称判定、创建和替换条件、属性数与字节计量。每个 inode 最多 128 项，名称含结尾零与所有值合计不超过 65,536 字节。空值和不存在分开处理。Guest 对 `user.*` 检查读写权限和粘滞目录属主权限，缺少 CAP_SYS_ADMIN 时隐藏 `trusted.*`，列举长度也不泄露这些名称。
- tmpfs 按 inode 保存，硬链接、重命名和删除后仍打开的文件共享数据。cgroup2 目录按组保存，删除后新建同名组不会继承旧值。两者都在 Guest 内操作，成功变更投递 IN_ATTRIB。
- [存储协议](../../guest/common/store_abi.rs)升级到 TRMOBJ09。持久卷通过已有存储队列按带代次的句柄处理。普通文件和目录使用保留的描述符，链接和 socket 使用提供方持有的父目录与当前直接子项，禁止跟随目标。名称位于控制包，单次写入和大回复使用 0x160000 至 0x170000 的 EL1 专用区，短回复复用原窗口。没有由 Guest 指定的宿主地址或新增线程。
- 只有完成序号匹配才接收结果。读取结果在复用窗口前归发起任务持有，恢复到发起方页表后才写用户地址。若输出页仍需调入，保存结果再等待，不重复原存储操作。创建或替换失败保留旧值，也不发出成功通知。

## 验证

- [18 个场景](../../tests/abi/guest/arm_xattr.c)在 HVF 与 Linux 嵌套 KVM 上分别通过三种镜像共 54 次，内核栈最高 21,048 字节。每端 27 次本地场景均无存储请求。大值使用 7 字节带终止符的名称和 65,529 字节数据，覆盖超额替换回滚、重启读取、冷文件映射输入与输出。人为延迟存储时父子进程复用相同虚拟地址，各自读取正确值，每次提交和完成均为 5 次。原生 AArch64 Linux 另通过基本操作、别名、错误、通知及 `*at` 五组对照。
- 按[上一批](common-kernel-guest-arm-cgroup-20261215.md)口径，两端各通过 1,500 次动态场景，包含本批新增 54 次。另通过 D-Bus、终端、管道、进程、Alpine、存储等待及静态多核、抢占、时钟、压力和向量负例，每端恢复 8 次双核快照并检测到刻意损坏。六种 AArch64 和两种 amd64 镜像通过指令审计。AArch64 最小保护页间距 17,840 字节，常量区最少余 9,832 字节。
- 两端各通过三次 Debian systemd PID 1 服务归属和退出验证。非终端 `--pid1` 诊断仍由五秒看门狗终止，缺失调用由 11 个降至 7 个，剩余 88、142、179、219、264、279、280。该结果只覆盖观察窗口内实际执行的调用。
- macOS、Linux 各通过通用文件层 105 项、VFS 扩展属性和 ACL 相关 27 项、存储适配器 12 项及 Hosted Linux 扩展属性 1 项。两端通用文件层和存储适配器 Clippy、trames-linux 全特性构建检查通过。

## 边界与下一步

本次支持 `user.*` 和 `trusted.*`。Guest 尚未执行 POSIX ACL 与文件能力策略，拒绝写入相应属性。现有 stat 仍将一个秒级时间用于三个时间字段，尚未单独反映属性修改的 ctime。下一批应把时间设置、stat、statx 与持久化的时间字段一起处理。尚未验证完整发行版引导和关机、WHPX 或 Firefox，也没有切换产品默认后端。

## 复现

按[存储运行器说明](common-kernel-guest-arm-store-20261214.md)重新构建并链接同版本的 Guest、存储库和运行器。沿用[探针编译方式](common-kernel-guest-arm-dbus-20261214.md#覆盖与复现)，将源文件和产物分别设为 arm_xattr.c 与 xattr-probe。原生 AArch64 Linux 对照可在第一条 Python 命令增加 `--native`，需要支持扩展属性和 `*at` 接口的内核及文件系统。

```sh
a=target/aarch64-unknown-none-softfloat/release
b=target/aarch64-unknown-none/release
set -- "$a/arm.ram" "$b/arm.ram" "$b/clobber/arm.ram"
python3 -B tests/abi/guest/arm_xattr.py "$runner" "$root" target/xattr-probe "$@"
python3 -B tests/abi/guest/arm_systemd.py --service "$runner" "$systemd_root" "$@"
```
