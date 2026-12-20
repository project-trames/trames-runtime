# 通用内核全阶段进度

**R1 目标 5 已拆开物理后备与软件操作数，阶段未验收。** Runtime 与五端使用 `feat/kernelv2`。已验证[等待](common-kernel-r1-task-waits-20261220.md)、[陷入和记账](common-kernel-r1-accepted-entry-20261220.md)、[原 I/O](common-kernel-r1-io-20261220.md)、[寄存器所有权](common-kernel-r1-registers-20261220.md)、[操作数与跨后端行为](common-kernel-r1-operands-20261220.md)。默认部署仍为 Hosted。

每次交接先重读[完整计划](../roadmap/common-kernel-native-execution-20261220.md)，按[阶段复审](../roadmap/common-kernel-native-execution-20261220.md#阶段复审)逐行核对。此表只保留当前结论和证据入口。历史记录由 Git 及各批报告保留。

## 阶段状态

| 阶段与目标 | 状态 | 已有证据与缺口 | 下一项及验收 |
|---|---|---|---|
| R0 · 1–3 | 已验收基本运行 | [改前版本](#版本和复现)与[正式镜像结果](common-kernel-r0-mounts-20261220.md)。双架构 no_std、Hosted 检查、HVF/KVM/WHPX 重启通过 | 后续按受影响路径回放。Windows 整包重建、完整版本矩阵归 R7 |
| R1 · 4–5 | 目标 4 已接管，目标 5 部分接管 | [现场](common-kernel-r1-registers-20261220.md)随任务独占移动，[硬件访问](common-kernel-r1-operands-20261220.md)不再取得软件操作数表。8 个同输入程序已在原生 Linux、解释器、JIT、Hosted 和 Guest HVF 通过。公共入口仍需要特定执行器的暂停与预算 | 分离实际暂停、续跑和指令额度。校验抢占、调试、回收、同输入程序与无标准库入口 |
| R2 · 6–8 | 有可复用实现 | [共享页表](common-kernel-shared-mm-20261218.md)覆盖每 mm 共享根。交接时的驻留和撤销回收尚欠验证 | R1 身份确定后，对照同 mm 交接与权限撤销，分别验证无多余切根和旧翻译失效 |
| R3 · 9–10 | 尚未硬件直访 | [物理后备固定宽度读写](common-kernel-r1-operands-20261220.md)复用原检查和分片访问，已脱离解释器操作数表。常驻页仍需在软件中查页 | 确认对应映射寿命后接入当前 mm 的硬件访问，验证跨页、部分完成、异常恢复及远端 mm |
| R4 · 11–13 | 可梳理等待者 | [组合设备记录](common-kernel-mixed-devices-20261218.md)覆盖部分内部交接。无关任务进展和全局会合仍待测 | R1 后按等待对象验证唯一终态。执行权切换前补 R2 同 mm 交接与迁核 |
| R5 · 14–15 | 可审查入口 | [硬件拦截记录](common-kernel-implicit-exits-20261219.md)可复用。尚未证明所有入口可省略完整保存 | 先审查编译产物。改保存策略前覆盖信号、嵌套、向量、迁移和任务隔离 |
| R6 · 16–17 | 可核对事件来源 | [混合设备](common-kernel-mixed-devices-20261218.md)仅覆盖有限场景。[Firefox 诊断](common-kernel-firefox-cost-20261220.md)使用临时镜像 | 先验证单设备完成不唤醒无关对象。授权依赖 R2、R3，等待依赖 R4。补持续事件、批量 PNG 和页面时间线 |
| R7 · 18–20 | 未放行 | 现有样本缺原生同负载对照，历史 gVisor 成绩不能代表新版本 | 按版本收集有效证据。集成时补四方对照、旧 Guest 纵向回放、双 ABI 差分、五端及旧入口核查 |

## 最近一次全计划复审

2026-12-20，R1 第五批上下文恢复与交付。重读 Runtime `658daea4` 工作区的 12 月 20 日[完整计划](../roadmap/common-kernel-native-execution-20261220.md)和进度。计划未改。核对五端 `feat/kernelv2`、源码、产品镜像及回放记录。第 446 批仍只见进行中记录，继续阶段内编号。

**逐项核对**　R0 正式启动和 R1 目标 4 的单一任务现场结论沿用。原判断中硬件也要维护软件操作数这一依赖已消除。物理存储并不赋予执行资格，JIT 仍需保留操作数。R2 借用与撤销必须继续固定最后访问对象，不能用清除软件行替代硬件失效。R3 已排除硬件借用软件标量行的路径，当前 mm 的受保护直访和异常恢复未验收。R4 迁核尾部仍须跟踪排队、抢占与 CPU 核时。R5 已纠正 Hosted KVM 陷入分类并保留全寄存器保存，其他入口和 SIMD 条件沿用。R6 仍欠持续设备与浏览器时间线。R7 新增跨部署同一 ELF 行为对照，仍欠同机原生性能、双 ABI 兼容性和五端产品放行。

**决策**　继续 R1 目标 5。拆分时钟决策、Hosted 真实映射暂停和软件预算。先用 [同输入程序](../../tests/abi/guest/session_parity.py)、执行控制和抢占、映射撤销、双架构正式入口验证，核准最后调用方后再复审阶段。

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
