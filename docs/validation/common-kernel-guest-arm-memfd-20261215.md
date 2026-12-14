# AArch64 Guest 匿名文件与密封

[通用内核计划](../roadmap/trames-kernel-tramix-20261213.md#guest-内核同步与互斥锁) · 2026-12-15

## 实现与边界

源码 `b7ab5216`。单 vCPU 动态 AArch64 Guest 实现 memfd_create（279）、F_ADD_SEALS 和 F_GET_SEALS。[通用文件层](../../crates/trames-kernel-files/src/memfd.rs)为 Hosted 与 Guest 提供创建标志、初始权限、密封合并、写入范围和修改大小的规则。

- [匿名文件](../../guest/aarch64/files/memfd.rs)支持 CLOEXEC、ALLOW_SEALING、NOEXEC_SEAL 和 EXEC，名称上限 249 字节。名称只供诊断，允许空名、斜杠和重名。创建时链接数为零，每次分配独立 inode。两个部署均未提供 hugetlb 池，MFD_HUGETLB 返回 EINVAL。
- [Guest 文件系统](../../guest/common/ramfs.rs)复用 tmpfs 稀疏页与共享帧。内部实例不占用 32 个用户挂载槽。匿名文件共用 128 MiB 数据额度，实际分配还受内核堆、帧池、描述符和 inode 槽位限制。文件操作在 Guest 内完成，读取名称所在的冷卷页时仍按已有协议调入数据。
- 映射、fork、dup、SCM_RIGHTS 和程序映像持有原有打开文件描述。最后一个引用释放时在两级位图中标记槽位，后续分配或统计时只检查候选项。通过 proc 重新打开的其他描述仍可持有同一 inode。回收不在页表借用期间修改文件系统，也无须在普通写入时扫描全部匿名文件。
- 支持 SEAL、SHRINK、GROW、WRITE、FUTURE_WRITE、EXEC。新增 WRITE 时检查所有动态地址空间中仍有写入能力的共享映射，包括暂时只读的映射。冲突返回 EBUSY，组合请求不留下部分密封。FUTURE_WRITE 保留老映射的权限，阻止新共享写映射、普通写和通过新只读映射升级权限。可执行文件加 EXEC 密封时同时禁止写入和改变大小。私有写时复制仍可用。
- 增长密封下的跨页写入沿用 Linux shmem 的短写语义。文件长 9,000 字节时，从零写入 9,001 字节返回 8,192，越过文件末尾的那一页保持原样。原始匿名文件描述符不发普通读写或关闭通知。经 proc 重新打开的描述符发普通事件，截断和最终销毁仍通知 inode 观察者。

## 验证

1. [15 个场景](../../tests/abi/guest/arm_memfd.c)在 macOS HVF 和 Linux 嵌套 KVM 各通过三种镜像共 45 次。每端 39 次本地场景的存储请求数均为零，最大内核栈用量 17,216 字节。重开冷卷后，从偏移 8,188 跨页读取名称，存储审计仅见一次目录读取及两个数据块。
2. 原生 AArch64 Linux 另通过基础行为、错误分支、大小与短写、共享与私有映射、执行密封、子进程映射、描述符传递、inotify 和文件复制九组对照。Guest 另验证在创建匿名文件之前和之后分别占满挂载槽、关闭与解除映射后的共享内存计数、跨多个位图字的批量关闭和 4,200 次槽位复用。
3. 复制探针 ELF 到可执行 memfd，施加 EXEC 密封，再从 /proc/self/fd/3 执行。新程序确认原 CLOEXEC 描述符已关闭，另一个描述符仍可读取完整密封集合。NOEXEC_SEAL 文件的同类执行请求返回 EACCES。
4. 沿用[上一批](common-kernel-guest-arm-sysinfo-20261215.md)统计口径，每端通过 1,617 次动态场景，含新增 45 次。另通过 D-Bus、终端、管道、进程、Alpine、等待、静态多核、抢占、向量负例及各 8 次双核恢复和损坏检测。六种 AArch64 和两种 amd64 镜像通过指令检查。最小保护页间距 57,616 字节，常量区最少余 8,712 字节。
5. macOS 和 Linux 各通过通用文件层 89 项、VFS 相关 41 项、写密封与并发调整大小顺序 2 项，以及 Hosted Linux 默认和 guest-amd64 各 3 项测试。通用文件层 Clippy 和 trames-linux 全特性检查通过。
6. 每端三次 Debian systemd PID 1 服务归属与退出验证通过。非终端 `--pid1` 诊断仍触发五秒看门狗，观察到 142、219、264、280 未实现。未验证完整启动与关机、WHPX 或 Firefox，产品默认后端未切换。

## 复现

沿用[前批运行器和镜像构建步骤](common-kernel-guest-arm-times-20261215.md#复现)，存储协议仍为 TRMOBJ10。探针源文件与产物改用 arm_memfd.c 和 memfd-probe。在支持执行密封的原生 AArch64 Linux 上为探针命令增加 `--native`。

```sh
a=target/aarch64-unknown-none-softfloat/release
b=target/aarch64-unknown-none/release
set -- "$a/arm.ram" "$b/arm.ram" "$b/clobber/arm.ram"
python3 -B tests/abi/guest/arm_memfd.py "$runner" "$root" target/memfd-probe "$@"
python3 -B tests/abi/guest/arm_systemd.py --service "$runner" "$systemd_root" "$@"
```
