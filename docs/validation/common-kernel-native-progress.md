# 通用内核全阶段进度

**R1 目标 4 已接管任务交接，下一项为目标 5。** Runtime 与五端使用 `feat/kernelv2`。已验证[等待](common-kernel-r1-task-waits-20261220.md)、[陷入和记账](common-kernel-r1-accepted-entry-20261220.md)、[原 I/O](common-kernel-r1-io-20261220.md)、[寄存器所有权](common-kernel-r1-registers-20261220.md)。继续拆开执行器与 mm 所需的能力，默认部署仍为 Hosted。

每次交接先重读[完整计划](../roadmap/common-kernel-native-execution-20261220.md)，按[阶段复审](../roadmap/common-kernel-native-execution-20261220.md#阶段复审)逐行核对。此表只保留当前结论和证据入口。历史记录由 Git 及各批报告保留。

## 阶段状态

| 阶段与目标 | 状态 | 已有证据与缺口 | 下一项及验收 |
|---|---|---|---|
| R0 · 1–3 | 已验收基本运行 | [改前版本](#版本和复现)与[正式镜像结果](common-kernel-r0-mounts-20261220.md)。双架构 no_std、Hosted 检查、HVF/KVM/WHPX 重启通过 | 后续按受影响路径回放。Windows 整包重建、完整版本矩阵归 R7 |
| R1 · 4–5 | 目标 4 已接管，阶段未验收 | [寄存器](common-kernel-r1-registers-20261220.md)随实际任务独占移动。Host 独立启动不再复制运行中父进程的现场。启动失败、退出与执行交接共用原任务回收。公共执行入口仍要求 View 和软件执行器机制 | 目标 5 从真实 CPU、内存及暂停调用方拆出必要能力。按同一系统调用、映射、等待和撤销场景回放软件与硬件，核对仍存依赖 |
| R2 · 6–8 | 有可复用实现 | [共享页表](common-kernel-shared-mm-20261218.md)覆盖每 mm 共享根。交接时的驻留和撤销回收尚欠验证 | R1 身份确定后，对照同 mm 交接与权限撤销，分别验证无多余切根和旧翻译失效 |
| R3 · 9–10 | 待接管 | 已有访问与权限规则，硬件路径仍可进入软件翻译。普通访问直接使用硬件的证据不足 | 确认对应映射寿命后，选一族用户访问，核对跨页、部分完成、故障及恢复 |
| R4 · 11–13 | 可梳理等待者 | [组合设备记录](common-kernel-mixed-devices-20261218.md)覆盖部分内部交接。无关任务进展和全局会合仍待测 | R1 后按等待对象验证唯一终态。执行权切换前补 R2 同 mm 交接与迁核 |
| R5 · 14–15 | 可审查入口 | [硬件拦截记录](common-kernel-implicit-exits-20261219.md)可复用。尚未证明所有入口可省略完整保存 | 先审查编译产物。改保存策略前覆盖信号、嵌套、向量、迁移和任务隔离 |
| R6 · 16–17 | 可核对事件来源 | [混合设备](common-kernel-mixed-devices-20261218.md)仅覆盖有限场景。[Firefox 诊断](common-kernel-firefox-cost-20261220.md)使用临时镜像 | 先验证单设备完成不唤醒无关对象。授权依赖 R2、R3，等待依赖 R4。补持续事件、批量 PNG 和页面时间线 |
| R7 · 18–20 | 未放行 | 现有样本缺原生同负载对照，历史 gVisor 成绩不能代表新版本 | 按版本收集有效证据。集成时补四方对照、旧 Guest 纵向回放、双 ABI 差分、五端及旧入口核查 |

## 最近一次全计划复审

2026-12-20，R1 第四批上下文恢复。逐节重读 Runtime `4ead737b` 工作区的完整计划和进度，核对五端分支引用、实际镜像与验证记录。计划未改，历史第 446 批仍只有进行中记录。本轮继续使用 R1 阶段内批次。

**变化与依据**　R0 和前三批的等待、陷入、资源生命周期仍有效。R1 派发与回收不再构造可写占位 CPU。发现独立启动借用了已经派出的父进程现场，初次激活失败也可能在交回现场前返回，已消除这两处依赖。R2 可沿用唯一任务与 mm 身份，仍需分离本核页表驻留与执行期借用。R4 复用本批失败回收和迁核用例，交接尾延迟仍须按排队与实际核时解释。R5 的独占所有权、四核轮换、强制抢占及破坏对照成立，保留完整硬件保存。无竞争任务允许停用周期时钟，原先要求每个单任务都出现周期抢占的判断已失效。

**继续顺序**　R1 目标 5 先核实共享 ABI、调度与后端翻译、暂停的调用图。以现有同输入 Session 用例、内存权限和撤销、双架构无标准库为检查点。R3 直接用户访问仍依赖 R2 隔离与回收，R6 持续设备事件及 Firefox 的有效版本证据待补，R7 原生对照、双 ABI 差分、完整兼容性和五端产品矩阵未放行。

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
