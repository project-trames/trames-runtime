# 通用内核全阶段进度

**R1 目标 4 进行中。** Runtime 与五端使用 `feat/kernelv2`。已接管[等待的派发与终态](common-kernel-r1-task-waits-20261220.md)和[已接受陷入的提交与记账](common-kernel-r1-accepted-entry-20261220.md)。下一项是资源型 I/O 的所有权。默认部署仍为 Hosted。

每次交接先重读[完整计划](../roadmap/common-kernel-native-execution-20261220.md)，按[阶段复审](../roadmap/common-kernel-native-execution-20261220.md#阶段复审)逐行核对。此表只保留当前结论和证据入口。历史记录由 Git 及各批报告保留。

## 阶段状态

| 阶段与目标 | 状态 | 已有证据与缺口 | 下一项及验收 |
|---|---|---|---|
| R0 · 1–3 | 已验收基本运行 | [改前版本](#版本和复现)与[正式镜像结果](common-kernel-r0-mounts-20261220.md)。双架构 no_std、Hosted 检查、HVF/KVM/WHPX 重启通过 | 后续按受影响路径回放。Windows 整包重建、完整版本矩阵归 R7 |
| R1 · 4–5 | 目标 4 部分通过 | 已覆盖等待与[陷入交接](common-kernel-r1-accepted-entry-20261220.md)。保留一个可提交的入口，按实际新执行的指令计数。I/O 的已接收资源和通知绑定仍混在一起。CPU、mm 与 View 的寿命尚未全部分离 | 核对 PendingIo、IoCall 与原任务的资源交接。先覆盖跨暂停的重新绑定、换 fd、取消、信号和最后引用释放。目标 5 仍要同路径实机回放 |
| R2 · 6–8 | 有可复用实现 | [共享页表](common-kernel-shared-mm-20261218.md)覆盖每 mm 共享根。交接时的驻留和撤销回收尚欠验证 | R1 身份确定后，对照同 mm 交接与权限撤销，分别验证无多余切根和旧翻译失效 |
| R3 · 9–10 | 待接管 | 已有访问与权限规则，硬件路径仍可进入软件翻译。普通访问直接使用硬件的证据不足 | 确认对应映射寿命后，选一族用户访问，核对跨页、部分完成、故障及恢复 |
| R4 · 11–13 | 可梳理等待者 | [组合设备记录](common-kernel-mixed-devices-20261218.md)覆盖部分内部交接。无关任务进展和全局会合仍待测 | R1 后按等待对象验证唯一终态。执行权切换前补 R2 同 mm 交接与迁核 |
| R5 · 14–15 | 可审查入口 | [硬件拦截记录](common-kernel-implicit-exits-20261219.md)可复用。尚未证明所有入口可省略完整保存 | 先审查编译产物。改保存策略前覆盖信号、嵌套、向量、迁移和任务隔离 |
| R6 · 16–17 | 可核对事件来源 | [混合设备](common-kernel-mixed-devices-20261218.md)仅覆盖有限场景。[Firefox 诊断](common-kernel-firefox-cost-20261220.md)使用临时镜像 | 先验证单设备完成不唤醒无关对象。授权依赖 R2、R3，等待依赖 R4。补持续事件、批量 PNG 和页面时间线 |
| R7 · 18–20 | 未放行 | 现有样本缺原生同负载对照，历史 gVisor 成绩不能代表新版本 | 按版本收集有效证据。集成时补四方对照、旧 Guest 纵向回放、双 ABI 差分、五端及旧入口核查 |

## 最近一次全计划复审

2026-12-20，R1 第二批上下文恢复。重读 Runtime `71a9762e` 工作区的完整计划与进度，核对分支、五端配对、前批镜像、实际反例和本批验证。计划未改，最后带编号的历史第 446 批仍记为进行中。沿用 R1 阶段内批次，不从提交数推算。

**变化与依据**　R0 的[挂载与启动检查](common-kernel-r0-mounts-20261220.md)和 R1 首批的等待结论仍成立。仅靠原关闭测试无法推断所有陷入都能恢复一次。R1 第二批复现 4 个失败，接管入口、指令记账和策略保存。目标 4 部分通过。R4 可复用单槽等待、重启和终态测试，尚未验证新调度策略。R5 可复用入口变化和 CPU 状态交接反例，尚未改硬件保留集。

**继续顺序**　先沿 [worker](../../crates/trames-session/src/workers.rs) 的保留 I/O 路径检查重复获取的资源和丢失的原始参数，复用 `io_wake_before_park_and_stop`、`flock_stop`、已关闭 FD 和进程间传输用例。R2–R3 的地址空间和访问前提不变，R6 的设备事件与持续负载仍未验收。R7 的历史对照、原生、gVisor 和五端产品验收均未放行。未切换部署方式。各后端接管前必须补相应回放。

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
