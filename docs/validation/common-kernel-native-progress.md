# 通用内核全阶段进度

**R2au Guest 实际缺页、相邻页安装及媒体取指使用原 mm。Hosted 安装、调度和用户访问仍有 View 依赖，跨核性能回退未解。** Runtime 与五端使用 `feat/kernelv2`。沿用 R1 的[等待](common-kernel-r1-task-waits-20261220.md)、[陷入](common-kernel-r1-accepted-entry-20261220.md)、[原 I/O](common-kernel-r1-io-20261220.md)、[现场](common-kernel-r1-registers-20261220.md)、[操作数](common-kernel-r1-operands-20261220.md)、[执行能力](common-kernel-r1-slices-20261220.md)和[配置与反查](common-kernel-r1-execution-20261220.md)。默认部署仍为 Hosted。

每次交接先重读[完整计划](../roadmap/common-kernel-native-execution-20261220.md)，按[阶段复审](../roadmap/common-kernel-native-execution-20261220.md#阶段复审)逐行核对。此表只保留当前结论和证据入口。历史记录由 Git 及各批报告保留。

## 阶段状态

| 阶段与目标 | 状态 | 已有证据与缺口 | 下一项及验收 |
|---|---|---|---|
| R0 · 1–3 | 已验收基本运行 | [改前版本](#版本和复现)与[正式镜像结果](common-kernel-r0-mounts-20261220.md)。双架构 no_std、Hosted 检查、HVF/KVM/WHPX 重启通过 | 后续按受影响路径回放。Windows 整包重建、完整版本矩阵归 R7 |
| R1 · 4–5 | 任务状态已分离，硬件接口仍依赖 View | [最后调用者与十次回放](common-kernel-r1-execution-20261220.md)。硬件配置零字节，原始指令预算和普通执行签名已分离。Work 与 Cpu 仍要求执行视图 | 与 R2 一起移除硬件准入、调度和 syscall 对软件视图的依赖。父提交和新内核均曾出现长停顿 |
| R2 · 6–8 | Guest 实际缺页和取指使用原 mm | [执行域与 PFN](common-kernel-native-mm-20261220.md)、[实际 PTE](common-kernel-pte-20261221.md)、[区间](common-kernel-vma-20261221.md)、[预留](common-kernel-guards-20261221.md)、[匿名后备](common-kernel-physical-faults-20261221.md)、[原槽号](common-kernel-original-slots-20261221.md)、[页表变更](common-kernel-table-edits-20261221.md)、[软件翻译](common-kernel-software-translation-20261221.md)、[CPU 投影](common-kernel-cpu-projection-20261221.md)、[写者与观察](common-kernel-grant-aliases-20261221.md)、[私有页所有权](common-kernel-private-owners-20261221.md)、[短映射与移动](common-kernel-vma-owners-20261221.md)、[稀疏继承](common-kernel-sparse-fork-20261221.md)、[额度](common-kernel-sparse-budgets-20261221.md)、[私有写入](common-kernel-private-publication-20261221.md)、[共享写回](common-kernel-physical-writes-20261221.md)、[映射失效](common-kernel-mm-revocation-20261221.md)、[共享与根安装](common-kernel-mm-handles-20261221.md)、[改序后复审](common-kernel-r2-native-review-20261221.md)、[R2ao 自省](common-kernel-r2ao-review-20261221.md)、[缺页和物理写入授权](common-kernel-mm-grants-20261221.md)、[硬件显式发布](common-kernel-mm-publication-20261221.md)、[匿名缺页](common-kernel-mm-anonymous-faults-20261221.md)、[驻留页与 fork](common-kernel-mm-resident-slots-20261221.md)、[延迟文件缺页](common-kernel-mm-file-faults-20261221.md)、[Guest 缺页与取指](common-kernel-mm-root-faults-20261221.md)。原 PFN 和 PTE 已接管。三端同核各 512 次交接有 516 次准入、515 次根复用。当前严格清单为 172 / 24 / 28，均未归零 | 以原映射接管 Hosted 页表查询与安装，随后移除执行入口与用户访问对 View 的依赖 |
| R3 · 9–10 | 尚未硬件直访 | [物理后备固定宽度读写](common-kernel-r1-operands-20261220.md)复用原检查和分片访问，已脱离解释器操作数表。常驻页仍需在软件中查页 | 确认对应映射寿命后接入当前 mm 的硬件访问，验证跨页、部分完成、异常恢复及远端 mm |
| R4 · 11–13 | 计时归属已修正，同核与跨核回退待解 | [计时归属](common-kernel-r4-accounting-20261220.md)与[交接实测](common-kernel-r2-handoff-20261220.md)。R2o 在 WHPX 的 22/24 对比 R1f 慢，旧线程时钟无法比较总核时。[R2am 对 R2al](common-kernel-mm-handles-20261221.md#交接) WHPX 跨核慢 33/42，中位 +26.1%。[R2an3 对 R2am2](common-kernel-r2-native-review-20261221.md#成本和反证) HVF 同核慢 20/20，中位 +1.6%。R2ao1 对 R2am2 WHPX 同核慢 34/42、跨核慢 29/42，HVF 同核慢 19/20。R2ap 同核有改善，HVF 跨核两组慢 29/44。[R2aq](common-kernel-mm-anonymous-faults-20261221.md#实际交接) WHPX 同核和 fork 交接均慢 28/42，HVF 同核慢 32/44。R2as2 对 R2aq1 HVF 同核慢 35/44、共享慢 33/44、跨核慢 28/44。WHPX 跨核仅慢 6/42，等待次数也明显变化，同核仍慢 25/42。[R2at1 对 R2as2](common-kernel-mm-file-faults-20261221.md#跨核回退) WHPX 跨核慢 41/42，成功等待和空闲次数都增加。[R2au1](common-kernel-mm-root-faults-20261221.md#仍有回退) 对上版 HVF 同核慢 40/44，对 R2as2 WHPX 跨核慢 22/24。未达放行要求 | 先随 R2 移除调度的 View 依赖，再追踪唤醒到执行并消除普通交接的全局选择，核对公平性及身份 |
| R5 · 14–15 | 可审查入口 | [硬件拦截记录](common-kernel-implicit-exits-20261219.md)可复用。尚未证明所有入口可省略完整保存 | 先审查编译产物。改保存策略前覆盖信号、嵌套、向量、迁移和任务隔离 |
| R6 · 16–17 | 事件来源待核对 | [混合设备](common-kernel-mixed-devices-20261218.md)与[固定页回放](common-kernel-r2-handoff-20261220.md)。R2s 两次首滚窗口回执 21.13、17.05 Hz，最长 rAF 空窗 1.61、2.24 秒。未测实际不同呈现帧 | R4 回查任务交接，R6 补单设备、持续事件和实际呈现。授权依赖 R2、R3 |
| R7 · 18–20 | 未放行 | 实测两个 Linux 环境的交接、撤销及 COW 行为。历史 gVisor 与浏览器数据不能代表新版本 | 集成时补四方同机对照、旧 Guest 纵向回放、双 ABI 差分、五端产品演练和旧入口核查 |

## 最近一次全计划复审

2026-12-21，重读执行计划第 0–6 节，版本 `8fdf1474`。核对 R2at1 `aef23fb9`、五端引用、R2au1 双架构镜像与相同输入。自省目标 7–9 已覆盖 Guest 实际故障和回收，保留对 Hosted 和无投影运行的要求。

**本轮变化**　R2 第 2 步。Guest 的实际缺页、相邻页授权和媒体取指直接从原 mm 解析，移除两个 ISA 的 CPU 和公共地址空间中软件投影依赖。Guest 三端 177/177，另过三端并发取指和相关 Hosted 实机。WHPX 跨核和 HVF 同核仍有反例。R0 沿用，R1 的 Work 和 Cpu、R3 用户访问、R4 等待和重新准入、R5 现场、R6 外设和浏览器、R7 兼容与五端产品均未放行，保持 Hosted 默认。

**下一步**　R2av 让 Hosted 的共享表、故障及写入授权从原 mm 取页，在保留撤销和旧授权保护的同时删除实际安装入口的旧查询，再处理 Work、Cpu、用户访问及交接。可写私有文件首次读仍需同实际写入分开。

## 版本和复现

以下为本次入口检查前各本地仓库 HEAD 和提交内的 Runtime 引用。它们不代表设备上正在运行的二进制版本。后续仅文档引用更新不改变本表的历史身份。

| 产品 | 产品提交 | Runtime |
|---|---|---|
| iPad | `dc57e0d8` | `1ddbc94c` |
| macOS | `5805e3d` | `485872e5` |
| Windows | `6bd1858` | `bae2d447` |
| Android | `426ac8e` | `485872e5` |
| Linux | `4d78bae` | `485872e5` |

在 Runtime `1ddbc94c`、Apple Silicon、`rustc 1.101.0-nightly (4ebd25825 2026-10-15)` 下分别执行。Cargo.lock SHA-256 为 `baa42c14416e4dbe0e1bc8203bbf7d308ec277efc3c98443213c24327744de91`。

```sh
cargo check --locked --offline -p trames-vfs --message-format=short
cargo check --locked --offline -p trames-vfs --target aarch64-unknown-none-softfloat --message-format=short
cargo check --locked --offline -p trames-vfs --target x86_64-unknown-none --message-format=short
```

修复前 Hosted 返回 0。两个 Guest 目标均返回 101，在 [mounts.rs](../../crates/trames-vfs/src/mounts.rs) 第 2953 行报 E0599，当前 no_std 的 HashMap 别名没有 `with_capacity`。检查范围限 VFS 库。当时尚未验证生产链接、Windows 严格警告或启动。此前临时构建还曾在 `Mount::push_child` 分配时出现 `0xbad9`，修复前的入口检查没有越过编译失败。

[历史 Firefox 样本](common-kernel-firefox-cost-20261220.md)保留镜像身份、采样窗口和局限。原始 `gsample.csv` 的 SHA-256 为 `09daff5d8c4ea4782bc5d71f212788b42db43fe7947be752fa6f2d34329da92c`，原 ELF 缺失。本批已单独记录正式镜像身份。后续改动按机制采集改前样本。
