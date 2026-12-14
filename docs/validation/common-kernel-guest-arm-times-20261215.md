# AArch64 Guest 文件时间戳与持久卷读回

[通用内核计划](../roadmap/trames-kernel-tramix-20261213.md#guest-内核同步与互斥锁) · 2026-12-15

## 实现与边界

源码 `80b0e98f`。单 vCPU AArch64 Guest 在[文件元数据入口](../../guest/aarch64/files/metadata.rs)接入 utimensat（88）。fstat、newfstatat 和 statx 从同一份 inode 元数据读取访问时间、修改时间和状态变更时间，保留有符号秒和纳秒。

- [通用文件层](../../crates/trames-kernel-files/src/times.rs)与 Hosted VFS 共享时间选择、纳秒校验和通知规则。两个 UTIME_OMIT 在路径访问前返回成功。两个 UTIME_NOW 可由具有写权限的调用方设置，显式指定时间或只改一个字段要求属主权限或 CAP_FOWNER。按改动字段投递 ACCESS、MODIFY 或 ATTRIB。
- 支持相对目录、空路径、空指针指定描述符、O_PATH 配合 AT_EMPTY_PATH 和不跟随末尾符号链接。tmpfs 按 inode 保存，管道两端共用元数据。tmpfs 内容写入和截断更新修改与状态变更时间，权限与扩展属性变更只更新状态变更时间。
- [存储协议](../../guest/common/store_abi.rs)升级到 TRMOBJ10。卷根目录在引导时导入时间，冷目录记录包含每项的三个时间。持久化操作按带代次的保留描述符执行。存储适配器在成功变更后读取同一描述符的 stat，将 48 字节时间与完成序号一起发布，复用原回复区。每次变更多一次提供方内部元数据读取，没有新增 Guest 存储请求。持久卷磁盘格式未变。
- 本批验证显式时间设置与相关元数据读回。普通读取及 mmap 的自动访问时间策略、持久卷父目录和重命名覆盖目标的联动刷新仍有缺口。未验证完整系统启动和关机、WHPX 或 Firefox，产品默认后端未切换。

## 验证

1. [18 个场景](../../tests/abi/guest/arm_times.c)在 HVF 与 Linux 嵌套 KVM 上各通过三种镜像共 54 次，最大内核栈用量 21,048 字节。各 27 次本地场景未提交存储请求。原生 AArch64 Linux 在临时目录另通过基本设置、错误、符号链接、硬链接与删除、通知、修改时间联动和管道七组对照。
2. 关闭后重开同一临时卷，普通文件、符号链接及根目录的三个时间逐字节匹配。另将 32 字节参数放在冷映射的偏移 8,184 处，跨页并跨 8 KiB 存储块。恢复场景共 9 次请求，扣除 5 次元数据查询和 3 次块读取，仅有一次时间变更，收到一次通知。
3. 按[上一批](common-kernel-guest-arm-xattr-20261215.md)口径每端通过 1,554 次动态场景，含新增 54 次。另通过 D-Bus、终端、管道、进程、Alpine、等待和静态多核、抢占、时钟、压力、向量负例。各恢复 8 次双核快照并检测出刻意损坏。六种 AArch64 与两种 amd64 镜像通过指令审计。最小保护页间距 12,280 字节，常量区最少余 9,560 字节，后续增加大模块前需复核布局。
4. 每端三次 Debian systemd PID 1 服务归属与退出验证通过。非终端 `--pid1` 诊断仍由五秒看门狗终止，窗口内观察到的缺失调用为 142、179、219、264、279、280。
5. macOS 和 Linux 各通过通用文件层 107 项、VFS 相关测试 30 项、存储适配器 13 项、Hosted Linux 相关测试 4 项。通用文件层和存储适配器 Clippy、trames-linux 全特性检查通过。

## 复现

按[存储运行器说明](common-kernel-guest-arm-store-20261214.md)重新构建并链接同版本的 Guest、存储库与运行器。沿用[探针编译方式](common-kernel-guest-arm-dbus-20261214.md#覆盖与复现)，源文件和产物分别使用 arm_times.c 与 times-probe。仅在原生 AArch64 Linux 上为第一条 Python 命令增加 `--native`。

```sh
a=target/aarch64-unknown-none-softfloat/release
b=target/aarch64-unknown-none/release
set -- "$a/arm.ram" "$b/arm.ram" "$b/clobber/arm.ram"
python3 -B tests/abi/guest/arm_times.py "$runner" "$root" target/times-probe "$@"
python3 -B tests/abi/guest/arm_systemd.py --service "$runner" "$systemd_root" "$@"
```
