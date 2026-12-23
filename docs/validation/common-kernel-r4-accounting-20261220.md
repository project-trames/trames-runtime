# 结构操作的 CPU 时间归属

2026-12-20 · R4a · 父提交 `d0718967` · [执行计划](../roadmap/common-kernel-native-execution-20261220.md) · [进度](common-kernel-native-progress.md)

## 为什么修正

[同输入映射对照](common-kernel-r2-handoff-20261220.md)中，往返移动的墙钟三端各 10 对都下降，发起线程时钟却都上升。旧的映射操作在 worker 结束计时后执行，原路径只将修改时间记入诊断桶，随后可选的用户态执行才进入任务时间。原址直接修改发生在 worker 计时区间内。此前两组发起线程时钟覆盖范围不同，不能相除推算内核开销。旧数据保留。

## 唯一提交点

- [ExecutionTime](../../crates/trames-session/src/process_lifecycle.rs)在取得执行权后计时，更新原任务的 proc 时钟、CPU 定时器、调度组份额和实际执行槽。普通 worker 和结构操作经同一份 Stats 汇总。移除映射重入独用的 `Report.batch_cpu` 及其两处合并，避免重入直接更新进程再经任务归还重复累加。
- 覆盖映射成功、失败与挂起、原始分派、native、clone、exec。等待原任务、等磁盘完成以及重新取得资格的间隔不保留计时对象。exec 捕获请求与提交分段计时，成功时在发布新映像前结清，不能在活动计时中采集旧累计值。异常退出关闭活动时钟，展开期间不派发定时器回调。
- 本项仍使用执行器的单调时间区间，无法剔除宿主抢占。未得到宿主总核时，也未验证 WHPX 跨核回退已解除。

## 验证

Apple 的 `cargo test --locked --offline -p trames-core --test kernel-conformance` 按用例过滤。原任务生命周期 9 项，exec、分派、布局、native、退出与 seccomp 82 项，均通过。检查每核、线程和进程时间一致，失败与等待不重记，CPU 定时器只触发一次。Linux ARM64 的 `cargo test --locked --offline --release -p trames-session --test preemption` 通过 6 项、忽略 1 项。

四核诊断镜像，启用写入探针。HVF、KVM、WHPX 各通过交接与映射等 21 项，另有并发撤销 6 项，各 27/27。交接用 `session_handoff.py` 的 256 轮和 512 页设置，撤销用 `session_withdrawal.py` 的 128 轮。两台远端的临时目录已清理。

| 架构 | 内核 SHA-256 |
|---|---|
| ARM64 | `b0576642bb02969c56c8333f08ea30b6a00fc42d6fa4edfbfdf3dd0674a0a673` |
| amd64 | `75dcd8a94983b082939f492b0514f5b44b2ef760ede10b6496068220d0c33633` |

保留 R4 的队列、定向通知与任务时间线验收。上述验证只覆盖计时归属和受影响的功能。
