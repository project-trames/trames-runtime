# 通用内核全阶段进度

**R2ap 硬件显式发布已脱离 View。缺页和执行准入仍依赖 View。** Runtime 与五端使用 `feat/kernelv2`。沿用 R1 的[等待](common-kernel-r1-task-waits-20261220.md)、[陷入](common-kernel-r1-accepted-entry-20261220.md)、[原 I/O](common-kernel-r1-io-20261220.md)、[现场](common-kernel-r1-registers-20261220.md)、[操作数](common-kernel-r1-operands-20261220.md)、[执行能力](common-kernel-r1-slices-20261220.md)和[配置与反查](common-kernel-r1-execution-20261220.md)。默认部署仍为 Hosted。

每次交接先重读[完整计划](../roadmap/common-kernel-native-execution-20261220.md)，按[阶段复审](../roadmap/common-kernel-native-execution-20261220.md#阶段复审)逐行核对。此表只保留当前结论和证据入口。历史记录由 Git 及各批报告保留。

## 阶段状态

| 阶段与目标 | 状态 | 已有证据与缺口 | 下一项及验收 |
|---|---|---|---|
| R0 · 1–3 | 已验收基本运行 | [改前版本](#版本和复现)与[正式镜像结果](common-kernel-r0-mounts-20261220.md)。双架构 no_std、Hosted 检查、HVF/KVM/WHPX 重启通过 | 后续按受影响路径回放。Windows 整包重建、完整版本矩阵归 R7 |
| R1 · 4–5 | 任务状态已分离，硬件接口仍依赖 View | [最后调用者与十次回放](common-kernel-r1-execution-20261220.md)。硬件配置零字节，原始指令预算和普通执行签名已分离。Work 与 Cpu 仍要求执行视图 | 与 R2 一起移除硬件准入、调度和 syscall 对软件视图的依赖。父提交和新内核均曾出现长停顿 |
| R2 · 6–8 | 原 mm 持有写入记录，硬件显式发布直接使用原页 | [执行域与 PFN](common-kernel-native-mm-20261220.md)、[实际 PTE](common-kernel-pte-20261221.md)、[区间](common-kernel-vma-20261221.md)、[预留](common-kernel-guards-20261221.md)、[匿名后备](common-kernel-physical-faults-20261221.md)、[原槽号](common-kernel-original-slots-20261221.md)、[页表变更](common-kernel-table-edits-20261221.md)、[软件翻译](common-kernel-software-translation-20261221.md)、[CPU 投影](common-kernel-cpu-projection-20261221.md)、[写者与观察](common-kernel-grant-aliases-20261221.md)、[私有页所有权](common-kernel-private-owners-20261221.md)、[短映射与移动](common-kernel-vma-owners-20261221.md)、[稀疏继承](common-kernel-sparse-fork-20261221.md)、[额度](common-kernel-sparse-budgets-20261221.md)、[私有写入](common-kernel-private-publication-20261221.md)、[共享写回](common-kernel-physical-writes-20261221.md)、[映射失效](common-kernel-mm-revocation-20261221.md)、[共享与根安装](common-kernel-mm-handles-20261221.md)、[改序后复审](common-kernel-r2-native-review-20261221.md)、[R2ao 自省](common-kernel-r2ao-review-20261221.md)、[缺页和物理写入授权](common-kernel-mm-grants-20261221.md)、[硬件显式发布](common-kernel-mm-publication-20261221.md)。原 PFN 和 PTE 已接管。三端同核各 512 次交接有 516 次准入、515 次根复用。当前严格清单为 199 / 25 / 31，均未归零 | 从原 mm 解析区间、显式槽和物理页，拆除缺页对 View 的依赖，接着处理 Work、Cpu 和 syscall |
| R3 · 9–10 | 尚未硬件直访 | [物理后备固定宽度读写](common-kernel-r1-operands-20261220.md)复用原检查和分片访问，已脱离解释器操作数表。常驻页仍需在软件中查页 | 确认对应映射寿命后接入当前 mm 的硬件访问，验证跨页、部分完成、异常恢复及远端 mm |
| R4 · 11–13 | 计时归属已修正，同核与跨核回退待解 | [计时归属](common-kernel-r4-accounting-20261220.md)与[交接实测](common-kernel-r2-handoff-20261220.md)。R2o 在 WHPX 的 22/24 对比 R1f 慢，旧线程时钟无法比较总核时。[R2am 对 R2al](common-kernel-mm-handles-20261221.md#交接) WHPX 跨核慢 33/42，中位 +26.1%。[R2an3 对 R2am2](common-kernel-r2-native-review-20261221.md#成本和反证) HVF 同核慢 20/20，中位 +1.6%。R2ao1 对 R2am2 WHPX 同核慢 34/42、跨核慢 29/42，HVF 同核慢 19/20。R2ap 同核有改善，HVF 跨核两组慢 29/44。未达放行要求 | 先随 R2 移除调度的 View 依赖，再追踪唤醒到执行并消除普通交接的全局选择，核对公平性及身份 |
| R5 · 14–15 | 可审查入口 | [硬件拦截记录](common-kernel-implicit-exits-20261219.md)可复用。尚未证明所有入口可省略完整保存 | 先审查编译产物。改保存策略前覆盖信号、嵌套、向量、迁移和任务隔离 |
| R6 · 16–17 | 事件来源待核对 | [混合设备](common-kernel-mixed-devices-20261218.md)与[固定页回放](common-kernel-r2-handoff-20261220.md)。R2s 两次首滚窗口回执 21.13、17.05 Hz，最长 rAF 空窗 1.61、2.24 秒。未测实际不同呈现帧 | R4 回查任务交接，R6 补单设备、持续事件和实际呈现。授权依赖 R2、R3 |
| R7 · 18–20 | 未放行 | 实测两个 Linux 环境的交接、撤销及 COW 行为。历史 gVisor 与浏览器数据不能代表新版本 | 集成时补四方同机对照、旧 Guest 纵向回放、双 ABI 差分、五端产品演练和旧入口核查 |

## 最近一次全计划复审

2026-12-21，恢复迭代和上下文时重读[执行计划](../roadmap/common-kernel-native-execution-20261220.md)第 0–6 节，计划版本 `8fdf1474`。核对父版本 `e0401e17`、R2an3 与 R2ao1 接回版、镜像与五端引用。[自省后的 20 项目标](common-kernel-r2-native-review-20261221.md#接下来-20-项目标)继续有效。

**本轮变化**　R2 第 2 步。R2an、R2ao 已交付于 `c57aef58`。R2ap 的写入记录和物理页显式发布由原 mm 与实际绑定承担，三端 Guest 177/177，Hosted 相关入口通过。删除四处直接依赖，前版 CI 的共享表编译问题已在 Apple 和 Linux ARM 修正并回测。R4 跨核回退保留。R0 基本运行沿用，R1 的 Work 和 Cpu、R3 的用户访问、R5 现场、R6 设备与真实浏览器、R7 兼容性和五端产品仍按上表验收。继续 Hosted 默认。

**下一步**　R2aq 由原 mm 解析 VMA 和物理缺页。验证不创建执行缓存、登记与取消、额度重绑、旧读者和真实撤销。沿用 writes、mappings、withdrawal、handoff 与高地址撤销。接着解除缺页、用户访问与调度入口的剩余依赖。同核准入仍未消失。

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
