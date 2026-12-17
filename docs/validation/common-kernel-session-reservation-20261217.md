# 稀疏文件的实际预留与跨部署恢复

[通用内核计划](../roadmap/hosted-kernel-nostd-20261216.md) · 第 398 批 · 2026-12-17 · 代码提交 `67658136`

## 原因与迁移

[上批](common-kernel-session-uring-20261217.md)普通 fallocate 和环提交在 Windows 私有盘上都返回 EOPNOTSUPP。Windows Dev 实测，原文件有 12,345 字节。调用 FileAllocationInfo 请求 2 MiB 后，稀疏文件仍只分配 65,536 字节。清除稀疏标志后句柄能报告 2 MiB，但关掉最后一个句柄重新打开只剩 16,384 字节。保持稀疏属性并写入未分配区间后，跨重开能查到原区间。完整数据和可见 EOF 都需要单独核对。

| 范围 | 共用实现和适配 | 行为及清理 |
|---|---|---|
| Linux 调用、异步请求 | 原 [VFS 文件调整事务](../../crates/trames-vfs/src/memfd.rs)和 [PlainFile](../../crates/trames-vfs/src/file_data.rs)。保留原文件、字节锁、配额、缺页等待和取消路径 | 普通分配与 KEEP_SIZE 均请求物理预留。只有普通分配随后增长 EOF。未添加 Guest 分支或第二套调用实现 |
| Windows 稀疏对象 | [平台扩展](../../crates/trames-platform/src/windows/extents.rs)在原句柄上同步，分批查询已分配区间，裁切至请求范围，只填未分配的空洞，再同步并复查 | 分批缓冲可以循环使用，不限制文件大小或区间数量。原生低层 reserve_file 继续拒绝可能空成功的稀疏预留。未将整个稀疏文件转为普通文件 |
| 私有盘生命周期 | [Native 存储](../../crates/trames-vfs/src/storage/native_store.rs)和[预留记录](../../crates/trames-vfs/src/storage/native_store/reservation.rs)供 Hosted 及硬件监控器复用。每个磁盘按 inode 分片索引，仅持有尚有隐藏尾部的条目。索引锁不跨文件操作 | 分配前发布可见长度。增长时保留未消费的尾部，完全消费、缩小、同长度截断或回收对象时解除预留。按可见长度导出、读取及计算能力摘要 |
| 设备查询与恢复 | [设备端](../../crates/trames-vfs/src/storage/provider/device/host.rs)和[内核端](../../crates/trames-vfs/src/storage/provider/device.rs)扩展原 INFO 回复，类型 3 传输可见长度和已经计费的物理末端 | 重开时按精确预留末端恢复原逻辑配额。st_blocks 仍查询真实分配块数。未预留文件保留原回复。带预留的卷要求配套升级 |

## 持久化与退回旧版本

私有卷可选的 `reservations-v1` 目录中，每个活动对象以 16 位小写十六进制 inode 加 .dat 命名。记录为 TRMEOF01、可见长度及其按位取反值，整数均为小端 u64。先同步临时记录，再改名并同步目录，最后扩展实际数据文件。打开时在卷独占锁内检查类型和内容，拒绝损坏记录，回收中断留下的临时文件、孤立记录与截断后过期的长度。显式重置仍可清理损坏的测试盘。

快照应在关闭卷后复制整个私有目录，保留预留记录，不能只复制 manifest 和 objects。读取内容应走 VFS。原始 .dat 文件可以长于用户可见文件。保留扩展目录时旧运行时拒绝打开。回退前先用新版本完成预留区间的消费或按应用意图截断，然后关闭全部卷引用。空扩展目录会在关闭时移除。仍有未消费预留时请保留新版本或使用升级前快照。

## 验收

- [平台实测](../../crates/trames-platform/src/windows/tests.rs)在 Windows Dev 通过两项。5 GiB 以上的偏移放置 132 段数据，跨多批查询和部分重叠预留，重开后逐段核对。实际分配量至少覆盖请求范围，且小于其两倍。
- [恢复测试](../../crates/trames-vfs/src/storage/resource_tests.rs)覆盖设备与 Hosted 互开、快照副本、写入与增长、截断和配额、损坏记录、删除与 inode 复用。macOS、Linux 和 Windows 均通过 4 项。macOS 与 Linux 首轮定向测试分别通过 289 和 290 项，各跳过 1 项手动计时和 2 项 iOS 测试数据生成。增加快照和清理后分别复测存储 111 和 112 项，各跳过 2 项测试数据生成，前后有重叠。
- 双架构 no_std Session 构建和指令检查通过。四核、512 MiB 条件下，HVF、ARM64 嵌套 KVM、amd64 KVM 和 WHPX 各通过 [16 次启动](../../tests/abi/guest/arm_ring_pages.py)，全部用户程序返回 0。上批的 write 现在正常完成，未走退出 95 的不支持分支。
- 最后四次依次为 hold、grow、truncate、finish。[同一份程序](../../tests/abi/guest/arm_ring_pages.c)在 2 MiB 偏移预留 1 MiB，关闭重开后读取原 6 字节，写入并增长到 2 MiB 加 123 字节，再重启并截短到 3 字节，最后重启执行普通分配。检查内容、块数及文件位置。Windows 最终版本复测 write 和这四次启动，前两个预留阶段实际文件均为 3,145,728 字节，后两次关闭后扩展目录均不存在。

## 真实快照交接

从 Windows Dev 四核 WHPX 的 hold 阶段取关机快照。数据文件为 3,145,728 字节，逻辑长度为 6。复制整个测试盘到 Mac 临时目录后按以下步骤验证。

1. 第 396 批 HVF 监控器拒绝磁盘授权并返回 EINVAL。拒绝前后所有文件的 SHA-256 相同。
2. 使用[原 Hosted 入口](../../crates/trames-vfs/examples/session_disk_host.rs)导出 /tmp/extents，恰好得到 prefix 六字节。为更换 ISA，仅把 /probe 替换为 ARM64 ELF 并同步。
3. 新 HVF 监控器与当前内核先后执行 grow 和 truncate。增长后实际文件仍为 3 MiB，截断后只剩 3 字节，关闭卷后扩展目录不存在。
4. 第 396 批监控器配当前内核运行 finish 返回 0。覆盖的是宿主磁盘读取器回退，未替换整套应用或回退用户环境。

复现时使用[上批命令](common-kernel-session-uring-20261217.md)，在 enter 后再依次运行 hold、grow、truncate、finish。要做跨架构交接，在 hold 关闭后复制测试卷，在副本上运行以下命令。参数依次指向副本、新架构的静态 arm_ring_pages 用户程序。该工具会覆盖副本中的 /probe。

```sh
cargo build --offline --locked -p trames-vfs --example session_disk_host
target/debug/examples/session_disk_host --reservation "$TEST_STORE" "$TARGET_PROBE"
```

## 边界

Windows 填充空洞的成本与真正缺少的空间有关。首次持久预留、隐藏区间内的文件增长与释放涉及额外同步，吞吐和高频追加负载仍待量化。已有数据区间通过查询跳过，普通文件无预留时不写长度记录。本次覆盖进程间重开、模拟中断和实际快照交接，未进行硬件断电、物理磁盘耗尽或长期多进程竞争测试。未验证直接读 objects 目录的外部工具及移动端文件提供器处理 Windows 卷，未进行桌面性能验收。
