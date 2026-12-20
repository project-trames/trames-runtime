# 通用内核全阶段进度

**R1 目标 4 进行中。** Runtime 和五端从 R0 切出 `feat/kernelv2`。已接管[等待的派发与终态](common-kernel-r1-task-waits-20261220.md)。下一批处理已接受的 CPU 陷入和系统调用的唯一提交点。默认部署仍为 Hosted。

每次交接先重读[完整计划](../roadmap/common-kernel-native-execution-20261220.md)，按[阶段复审](../roadmap/common-kernel-native-execution-20261220.md#阶段复审)逐行核对。此表只保留当前结论和证据入口。历史记录由 Git 及各批报告保留。

## 阶段状态

| 阶段与目标 | 状态 | 已有证据与缺口 | 下一项及验收 |
|---|---|---|---|
| R0 · 1–3 | 已验收基本运行 | [改前版本](#版本和复现)与[正式镜像结果](common-kernel-r0-mounts-20261220.md)。双架构 no_std、Hosted 检查、HVF/KVM/WHPX 重启通过 | 后续按受影响路径回放。Windows 整包重建、完整版本矩阵归 R7 |
| R1 · 4–5 | 目标 4 部分通过 | [等待所有权与回归](common-kernel-r1-task-waits-20261220.md)覆盖原任务派发、交接、信号与终止。资源型 I/O、CPU 陷入、View 和 checkpoint 仍有独立状态 | 从 pending_cpu、checkpoint、pending_entry、pending_accounted、seccomp_entry 追踪到返回，验证暂停、迁移和关闭时只执行并记账一次。目标 5 尚未接管 |
| R2 · 6–8 | 有可复用实现 | [共享页表](common-kernel-shared-mm-20261218.md)覆盖每 mm 共享根。交接时的驻留和撤销回收尚欠验证 | R1 身份确定后，对照同 mm 交接与权限撤销，分别验证无多余切根和旧翻译失效 |
| R3 · 9–10 | 待接管 | 已有访问与权限规则，硬件路径仍可进入软件翻译。普通访问直接使用硬件的证据不足 | 确认对应映射寿命后，选一族用户访问，核对跨页、部分完成、故障及恢复 |
| R4 · 11–13 | 可梳理等待者 | [组合设备记录](common-kernel-mixed-devices-20261218.md)覆盖部分内部交接。无关任务进展和全局会合仍待测 | R1 后按等待对象验证唯一终态。执行权切换前补 R2 同 mm 交接与迁核 |
| R5 · 14–15 | 可审查入口 | [硬件拦截记录](common-kernel-implicit-exits-20261219.md)可复用。尚未证明所有入口可省略完整保存 | 先审查编译产物。改保存策略前覆盖信号、嵌套、向量、迁移和任务隔离 |
| R6 · 16–17 | 可核对事件来源 | [混合设备](common-kernel-mixed-devices-20261218.md)仅覆盖有限场景。[Firefox 诊断](common-kernel-firefox-cost-20261220.md)使用临时镜像 | 先验证单设备完成不唤醒无关对象。授权依赖 R2、R3，等待依赖 R4。补持续事件、批量 PNG 和页面时间线 |
| R7 · 18–20 | 未放行 | 现有样本缺原生同负载对照，历史 gVisor 成绩不能代表新版本 | 按版本收集有效证据。集成时补四方对照、旧 Guest 纵向回放、双 ABI 差分、五端及旧入口核查 |

## 最近一次全计划复审

2026-12-20，R1 首批进入及上下文恢复。已按 Runtime `634ba2a2` 的计划第 0–6 节与本批分支修订核对 R0–R7。旧记录最后带编号的第 446 批仍标为进行中，沿用阶段内批次名，不用提交数推算全局批次。

**变化与依据**　R0 的[挂载与启动回归](common-kernel-r0-mounts-20261220.md)继续作为基线。R1 复现了原任务保留等待引用和已唤醒的 waitv 被信号重启。改后用同一调用方核验归属和终态。先前普通队列交接已经移动原 Job，本批未把它列为新增收益。R4 可复用竞争反例，队列与执行权切换仍依赖 R1 和 R2。

**继续顺序**　下一批仍在目标 4。先用 `closing_preserves_an_accepted_cpu_trap_without_executing_it_on_the_waiting_host` 和 `shared_host_statistics_and_an_accepted_peer_stay_on_their_original_executors` 回放，再覆盖原任务暂停和迁移后的单次提交。R2、R3、R5–R7 的证据和缺口不变，未改变地址空间、现场、设备与默认部署。后端接管前补对应回放，R7 仍未放行。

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
