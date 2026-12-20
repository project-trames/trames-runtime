# 通用内核全阶段进度

**R2u 已将执行域、稳定身份、指令失效和修改许可交还原 mm。下一批按[分段 PFN 目录](../roadmap/common-kernel-native-execution-20261220.md#guest-物理页号的常数时间定位)交接物理页引用。硬件仍依赖 View，WHPX 跨核回退未解除。** Runtime 与五端使用 `feat/kernelv2`。沿用 R1 的[等待](common-kernel-r1-task-waits-20261220.md)、[陷入](common-kernel-r1-accepted-entry-20261220.md)、[原 I/O](common-kernel-r1-io-20261220.md)、[现场](common-kernel-r1-registers-20261220.md)、[操作数](common-kernel-r1-operands-20261220.md)、[执行能力](common-kernel-r1-slices-20261220.md)和[配置与反查](common-kernel-r1-execution-20261220.md)。默认部署仍为 Hosted。

每次交接先重读[完整计划](../roadmap/common-kernel-native-execution-20261220.md)，按[阶段复审](../roadmap/common-kernel-native-execution-20261220.md#阶段复审)逐行核对。此表只保留当前结论和证据入口。历史记录由 Git 及各批报告保留。

## 阶段状态

| 阶段与目标 | 状态 | 已有证据与缺口 | 下一项及验收 |
|---|---|---|---|
| R0 · 1–3 | 已验收基本运行 | [改前版本](#版本和复现)与[正式镜像结果](common-kernel-r0-mounts-20261220.md)。双架构 no_std、Hosted 检查、HVF/KVM/WHPX 重启通过 | 后续按受影响路径回放。Windows 整包重建、完整版本矩阵归 R7 |
| R1 · 4–5 | 任务状态已分离，硬件接口仍依赖 View | [最后调用者与十次回放](common-kernel-r1-execution-20261220.md)。硬件配置零字节，原始指令预算和普通执行签名已分离。Work 与 Cpu 仍要求执行视图 | 与 R2 一起移除硬件准入、调度和 syscall 对软件视图的依赖。父提交和新内核均曾出现长停顿 |
| R2 · 6–8 | 执行域归原 mm，物理页与硬件独立构建未完成 | [交接与撤销](common-kernel-r2-handoff-20261220.md)沿用 R2t 的物理页保护。[R2u](common-kernel-native-mm-20261220.md) 三端 Guest 141 项，保留缓存不再使执行域续命 | 先落实物理页号到真实所有者的常数时间索引及撤销，清理逐级镜像。再移除硬件 Work、syscall 和写入发布对 View 的强制依赖 |
| R3 · 9–10 | 尚未硬件直访 | [物理后备固定宽度读写](common-kernel-r1-operands-20261220.md)复用原检查和分片访问，已脱离解释器操作数表。常驻页仍需在软件中查页 | 确认对应映射寿命后接入当前 mm 的硬件访问，验证跨页、部分完成、异常恢复及远端 mm |
| R4 · 11–13 | 结构操作计时已修正，跨核回退未解除 | [计时归属](common-kernel-r4-accounting-20261220.md)与[交接实测](common-kernel-r2-handoff-20261220.md)。R2o 在 WHPX 的 22/24 对比 R1f 慢，旧线程时钟无法比较总核时 | 先随 R2 移除调度的 View 依赖，再追踪唤醒到执行并消除普通交接的全局选择，核对公平性及身份 |
| R5 · 14–15 | 可审查入口 | [硬件拦截记录](common-kernel-implicit-exits-20261219.md)可复用。尚未证明所有入口可省略完整保存 | 先审查编译产物。改保存策略前覆盖信号、嵌套、向量、迁移和任务隔离 |
| R6 · 16–17 | 事件来源待核对 | [混合设备](common-kernel-mixed-devices-20261218.md)与[固定页回放](common-kernel-r2-handoff-20261220.md)。R2s 两次首滚窗口回执 21.13、17.05 Hz，最长 rAF 空窗 1.61、2.24 秒。未测实际不同呈现帧 | R4 回查任务交接，R6 补单设备、持续事件和实际呈现。授权依赖 R2、R3 |
| R7 · 18–20 | 未放行 | 实测两个 Linux 环境的交接、撤销及 COW 行为。历史 gVisor 与浏览器数据不能代表新版本 | 集成时补四方同机对照、旧 Guest 纵向回放、双 ABI 差分、五端产品演练和旧入口核查 |

## 最近一次全计划复审

2026-12-20，恢复上下文并从 R4a 转回 R2。重读[计划第 0–6 节](../roadmap/common-kernel-native-execution-20261220.md)，核实 Runtime `8fdf1474` 和五端配对、R2t 与 R4a 记录。沿用阶段内编号，旧第 446 批只有进行中记录。[R2u 反向编译、首个所有权切换及镜像身份](common-kernel-native-mm-20261220.md)。

**逐项核对**　R0 保留基本启动基线。R1 原 Linux 任务与寄存器所有权沿用，Work、Cpu 仍要求 View。R2 六种硬件入口都不能在关闭冻结对象后编译。已删除快照的执行域、原身份和指令失效代，映射门归 mm。R3 当前缓冲仍查软件页。R4 保留计时修正，未以单次计时代替 WHPX 配对复验。R5 保留完整现场。R6 浏览器长停顿、事件来源与实际呈现仍待测。R7 同机四方、双 ABI gVisor、五端产品与删除证明均未放行。Hosted 默认保持。

**验证与下一步**　上轮 macOS CI 的共享匿名页跟踪断言已更新并补脏位行为。三端 Guest 共 141 项，Hosted 五种硬件组合、解释器、原生函数与 ARM JIT 有针对性回放。只减清单为 289，三个严格清零均未通过。按第 2 步先验证实际授权和页号到描述符的有界直接索引，接管子表和叶页的在途寿命，再删 Level.children。覆盖分配失败、稀疏地址、设备洞、别名和跨核撤销。复用 R2u 的 handoff、withdrawal、mappings、writes 输入，补 scatter 与回收。第 3 步迁移每个消费者族，第 4 步硬件独立闭合。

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
