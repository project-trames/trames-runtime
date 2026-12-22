# 通用内核全阶段进度

**R2az · [记录锁和 Firefox 退出](common-kernel-r2az-20261222.md)，三端锁回归通过，Windows 每个发行版已有三对同机数据。** [R2ay 的交接和设备计时](common-kernel-r2ay-20261222.md) · [R2ax 的在途授权与设备回包](common-kernel-mm-lifetime-20261221.md#18-r2ax-在途授权与设备回包) · [R2av](common-kernel-native-mm-cut-20261221.md) · [R2aw 的验证矩阵](common-kernel-mm-lifetime-20261221.md#15-r2aw-交付验证) · [交接数据与缺口](common-kernel-mm-lifetime-20261221.md#16-交接成本删项与剩余风险) · [切换计划](../roadmap/common-kernel-mm-lifetime-20261221.md)。从 R2ay 的 Runtime `67a736ee` 和五端配对点继续 `feat/kernelv2`。保留 Hosted 默认。

每次交接先重读[完整计划](../roadmap/common-kernel-native-execution-20261220.md)，按[阶段复审](../roadmap/common-kernel-native-execution-20261220.md#阶段复审)逐行核对。此表只保留当前结论和证据入口。历史记录由 Git 及各批报告保留。

## 阶段状态

| 阶段与目标 | 状态 | 已有证据与缺口 | 下一项及验收 |
|---|---|---|---|
| R0 · 1–3 | 已验收基本运行 | [改前版本](#版本和复现)与[正式镜像结果](common-kernel-r0-mounts-20261220.md)。双架构 no_std、Hosted 检查、HVF/KVM/WHPX 重启通过 | 后续按受影响路径回放。Windows 整包重建、完整版本矩阵归 R7 |
| R1 · 4–5 | 硬件任务引用原 mm | [R2av](common-kernel-native-mm-cut-20261221.md) 已去掉旧视图。R2aw 取消 CPU 默认空初始化，独立硬件构建拒绝旧构造 | 核对仍能持有任务的执行者、异步授权及退出时的最后释放 |
| R2 · 6–8 | 真实 PTE、原 mm 和按需后备 | [普通与特殊映射](common-kernel-mm-lifetime-20261221.md#10-特殊映射与移动)复用区间。三端重复读无新增缺页，同伴矩阵无内存类 checkpoint。共享 512 页的堆峰值低于 R2av | 导入页同址复用和三种释放顺序通过本机测试。待核对实际并发撤销、无稳定通知的来源和回收范围 |
| R3 · 9–10 | 当前 Guest 用户地址硬件直访 | 两个 ISA 的可恢复读写，普通同页复制不取映射许可。AIO、进程间写、exec 参数等待、跨页及冷启动已回放 | [R2az](common-kernel-r2az-20261222.md) 已修复记录锁错误，三端 184,320 次有效调用无 EFAULT。继续核对文件传输偏移、短操作、取消和已提交副作用 |
| R4 · 11–13 | 计时归属已修正，同核与跨核回退待解 | [计时归属](common-kernel-r4-accounting-20261220.md)与[交接实测](common-kernel-r2-handoff-20261220.md)。R2o 在 WHPX 的 22/24 对比 R1f 慢，旧线程时钟无法比较总核时。[R2am 对 R2al](common-kernel-mm-handles-20261221.md#交接) WHPX 跨核慢 33/42，中位 +26.1%。[R2an3 对 R2am2](common-kernel-r2-native-review-20261221.md#成本和反证) HVF 同核慢 20/20，中位 +1.6%。R2ao1 对 R2am2 WHPX 同核慢 34/42、跨核慢 29/42，HVF 同核慢 19/20。R2ap 同核有改善，HVF 跨核两组慢 29/44。[R2aq](common-kernel-mm-anonymous-faults-20261221.md#实际交接) WHPX 同核和 fork 交接均慢 28/42，HVF 同核慢 32/44。R2as2 对 R2aq1 HVF 同核慢 35/44、共享慢 33/44、跨核慢 28/44。WHPX 跨核仅慢 6/42，等待次数也明显变化，同核仍慢 25/42。[R2at1 对 R2as2](common-kernel-mm-file-faults-20261221.md#跨核回退) WHPX 跨核慢 41/42，成功等待和空闲次数都增加。[R2au1](common-kernel-mm-root-faults-20261221.md#仍有回退) 对上版 HVF 同核慢 40/44，对 R2as2 WHPX 跨核慢 22/24。未达放行要求 | R2aw 在三端排除 io_uring 映射会合。HVF 跨 mm 交接慢 20/24 对。同 mm 加私有键在 MAP_SHARED 上已能复现 HVF 退化。KVM、WHPX 暂无同样证据。按实测分离页解析、调用搬运与等待 |
| R5 · 14–15 | 可审查入口 | [硬件拦截记录](common-kernel-implicit-exits-20261219.md)可复用。尚未证明所有入口可省略完整保存 | 先审查编译产物。改保存策略前覆盖信号、嵌套、向量、迁移和任务隔离 |
| R6 · 16–17 | 事件来源待核对 | [混合设备](common-kernel-mixed-devices-20261218.md)与[固定页回放](common-kernel-r2-handoff-20261220.md)。R2s 两次首滚窗口回执 21.13、17.05 Hz，最长 rAF 空窗 1.61、2.24 秒。未测实际不同呈现帧 | R2ax 旧版重复取消、关闭后返回页等待已复现，修正后同输入通过。R6 补持续事件和实际呈现 |
| R7 · 18–20 | 未放行 | [内存与进程调用族](common-kernel-mm-lifetime-20261221.md#15-r2aw-交付验证)在 HVF 复测 693 项，683 通过、10 跳过，沿用 67 项通过。修复 exec 导入后追加冷启 900 次无 EFAULT | 仍缺原生与新旧 Hosted、Guest 同机对照、双 ABI 全量差分和五端产品演练 |

## 最近一次全计划复审

2026-12-22，R2az 收尾，恢复后核对暂存源码树 `b928b75c`。复读总计划第 0–6 节和常驻 mm 计划第 0–8 节，按 R2ay `67a736ee` 和当前工作区核对。R0 启动证据仍适用。R1、R2 沿用原任务、原 mm 与设备授权，实际并发撤销和无稳定通知的后备仍待验收。R3 六种 POSIX 和 OFD 记录锁命令共用原文件、输入与查询结果，取消和恢复在同一个调用内完成。R4 的 HVF 交接退化和 R5 现场搬运仍沿用 R2ay 的归因，未实施独立性能优化。R6 对照显示独立 PNG 解码吞吐提高，两个发行版 Guest 首页首滚窗口回执均更低。Debian 固定页复滚三次均出现超过 750 ms 的回执间隔，实际不同帧仍缺测。R7 增加 HVF 上 131 项 gVisor 文件锁用例。Windows 两个发行版正式 48 次、独立诊断 4 次均正常退出。完整放行仍缺实机对照和产品矩阵。

**下一项。** 按常驻 mm 计划第 7.2 节保留 Alpine、Debian 各三对交错启动和所有长尾。恢复 Windows 性能窗口后各补两对，跟踪 Debian 复滚空窗。R3 的后续正确性差分优先核对 sendfile、splice、copy_file_range。无关映射编辑使前者和后者误报 EFAULT，另有只读偏移指针写回和实际传输字节不符。需覆盖复制前等待、部分成功、写回失败、取消、fd 复用与错误顺序。futex 的访问和等待差分仍待处理。独立调优先提交 profile 审查。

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
