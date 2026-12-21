# 通用内核全阶段进度

**R2aw · 已迁移普通文件与特殊映射，R2 继续。** [R2av](common-kernel-native-mm-cut-20261221.md) · [R2aw 的验证矩阵](common-kernel-mm-lifetime-20261221.md#15-r2aw-交付验证) · [交接数据与缺口](common-kernel-mm-lifetime-20261221.md#16-交接成本删项与剩余风险) · [切换计划](../roadmap/common-kernel-mm-lifetime-20261221.md)。从 Runtime `6250e518` 和五端配对点继续 `feat/kernelv2`。保留 Hosted 默认。

每次交接先重读[完整计划](../roadmap/common-kernel-native-execution-20261220.md)，按[阶段复审](../roadmap/common-kernel-native-execution-20261220.md#阶段复审)逐行核对。此表只保留当前结论和证据入口。历史记录由 Git 及各批报告保留。

## 阶段状态

| 阶段与目标 | 状态 | 已有证据与缺口 | 下一项及验收 |
|---|---|---|---|
| R0 · 1–3 | 已验收基本运行 | [改前版本](#版本和复现)与[正式镜像结果](common-kernel-r0-mounts-20261220.md)。双架构 no_std、Hosted 检查、HVF/KVM/WHPX 重启通过 | 后续按受影响路径回放。Windows 整包重建、完整版本矩阵归 R7 |
| R1 · 4–5 | 硬件任务引用原 mm | [R2av](common-kernel-native-mm-cut-20261221.md) 已去掉旧视图。R2aw 取消 CPU 默认空初始化，独立硬件构建拒绝旧构造 | 核对仍能持有任务的执行者、异步授权及退出时的最后释放 |
| R2 · 6–8 | 真实 PTE、原 mm 和按需后备 | [普通与特殊映射](common-kernel-mm-lifetime-20261221.md#10-特殊映射与移动)复用区间。三端重复读无新增缺页，同伴矩阵无内存类 checkpoint。共享 512 页的堆峰值低于 R2av | 补迟到完成、取消、页复用、无稳定通知的来源及并发成本，核对 HVF fork 回退 |
| R3 · 9–10 | 当前 Guest 用户地址硬件直访 | 两个 ISA 的可恢复读写，普通同页复制不取映射许可。AIO、进程间写、exec 参数等待、跨页及冷启动已回放 | 继续按调用族核对短操作、取消、信号重启与已提交副作用的差分 |
| R4 · 11–13 | 计时归属已修正，同核与跨核回退待解 | [计时归属](common-kernel-r4-accounting-20261220.md)与[交接实测](common-kernel-r2-handoff-20261220.md)。R2o 在 WHPX 的 22/24 对比 R1f 慢，旧线程时钟无法比较总核时。[R2am 对 R2al](common-kernel-mm-handles-20261221.md#交接) WHPX 跨核慢 33/42，中位 +26.1%。[R2an3 对 R2am2](common-kernel-r2-native-review-20261221.md#成本和反证) HVF 同核慢 20/20，中位 +1.6%。R2ao1 对 R2am2 WHPX 同核慢 34/42、跨核慢 29/42，HVF 同核慢 19/20。R2ap 同核有改善，HVF 跨核两组慢 29/44。[R2aq](common-kernel-mm-anonymous-faults-20261221.md#实际交接) WHPX 同核和 fork 交接均慢 28/42，HVF 同核慢 32/44。R2as2 对 R2aq1 HVF 同核慢 35/44、共享慢 33/44、跨核慢 28/44。WHPX 跨核仅慢 6/42，等待次数也明显变化，同核仍慢 25/42。[R2at1 对 R2as2](common-kernel-mm-file-faults-20261221.md#跨核回退) WHPX 跨核慢 41/42，成功等待和空闲次数都增加。[R2au1](common-kernel-mm-root-faults-20261221.md#仍有回退) 对上版 HVF 同核慢 40/44，对 R2as2 WHPX 跨核慢 22/24。未达放行要求 | R2aw 在三端排除 io_uring 映射会合。HVF fork 交接两轮慢 20/24 对。保留唤醒到执行、全局选择、根切换与公平性验证 |
| R5 · 14–15 | 可审查入口 | [硬件拦截记录](common-kernel-implicit-exits-20261219.md)可复用。尚未证明所有入口可省略完整保存 | 先审查编译产物。改保存策略前覆盖信号、嵌套、向量、迁移和任务隔离 |
| R6 · 16–17 | 事件来源待核对 | [混合设备](common-kernel-mixed-devices-20261218.md)与[固定页回放](common-kernel-r2-handoff-20261220.md)。R2s 两次首滚窗口回执 21.13、17.05 Hz，最长 rAF 空窗 1.61、2.24 秒。未测实际不同呈现帧 | R4 回查任务交接，R6 补单设备、持续事件和实际呈现。授权依赖 R2、R3 |
| R7 · 18–20 | 未放行 | [内存与进程调用族](common-kernel-mm-lifetime-20261221.md#15-r2aw-交付验证)在 HVF 复测 693 项，683 通过、10 跳过，沿用 67 项通过。修复 exec 导入后追加冷启 900 次无 EFAULT | 仍缺原生与新旧 Hosted、Guest 同机对照、双 ABI 全量差分和五端产品演练 |

## 最近一次全计划复审

2026-12-22，R2aw 交付复审。恢复上下文后重读总计划第 0–6 节和常驻 mm 计划第 0–8 节，核对 Git、双 ABI 正式镜像与[同一批的调查、失败和验证](common-kernel-mm-lifetime-20261221.md)。R0 沿用启动证据。R1、R2 仍由原内核提供映射语义，删除逐页包装、无关文件轮询和共享 RAM 文件写回。特殊映射、最后写入和真实撤销继续用正例约束。R3 修复 exec 把缺页等待转为 EFAULT。R4 仍欠运行队列、等待与交接成本。R5 保留完整现场。R6 使用既有设备与网络协议。R7 受回退及产品证据缺口阻塞。

**下一项。** 先核对最后授权与迟到完成，覆盖导入后分裂、移动、取消、原地址复用、设备释放及写入归属。复用内存导入、撤销、Wayland/Vulkan 测试和 Session 实机验证，按受影响项补缺。HVF fork 追加 16 对中 14 对更慢，先做归因。独立调度、设备和分配器优化继续等证据审查。

**Windows 边界。** 第 9 节 Firefox 回执早于特殊映射切换。保留一次 Guest 退出超时。项目所有者使用 Windows 期间只做必要的无窗口正确性验证，暂停 WHPX 性能、Firefox 与真实呈现采样。恢复后按计划第 7.2 节分别回放 Alpine 和 Debian。未获得结果前不从交接或缺页数据外推页面收益。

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
