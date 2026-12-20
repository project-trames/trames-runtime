# 通用内核全阶段进度

**R1 目标 5 已拆分计时、映射暂停与执行额度，阶段未验收。** Runtime 与五端使用 `feat/kernelv2`。已验证[等待](common-kernel-r1-task-waits-20261220.md)、[陷入和记账](common-kernel-r1-accepted-entry-20261220.md)、[原 I/O](common-kernel-r1-io-20261220.md)、[寄存器所有权](common-kernel-r1-registers-20261220.md)、[操作数](common-kernel-r1-operands-20261220.md)、[执行能力](common-kernel-r1-slices-20261220.md)。默认部署仍为 Hosted。

每次交接先重读[完整计划](../roadmap/common-kernel-native-execution-20261220.md)，按[阶段复审](../roadmap/common-kernel-native-execution-20261220.md#阶段复审)逐行核对。此表只保留当前结论和证据入口。历史记录由 Git 及各批报告保留。

## 阶段状态

| 阶段与目标 | 状态 | 已有证据与缺口 | 下一项及验收 |
|---|---|---|---|
| R0 · 1–3 | 已验收基本运行 | [改前版本](#版本和复现)与[正式镜像结果](common-kernel-r0-mounts-20261220.md)。双架构 no_std、Hosted 检查、HVF/KVM/WHPX 重启通过 | 后续按受影响路径回放。Windows 整包重建、完整版本矩阵归 R7 |
| R1 · 4–5 | 目标 4 已接管，目标 5 部分接管 | [Guest 入口](common-kernel-r1-slices-20261220.md)无需指令额度或空暂停回调。硬件和软件执行器已复验计时及回收。启动对象仍保存软件配置，Hosted 仍有多层运行入口 | 按后端选择独立程序配置和真实执行额度。检查创建、exec、单步、失败、旧入口及固定 PNG |
| R2 · 6–8 | 有可复用实现 | [共享页表](common-kernel-shared-mm-20261218.md)覆盖每 mm 共享根。交接时的驻留和撤销回收尚欠验证 | R1 身份确定后，对照同 mm 交接与权限撤销，分别验证无多余切根和旧翻译失效 |
| R3 · 9–10 | 尚未硬件直访 | [物理后备固定宽度读写](common-kernel-r1-operands-20261220.md)复用原检查和分片访问，已脱离解释器操作数表。常驻页仍需在软件中查页 | 确认对应映射寿命后接入当前 mm 的硬件访问，验证跨页、部分完成、异常恢复及远端 mm |
| R4 · 11–13 | 可梳理等待者 | [组合设备记录](common-kernel-mixed-devices-20261218.md)覆盖部分内部交接。无关任务进展和全局会合仍待测 | R1 后按等待对象验证唯一终态。执行权切换前补 R2 同 mm 交接与迁核 |
| R5 · 14–15 | 可审查入口 | [硬件拦截记录](common-kernel-implicit-exits-20261219.md)可复用。尚未证明所有入口可省略完整保存 | 先审查编译产物。改保存策略前覆盖信号、嵌套、向量、迁移和任务隔离 |
| R6 · 16–17 | 可核对事件来源 | [混合设备](common-kernel-mixed-devices-20261218.md)仅覆盖有限场景。[Firefox 诊断](common-kernel-firefox-cost-20261220.md)使用临时镜像 | 先验证单设备完成不唤醒无关对象。授权依赖 R2、R3，等待依赖 R4。补持续事件、批量 PNG 和页面时间线 |
| R7 · 18–20 | 未放行 | 现有样本缺原生同负载对照，历史 gVisor 成绩不能代表新版本 | 按版本收集有效证据。集成时补四方对照、旧 Guest 纵向回放、双 ABI 差分、五端及旧入口核查 |

## 最近一次全计划复审

2026-12-20，R1 第六批上下文恢复与交付。重读 Runtime `421cd20c` 工作区的 [12 月 20 日完整计划](../roadmap/common-kernel-native-execution-20261220.md)和进度。计划未变。核对五端 `feat/kernelv2`、双架构产品入口、独立链接事务与实机结果。第 446 批仍只见进行中记录，沿用阶段内编号。

**逐项核对**　R0 启动结论沿用。R1 任务现场与访问权持有结论沿用，公共计时依赖映射暂停的旧判断已失效。独立链接测试的过期接口已修复并在两种 ISA 实跑。R2 仍须拆开执行借用和硬件驻留，验证真实失效与回收。R3 仍需当前 mm 的安全直访和异常恢复。R4 本批复验定时、竞争者和空闲核，未覆盖全部调度等待或尾部归因。R5 维持完整保存，未改变 SIMD 策略。R6 的设备、图形呈现、持续事件缺口沿用。R7 取得多后端回归和同机交错样本，保留微小正偏差与长尾疑点，仍欠原生性能、完整 gVisor 和五端放行。

**决策**　继续 R1 目标 5。移除公共对象对软件选项的依赖，收敛有重复转发的 Hosted 运行入口。验证同一批 [ELF](../../tests/abi/guest/session_parity.py)、原生入口和退出、精确指令、调试与配置继承。阶段验收前复查最后调用者和固定页面。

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
