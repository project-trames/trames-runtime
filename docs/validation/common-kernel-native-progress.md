# 通用内核全阶段进度

**当前在 R0，目标 1 已记录版本，目标 2 复现两种架构的构建失败。** 下一项是修复挂载子列表的分配与生命周期，验证正式入口。R1 的任务所有权梳理可以立即开始。尚无阶段通过本轮全部验收，默认部署仍为 Hosted。

每次交接先重读[完整计划](../roadmap/common-kernel-native-execution-20261220.md)，按[阶段复审](../roadmap/common-kernel-native-execution-20261220.md#阶段复审)逐行核对。此表只保留当前结论和证据入口。历史记录由 Git 及各批报告保留。

## 阶段状态

| 阶段与目标 | 状态 | 已有证据与缺口 | 下一项及验收 |
|---|---|---|---|
| R0 · 1–3 | 进行中，Guest 构建受阻 | [版本和复现](#版本和复现)。Hosted 库检查通过，两个 no_std 目标失败。正式镜像未启动 | 修复后重跑两项失败检查，验证挂载增长、并发、回收与错误回滚。正式入口运行 `/bin/echo`、退出并重启 |
| R1 · 4–5 | 可开始 | [生产路径](../roadmap/common-kernel-native-execution-20261220.md#1-现状和证据)仍存在 View 和 checkpoint。未确认其对本次负载的成本 | 沿 Process、Job、worker 核对一次任务等待到恢复和退出，验证完成与取消竞争时只有一个提交者 |
| R2 · 6–8 | 有可复用实现 | [共享页表](common-kernel-shared-mm-20261218.md)覆盖每 mm 共享根。交接时的驻留和撤销回收尚欠验证 | R1 身份确定后，对照同 mm 交接与权限撤销，分别验证无多余切根和旧翻译失效 |
| R3 · 9–10 | 待接管 | 已有访问与权限规则，硬件路径仍可进入软件翻译。普通访问直接使用硬件的证据不足 | 确认对应映射寿命后，选一族用户访问，核对跨页、部分完成、故障及恢复 |
| R4 · 11–13 | 可梳理等待者 | [组合设备记录](common-kernel-mixed-devices-20261218.md)覆盖部分内部交接。无关任务进展和全局会合仍待测 | R1 后按等待对象验证唯一终态。执行权切换前补 R2 同 mm 交接与迁核 |
| R5 · 14–15 | 可审查入口 | [硬件拦截记录](common-kernel-implicit-exits-20261219.md)可复用。尚未证明所有入口可省略完整保存 | 先审查编译产物。改保存策略前覆盖信号、嵌套、向量、迁移和任务隔离 |
| R6 · 16–17 | 可核对事件来源 | [混合设备](common-kernel-mixed-devices-20261218.md)仅覆盖有限场景。[Firefox 诊断](common-kernel-firefox-cost-20261220.md)使用临时镜像 | 先验证单设备完成不唤醒无关对象。授权依赖 R2、R3，等待依赖 R4。补持续事件、批量 PNG 和页面时间线 |
| R7 · 18–20 | 未放行 | 现有样本缺原生同负载对照，历史 gVisor 成绩不能代表新版本 | 按版本收集有效证据。集成时补四方对照、旧 Guest 纵向回放、双 ABI 差分、五端及旧入口核查 |

## 最近一次全计划复审

2026-12-20，进入 R0。重读计划第 0–6 节并核对 R0–R7。计划修订和本记录在同一次提交，父版本为 `1ddbc94c`。与调查基线 `794af134` 相比，测试前仅文档改变。[第 446 批记录](common-kernel-shared-mm-20261218.md)仍标为进行中，后续验证不能据此推算当前批次。这次记录是阶段入口检查，不占用开发批次号。

**判断**　保留单内核、内部自治、接管即删及最终性能要求。两种架构均在公共 VFS 失败，先查公共实现。暂不要求搭建跨平台测量系统。R2、R4、R6 已有结果可帮助缩小验证范围，尚不能证明新路径全部达标。R1、R3、R5 仍需对具体调用者取证，R7 保持未放行。

**复查时点**　公共挂载修复后复验 R0。若两批预算耗尽，列出实际未通过的目标和解除条件，复审后继续独立工作。进入 R1 时即使 R0 尚未完成，也要重新读取全计划并核对上表。每次复审把本节替换成触发点、版本、变更与沿用项、依据及下一次检查。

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

Hosted 返回 0。两个 Guest 目标均返回 101，在 [mounts.rs](../../crates/trames-vfs/src/mounts.rs) 第 2953 行报 E0599，当前 no_std 的 HashMap 别名没有 `with_capacity`。检查范围限 VFS 库。尚未验证生产链接、Windows 严格警告或启动。此前临时构建还曾在 `Mount::push_child` 分配时出现 `0xbad9`，本次没有越过编译失败，不能将历史启动错误列为本次实测。

[历史 Firefox 样本](common-kernel-firefox-cost-20261220.md)保留镜像身份、采样窗口和局限。原始 `gsample.csv` 的 SHA-256 为 `09daff5d8c4ea4782bc5d71f212788b42db43fe7947be752fa6f2d34329da92c`，原 ELF 缺失。后续正式镜像首次启动成功后单独记录源码、参数、镜像和符号，再对改动的机制取改前样本。
