# 通用内核全阶段进度

**R2av 后调查完成，下一次切换待审。** [上次集成与 Firefox 采样](common-kernel-native-mm-cut-20261221.md) · [文件页与调度反例](common-kernel-mm-lifetime-20261221.md) · [完整切换计划](../roadmap/common-kernel-mm-lifetime-20261221.md)。基线 `8d43a85f`，继续使用 `feat/kernelv2`。本轮只记录调查和设计，默认部署不变。

每次交接先重读[完整计划](../roadmap/common-kernel-native-execution-20261220.md)，按[阶段复审](../roadmap/common-kernel-native-execution-20261220.md#阶段复审)逐行核对。此表只保留当前结论和证据入口。历史记录由 Git 及各批报告保留。

## 阶段状态

| 阶段与目标 | 状态 | 已有证据与缺口 | 下一项及验收 |
|---|---|---|---|
| R0 · 1–3 | 已验收基本运行 | [改前版本](#版本和复现)与[正式镜像结果](common-kernel-r0-mounts-20261220.md)。双架构 no_std、Hosted 检查、HVF/KVM/WHPX 重启通过 | 后续按受影响路径回放。Windows 整包重建、完整版本矩阵归 R7 |
| R1 · 4–5 | 硬件任务引用原 mm | [R2av](common-kernel-native-mm-cut-20261221.md) 从任务、调度、硬件 CPU 和构建配置删除旧视图入口，六个独立特性树无软件执行依赖 | 同时分离持久 mm 引用与短期安装保护，消除普通映射的全员归还 |
| R2 · 6–8 | 实际页表与原 mm | [PTE](common-kernel-pte-20261221.md) 与 [R2av](common-kernel-native-mm-cut-20261221.md) 的缺页、写回、撤销及生命周期验证 | 重新打开文件驻留、无关扫描、有效翻译保留。按新计划同时验证零多余撤销与真实撤销 |
| R3 · 9–10 | 当前 Guest 用户地址硬件直访 | 两个 ISA 的可恢复读写，普通同页复制不取映射许可。远端、跨页原子交付与真实缺页有各自同步边界 | 接入同一页等待和一次提交协议，保留当前硬件直访，补全调用族差分 |
| R4 · 11–13 | 计时归属已修正，同核与跨核回退待解 | [计时归属](common-kernel-r4-accounting-20261220.md)与[交接实测](common-kernel-r2-handoff-20261220.md)。R2o 在 WHPX 的 22/24 对比 R1f 慢，旧线程时钟无法比较总核时。[R2am 对 R2al](common-kernel-mm-handles-20261221.md#交接) WHPX 跨核慢 33/42，中位 +26.1%。[R2an3 对 R2am2](common-kernel-r2-native-review-20261221.md#成本和反证) HVF 同核慢 20/20，中位 +1.6%。R2ao1 对 R2am2 WHPX 同核慢 34/42、跨核慢 29/42，HVF 同核慢 19/20。R2ap 同核有改善，HVF 跨核两组慢 29/44。[R2aq](common-kernel-mm-anonymous-faults-20261221.md#实际交接) WHPX 同核和 fork 交接均慢 28/42，HVF 同核慢 32/44。R2as2 对 R2aq1 HVF 同核慢 35/44、共享慢 33/44、跨核慢 28/44。WHPX 跨核仅慢 6/42，等待次数也明显变化，同核仍慢 25/42。[R2at1 对 R2as2](common-kernel-mm-file-faults-20261221.md#跨核回退) WHPX 跨核慢 41/42，成功等待和空闲次数都增加。[R2au1](common-kernel-mm-root-faults-20261221.md#仍有回退) 对上版 HVF 同核慢 40/44，对 R2as2 WHPX 跨核慢 22/24。未达放行要求 | View 已移除。先随 R2 清除内存操作的集体 checkpoint 和任务重绑，再追踪唤醒到执行、全局选择与公平性 |
| R5 · 14–15 | 可审查入口 | [硬件拦截记录](common-kernel-implicit-exits-20261219.md)可复用。尚未证明所有入口可省略完整保存 | 先审查编译产物。改保存策略前覆盖信号、嵌套、向量、迁移和任务隔离 |
| R6 · 16–17 | 事件来源待核对 | [混合设备](common-kernel-mixed-devices-20261218.md)与[固定页回放](common-kernel-r2-handoff-20261220.md)。R2s 两次首滚窗口回执 21.13、17.05 Hz，最长 rAF 空窗 1.61、2.24 秒。未测实际不同呈现帧 | R4 回查任务交接，R6 补单设备、持续事件和实际呈现。授权依赖 R2、R3 |
| R7 · 18–20 | 未放行 | 实测两个 Linux 环境的交接、撤销及 COW 行为。历史 gVisor 与浏览器数据不能代表新版本 | 集成时补四方同机对照、旧 Guest 纵向回放、双 ABI 差分、五端产品演练和旧入口核查 |

## 最近一次全计划复审

2026-12-21，R2av 后调查复审。已核对总计划 R0–R7 与 Runtime `8d43a85f`。R0 沿用。R1–R3 及 R4 的 View 依赖已删除，清单 224 → 0，同 mm 515 次恢复只首次登记一次。该结果不覆盖文件驻留和结构性调用。新实验中读完 512 页后立即重读多 495 次缺页。另一个 mm 首次读一页能使无关 mm 检查 1,024 个区间。32 个睡眠同伴下，32 次 EBADF 仍出现 32 次 checkpoint。证据、版本和局限见[调查记录](common-kernel-mm-lifetime-20261221.md)。

**下一项。** 审查[完整切换计划](../roadmap/common-kernel-mm-lifetime-20261221.md)。通过后将顺序读、跨 mm、睡眠同伴和强制撤销四组反例固化，按第 6 节把 R2 及 R1/R3/R4 相关部分一起切换并删除旧协议，再按第 7 节集中验证。R4 原交接回退仍未解决。R5 现场、R6 设备和网络、R7 双 ABI 全套 gVisor 与产品矩阵状态不变。尚未测得 WHPX Firefox 中这些机制的耗时归属，本轮不调整队列、现场、设备和驱动。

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
