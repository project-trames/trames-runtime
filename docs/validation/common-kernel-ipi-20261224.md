# R2cc 追踪 · Firefox 的未分类 IPI 来自哪里

在 WHPX Guest 中，**全局运行队列锁的释放者**发出了约四成 HTTP 阶段的全部 IPI。接收者在等调度器内部锁，未必有新的 Linux 任务可以运行。两次独立诊断中，这条路径分别解释了旧分类中 77.5% 和 76.7% 的“其余”发送。

## 原始 2,614 次能确认什么

[原记录](common-kernel-r2cc-20261223.md)的 [g1035](common-kernel-ipi-20261224/g1035.csv) 第七轮 HTTP 共发 5,012 次。其中 3,622 次通过 Resident 的休眠核通知，1,176 次来自竞争者抢占。该 Guest 用本地定时器，后者经 `competitor → kick_tickless` 直接发送，不经过 Resident。其他已有标签合计 858 + 362 + 2 + 0 = 1,222 次。因此按该窗口计数，未分类的 2,614 次至少有 2,400 次（91.8%）经过 Resident。原探针没有为每次发送记录等待对象，无法还原当次逐项精确分布。

同轮全局返回次数恰好也是 2,614。第六轮两项分别为 2,462 和 2,619，计数独立。一次返回可以没有竞争，也可以唤醒多个等待者。

## 发送链

1. 某个 vCPU 获取调度器的 `QueueLock` 失败，经 [wait_control](../../crates/trames-shared/src/sync/guest.rs#L416) 订阅锁的变化，复查后以 `IdleReason::Control` 等待。
2. 持有者在 [QueueGuard::drop](../../crates/trames-session/src/run_queue/resident.rs#L54) 中先执行 `drop(q)`。[Permit::drop](../../crates/trames-shared/src/sync/guest.rs#L150) 通过锁的变化信号唤醒订阅者。旧的队列通知标签只包围随后对 `selected` 的通知，漏掉了前面的解锁。
3. `Control::wake_io → Driver::wake_control → Resident::notify` 选择等待者的 vCPU。通过[休眠状态合并](../../crates/trames-shared/src/embedding/resident.rs#L76)和[轮询检查](../../guest/common/session.rs#L640)后，才到达 [APIC 发送](../../guest/amd64/session/time.rs#L67)。IPI 次数不能直接当作 VM exit 次数、成功获得锁的次数或耗时。

## 复测

以 Runtime `f2f9c868` 为基准，在诊断副本中插桩。Windows Dev，WHPX 4 vCPU、4 GiB，Alpine Firefox 可见窗口 1280×888、DPR 2。每次启动依次回放七轮，每轮直接加载、HTTP 批量获取、Blob 解码各 112 张 PNG。以下统计第 2–7 轮 HTTP 合计，各列来自独立启动。两次均正常关机并恢复配置。插桩改变竞争时序，不据此比较生产速度。

| 计数 | [g1045](common-kernel-ipi-20261224/g1045.csv) | [g1055](common-kernel-ipi-20261224/g1055.csv) |
|---|---:|---:|
| WHPX SentIpiCount | 29,210 | 28,437 |
| 旧分类的其余发送 | 15,033 | 14,067 |
| 其中，全局队列锁 | 11,655 | 10,794 |
| 其他控制锁 | 2,073 | 1,890 |
| 其他 Resident 通知 | 505 | 461 |
| 用户执行、内存退出和映射请求 | 800 | 922 |
| 未归类 | 0 | 0 |

两次共 12 个热 HTTP 窗口，队列锁占未分类发送的 73.4%–80.0%。g1045 第七轮共 4,987 次，旧分类剩 2,671 次，其中队列锁 2,100 次。直接加载和 Blob 解码也有这条路径，g1055 热轮分别为 10,278 / 26,139 和 2,324 / 8,370 次全部 IPI。

### 谁解锁，谁在等

g1055 在 `drop(q)` 前后单独统计同步发出的队列锁 IPI，按该守卫最初的加锁位置归属。守卫可以随 `return_task` 返回给 `take_turn` 继续使用。持有方的归属指整个持锁区间，不足以定位区间内最耗时的语句。

| 持有方加锁入口 | 发送次数 |
|---|---:|
| [return_task](../../crates/trames-session/src/run_queue.rs#L2871) | 3,681 |
| [checkpoint](../../crates/trames-session/src/run_queue.rs#L1980) | 1,917 |
| [restore_checkpoint](../../crates/trames-session/src/run_queue.rs#L2197) | 1,773 |
| take_turn 首次取锁 | 803 |
| control_idle 睡眠返回后取锁 | 745 |
| 生命周期处理返回后取锁 | 582 |
| wake_io | 521 |
| wake_many | 399 |
| 其他 | 373 |
| 合计 | 10,794 |

等待方最常见的是 `return_task` 4,037 次、`wake_io` 1,616 次、`wake_many` 1,251 次和 `control_idle` 返回后 1,181 次。两个方向分别统计同一批发送，不能相加。除全局队列外，还有 1,354 次来自 [custody.rs](../../crates/trames-shared/src/custody.rs) 的等待者，尚未按具体对象拆分。

### 优化优先级

56,472 次解锁中，46,964 次没有向队列锁等待者发送 IPI，8,270 次发 1 个，1,190 次发 2 个，48 次发 3 个。保持事件序列不变，每次仅保留首个发送，直接差额为 1,286 次，占全部发送的 4.52%。后续接力唤醒、竞争变化及实际耗时均未计入。不能据此直接改为只唤醒一个等待者。

优先检查普通返回为何未能在本地完成，以及哪些结构性操作要求暂停和恢复整个地址空间。上述两组持锁区间合计发出 7,371 次，占队列锁发送的 68.3%。应记录返回回退原因、checkpoint 操作类别、持锁时间及唤醒后重试次数，再决定哪些操作能缩小同步范围。保留映射失效、生命周期和无丢失唤醒的约束。此次只做归因，未改生产调度或锁语义。

## 复核方法

- 每个 vCPU 按阶段起止时间各取首个不早于边界的样本，累加计数差。CSV 的 `lag_ms` 是该阶段最晚的边界偏差。g1045 和 g1055 最大分别为 3.369 和 3.453 ms。
- 保留原调用范围标签。额外将控制锁等待类型及调用位置随唤醒信号传递，区分其他 Resident 与直接 kick，在实际发送入口按标签和来源同时计数。发送栈抽样用于交叉检查，表中次数来自累计计数。CSV 的 `other_q_*` 描述等待方，`owner_*` 描述持有方，`fanout_N` 是单次解锁发 N 个队列锁 IPI 的解锁次数。全零的来源列省略。
- 两次共 42 个窗口，`apic` 与旧标签合计一致。新来源分类与旧标签、Resident 计数均对齐。g1055 的等待方、持有方和按解锁次数加权的发送总数逐窗一致。第四轮 Blob 窗口中加锁入口比释放多一次（`release_diff=1`），该差值包含跨边界的获取和释放，不影响发送核对。未发布原始栈或内存镜像。
