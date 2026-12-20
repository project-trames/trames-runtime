# 通用内核全阶段进度

**R4a 后回到 R2。按[实现顺序与提交边界](../roadmap/common-kernel-native-execution-20261220.md#实现顺序与提交边界)先禁用硬件目标的冻结视图构造，汇总真实依赖。WHPX 跨核回退仍在。** Runtime 与五端使用 `feat/kernelv2`。沿用 R1 的[等待](common-kernel-r1-task-waits-20261220.md)、[陷入](common-kernel-r1-accepted-entry-20261220.md)、[原 I/O](common-kernel-r1-io-20261220.md)、[现场](common-kernel-r1-registers-20261220.md)、[操作数](common-kernel-r1-operands-20261220.md)、[执行能力](common-kernel-r1-slices-20261220.md)和[配置与反查](common-kernel-r1-execution-20261220.md)。默认部署仍为 Hosted。

每次交接先重读[完整计划](../roadmap/common-kernel-native-execution-20261220.md)，按[阶段复审](../roadmap/common-kernel-native-execution-20261220.md#阶段复审)逐行核对。此表只保留当前结论和证据入口。历史记录由 Git 及各批报告保留。

## 阶段状态

| 阶段与目标 | 状态 | 已有证据与缺口 | 下一项及验收 |
|---|---|---|---|
| R0 · 1–3 | 已验收基本运行 | [改前版本](#版本和复现)与[正式镜像结果](common-kernel-r0-mounts-20261220.md)。双架构 no_std、Hosted 检查、HVF/KVM/WHPX 重启通过 | 后续按受影响路径回放。Windows 整包重建、完整版本矩阵归 R7 |
| R1 · 4–5 | 任务状态已分离，硬件接口仍依赖 View | [最后调用者与十次回放](common-kernel-r1-execution-20261220.md)。硬件配置零字节，原始指令预算和普通执行签名已分离。Work 与 Cpu 仍要求执行视图 | 与 R2 一起移除硬件准入、调度和 syscall 对软件视图的依赖。父提交和新内核均曾出现长停顿 |
| R2 · 6–8 | 部分完成，硬件独立构建待实现 | [交接、撤销与移动](common-kernel-r2-handoff-20261220.md)。R2s 117/117，三端 64 轮往返移动各查表 2 次。R2t 修正移动后稀疏页驻留，Hosted 五种硬件组合和 Guest 15 项通过 | 按[首次切换](../roadmap/common-kernel-native-execution-20261220.md#首次切换的生产路径与删项)贯通 mm、VMA、物理页、硬件页表与引用回收。源码检查不能代替无软件视图的构建与运行 |
| R3 · 9–10 | 尚未硬件直访 | [物理后备固定宽度读写](common-kernel-r1-operands-20261220.md)复用原检查和分片访问，已脱离解释器操作数表。常驻页仍需在软件中查页 | 确认对应映射寿命后接入当前 mm 的硬件访问，验证跨页、部分完成、异常恢复及远端 mm |
| R4 · 11–13 | 结构操作计时已修正，跨核回退未解除 | [计时归属](common-kernel-r4-accounting-20261220.md)与[交接实测](common-kernel-r2-handoff-20261220.md)。R2o 在 WHPX 的 22/24 对比 R1f 慢，旧线程时钟无法比较总核时 | 先随 R2 移除调度的 View 依赖，再追踪唤醒到执行并消除普通交接的全局选择，核对公平性及身份 |
| R5 · 14–15 | 可审查入口 | [硬件拦截记录](common-kernel-implicit-exits-20261219.md)可复用。尚未证明所有入口可省略完整保存 | 先审查编译产物。改保存策略前覆盖信号、嵌套、向量、迁移和任务隔离 |
| R6 · 16–17 | 事件来源待核对 | [混合设备](common-kernel-mixed-devices-20261218.md)与[固定页回放](common-kernel-r2-handoff-20261220.md)。R2s 两次首滚窗口回执 21.13、17.05 Hz，最长 rAF 空窗 1.61、2.24 秒。未测实际不同呈现帧 | R4 回查任务交接，R6 补单设备、持续事件和实际呈现。授权依赖 R2、R3 |
| R7 · 18–20 | 未放行 | 实测两个 Linux 环境的交接、撤销及 COW 行为。历史 gVisor 与浏览器数据不能代表新版本 | 集成时补四方同机对照、旧 Guest 纵向回放、双 ABI 差分、五端产品演练和旧入口核查 |

## 最近一次全计划复审

2026-12-20，完成 R4a 后的实施计划复审。对照[计划第 0–6 节](../roadmap/common-kernel-native-execution-20261220.md)、Runtime `76135c9a`、五端配套提交及[上轮 CI](https://github.com/project-trames/trames-runtime/actions/runs/50640125386)。按[实现顺序与提交边界](../roadmap/common-kernel-native-execution-20261220.md#实现顺序与提交边界)推进。沿用阶段内编号，旧第 446 批只有进行中记录。

**逐项核对**　R0 保留启动基线。R1 保留 Linux 任务和寄存器所有权，Work 与 Cpu 仍携带 View。R2 保留共享根、撤销与在途页引用。Space 缺页依赖视图导出，Level.children 持有子页表和数据页引用，须先交接真实寿命。R3 当前 mm 仍查软件页。R4 计时修正保留，跨核回退未解除。R5 保留完整现场。R6 长停顿与实际呈现仍需验证。R7 缺同机四方、双 ABI gVisor、五端实机与删除证明。维持 Hosted 默认。

**验证前置**　CI 中由 [Runtime 工作流](../../.github/workflows/runtime.yml) 取推送前或 PR 基准清单并运行检查，公共 Python 脚本只处理源码与依赖边界。实际执行工作流检查段，工具测试 17 项通过。沿用[清单](../../tests/abi/kernel-std/native-mm.tsv) 290 个显式位置，Runtime 231、HVF 25、WHPX 34。清单没有放宽，三处严格清零仍未满足。它包含导入和签名，不能折算成运行成本或完成率。

**受影响检查**　修正匿名编辑单区间借用和 Domain 默认初始化。撤销测试直接走已有的 apply_anonymous_edit，调度测试复用 take_turn 和 return_task。仅为 Io 枚举保留内联重试状态的 Clippy 例外，防止在每次重试引入分配。macOS 全工作区严格 Clippy、格式检查、解释器和原生函数撤销 2 项通过。Linux ARM 的 JIT 严格 Clippy、撤销 1 项及内存库 513 项通过，6 项忽略。Linux ARM 默认 ABI 和 macOS 全特性 amd64 配置各通过 16 项调度测试。macOS 首次回环监听被沙盒禁止，仅在沙盒外重跑该项通过。

**下一步**　核对 `e001caaf` 的 Session 物理地址洞、Arena 授权池和 HardwareWrites 后，明确按 1 → 2 → 3 → 4 小步提交。反向编译的临时禁用只在本地盘点。第一个可运行切片让原 mm 接管执行域身份的取得、共享、替换与释放。第二步按[分段平铺数组](../roadmap/common-kernel-native-execution-20261220.md#guest-物理页号的常数时间定位)实现 PFN 常数时间定位，核对授权与最后引用。再解除消费者依赖，最后关闭硬件目标的冻结视图与旧写入发布桥。此次仅收紧计划，R0–R7 结论沿用，未增加 R2 验收范围。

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
