# 通用内核全阶段进度

**R2ba · [文件传输与 VFS 成本](common-kernel-r2ba-20261222.md)，R3 文件传输差分通过，独立优化待审查。** [R2az 的记录锁和 Firefox 退出](common-kernel-r2az-20261222.md) · [R2ay 的交接和设备计时](common-kernel-r2ay-20261222.md) · [R2ax 的在途授权与设备回包](common-kernel-mm-lifetime-20261221.md#18-r2ax-在途授权与设备回包) · [R2av](common-kernel-native-mm-cut-20261221.md) · [R2aw 的验证矩阵](common-kernel-mm-lifetime-20261221.md#15-r2aw-交付验证) · [交接数据与缺口](common-kernel-mm-lifetime-20261221.md#16-交接成本删项与剩余风险) · [切换计划](../roadmap/common-kernel-mm-lifetime-20261221.md)。从 R2az 的 Runtime `27ee91ef` 和五端配对点继续 `feat/kernelv2`。保留 Hosted 默认。

每次交接先重读[完整计划](../roadmap/common-kernel-native-execution-20261220.md)，按[阶段复审](../roadmap/common-kernel-native-execution-20261220.md#阶段复审)逐行核对。此表只保留当前结论和证据入口。历史记录由 Git 及各批报告保留。

**R2ba 后的架构复审。** [跨后端执行模型提案](../roadmap/common-kernel-task-execution-20261222.md)已盘点生产入口，尚未实施。R0 启动与 R2 常驻 mm 的证据和缺口继续保留。R1 任务、R3 调用、R4 调度、R5 栈及现场契约、R6 文件工作共同审查。R7 增加解释器和 JIT 同输入成本基线，保留原产品矩阵。以下为当前生产状态。

## 阶段状态

| 阶段与目标 | 状态 | 已有证据与缺口 | 下一项及验收 |
|---|---|---|---|
| R0 · 1–3 | 已验收基本运行 | [改前版本](#版本和复现)与[正式镜像结果](common-kernel-r0-mounts-20261220.md)。双架构 no_std、Hosted 检查、HVF/KVM/WHPX 重启通过 | 后续按受影响路径回放。Windows 整包重建、完整版本矩阵归 R7 |
| R1 · 4–5 | 硬件任务引用原 mm | [R2av](common-kernel-native-mm-cut-20261221.md) 已去掉旧视图。R2aw 取消 CPU 默认空初始化，独立硬件构建拒绝旧构造 | 核对仍能持有任务的执行者、异步授权及退出时的最后释放 |
| R2 · 6–8 | 真实 PTE、原 mm 和按需后备 | [普通与特殊映射](common-kernel-mm-lifetime-20261221.md#10-特殊映射与移动)复用区间。三端重复读无新增缺页，同伴矩阵无内存类 checkpoint。共享 512 页的堆峰值低于 R2av | 导入页同址复用和三种释放顺序通过本机测试。待核对实际并发撤销、无稳定通知的来源和回收范围 |
| R3 · 9–10 | 当前 Guest 用户地址硬件直访 | 两个 ISA 的可恢复读写，普通同页复制不取映射许可。AIO、进程间写、exec 参数等待、跨页及冷启动已回放 | [R2az](common-kernel-r2az-20261222.md) 已修复记录锁错误，三端 184,320 次有效调用无 EFAULT。[R2ba](common-kernel-r2ba-20261222.md) 传输 49 个观测点与 Linux 一致，无关改权下 8,192 次调用误报从 2,476 降至零。继续核对 futex 原子访问、登记和中断 |
| R4 · 11–13 | 计时归属已修正，同核与跨核回退待解 | [计时归属](common-kernel-r4-accounting-20261220.md)与[交接实测](common-kernel-r2-handoff-20261220.md)。R2o 在 WHPX 的 22/24 对比 R1f 慢，旧线程时钟无法比较总核时。[R2am 对 R2al](common-kernel-mm-handles-20261221.md#交接) WHPX 跨核慢 33/42，中位 +26.1%。[R2an3 对 R2am2](common-kernel-r2-native-review-20261221.md#成本和反证) HVF 同核慢 20/20，中位 +1.6%。R2ao1 对 R2am2 WHPX 同核慢 34/42、跨核慢 29/42，HVF 同核慢 19/20。R2ap 同核有改善，HVF 跨核两组慢 29/44。[R2aq](common-kernel-mm-anonymous-faults-20261221.md#实际交接) WHPX 同核和 fork 交接均慢 28/42，HVF 同核慢 32/44。R2as2 对 R2aq1 HVF 同核慢 35/44、共享慢 33/44、跨核慢 28/44。WHPX 跨核仅慢 6/42，等待次数也明显变化，同核仍慢 25/42。[R2at1 对 R2as2](common-kernel-mm-file-faults-20261221.md#跨核回退) WHPX 跨核慢 41/42，成功等待和空闲次数都增加。[R2au1](common-kernel-mm-root-faults-20261221.md#仍有回退) 对上版 HVF 同核慢 40/44，对 R2as2 WHPX 跨核慢 22/24。未达放行要求 | R2aw 在三端排除 io_uring 映射会合。HVF 跨 mm 交接慢 20/24 对。同 mm 加私有键在 MAP_SHARED 上已能复现 HVF 退化。KVM、WHPX 暂无同样证据。按实测分离页解析、调用搬运与等待 |
| R5 · 14–15 | 可审查入口 | [硬件拦截记录](common-kernel-implicit-exits-20261219.md)可复用。尚未证明所有入口可省略完整保存 | 先审查编译产物。改保存策略前覆盖信号、嵌套、向量、迁移和任务隔离 |
| R6 · 16–17 | 事件来源待核对 | [混合设备](common-kernel-mixed-devices-20261218.md)与[固定页回放](common-kernel-r2-handoff-20261220.md)。R2s 两次首滚窗口回执 21.13、17.05 Hz，最长 rAF 空窗 1.61、2.24 秒。未测实际不同呈现帧 | R2ax 旧版重复取消、关闭后返回页等待已复现，修正后同输入通过。[R2az 五对实测](common-kernel-r2az-20261222.md#4-windows-dev-的-firefox-复测)中 Debian Guest 固定 PNG 五次均有超过 500 ms 的回执空窗，Hosted 零次。R6 补持续事件和实际呈现 |
| R7 · 18–20 | 未放行 | [内存与进程调用族](common-kernel-mm-lifetime-20261221.md#15-r2aw-交付验证)在 HVF 复测 693 项，683 通过、10 跳过，沿用 67 项通过。修复 exec 导入后追加冷启 900 次无 EFAULT。R2az 文件锁 131 项通过，R2ba 文件传输 80 项通过、2 项原生分支跳过 | 仍缺原生与新旧 Hosted、Guest 同机对照、双 ABI 全量差分和五端产品演练 |

## 最近一次全计划复审

2026-12-22，R2ba 交付及 Windows 补测后复审。核对总计划第 0–6 节（最近改动 `d095ab2d`）、常驻 mm 计划第 0–8 节（`679e22b2`）、R2az `27ee91ef` 和本批源码及镜像。R0 启动、R1 任务与 R2 原 mm 证据可沿用，尚需证明实际并发撤销和无稳定通知的后备寿命。R3 传输偏移由同一调用导入，在等待和信号处理期间保留已取得的原文件及已完成的进度。HVF、KVM、WHPX 实机回放通过，旧内存入口仍为零。R4 交接和 R5 现场搬运缺口未变。单字节 memfd 复制与零字节操作的 Guest 墙钟接近，公共 VFS 重复构造已由[工作项分配计数](common-kernel-r2ba-20261222.md#4-供审查的公共-vfs-开销)复现，尚不能解释全部浏览器开销。

R6、R7 沿用 R2az 固定程序，Windows Dev 两个发行版各完成五对交错启动，80 次正式页面测试和 4 次独立诊断均正常退出。Guest 独立 PNG 吞吐十对均高，环境冷启动十对均慢，首页首滚回执九对较低。Debian 固定 PNG 复滚五对均退化，超过半秒的停顿也发生在首滚。未测实际不同呈现帧或 R2ba 整包性能。R7 本批兼容性差分只覆盖文件传输相关用例。维持 Hosted 默认，未达放行要求。

**下一项。** 先按[执行模型提案第 5 节](../roadmap/common-kernel-task-execution-20261222.md#5-如何决定切换成功)冻结缺失对照，区分任务初建、直接返回和实际挂起。复用已有任务身份与寄存器所有权。审查后先整体切换执行与资源路径，避免在旧框架内逐个适配 syscall。把以下 R3 用例纳入集中差分。核对 [futex 参数和原子访问](../../crates/trames-kernel/src/futex/entry/legacy.rs)及[任务等待](../../crates/trames-session/src/futex_entry.rs)。以 Linux 同输入和既有队列、handoff 用例核对私有与共享键、无关改权、比较失败、跨页超时参数、重排、PI、中断、撤销和唯一唤醒。区分必要的键解析和重复预检。R4、R6 后续优先解释 Debian 固定 PNG 的五次长停顿，关联就绪、实际执行、上游设备返回和下一帧提交。独立优化待 profile 审查。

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
