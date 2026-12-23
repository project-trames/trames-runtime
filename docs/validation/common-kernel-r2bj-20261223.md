# R2bj · 控制等待、异步退出与设备撤销

基于 R2bi `263af99d`。本轮只改生命周期和验证，保留[原任务执行模型](../roadmap/common-kernel-task-execution-20261222.md)。普通任务争用仍应交回执行槽。涉及原调度器元数据的短控制等待保持禁止递归调度的约束。

## 终结与所有权

| 路径 | 旧时序 | 现在的处理 |
|---|---|---|
| [Guest 执行器](../../crates/trames-shared/src/embedding/resident.rs) | 逐个 CPU 关闭和析构，前一队列的取消回调能向后一队列派发。设备回调内的控制等待还可能消费关闭通知。 | 先关全部队列，再逐个通知并在队列锁外释放未认领的设备工作。关闭后不再取设备工作，已接纳的任务轮次照常排空。外层休眠前复查关闭状态。 |
| [AIO fsync](../../crates/trames-linux/src/direct/aio/owned.rs) | 查询底层文件的就绪条件时仍持有请求锁，回调可重入。 | 只让取走原工作和订阅的执行者清除通知，在对象锁外查询文件。不就绪时先放回再复查通知。终结时取走原请求，析构和 CQ 发布均在锁外。 |
| [io_uring](../../crates/trames-kernel-files/src/uring/execution.rs) | 任务退出只能移除等待项，已发出的操作在环锁外执行，返回等待或多次完成时可能复活。 | 用现有运行记录上的 mm、任务和序列识别原请求。退出标记仅禁止再次入队。等待重试转成 ECANCELED，已产出的结果照常提交且不再置 MORE。普通用户取消仍区分执行中和排队中。原文件描述符关闭后，退出前先保留 enter 所持的环。 |
| [GPU 回调](../../crates/trames-vulkan/src/transport/host.rs) | 同一任务重新订阅后，旧回调只按编号识别新记录。 | 比对回调对象身份。原订阅才能轮询、移除或唤醒本次记录。释放订阅和发出通知时已退出任务表与设备租约。 |
| [监控器](../../crates/trames-vulkan/examples/session_gpu/monitor.rs) | 中断回调在事件发布锁内运行，同步读取溢出事件可能重入。 | 在同一锁下发布事件并登记在途中断，锁外调用原监控器。关闭先撤销后续发布，再等待已接纳的中断返回。随后撤销 DMA 和显示并沿用原物理页归还协议。按设备计数，无新工作线程。 |

## 正确性

- 原调度器、唤醒与 CPU 集合在无默认特性的构建中 18 项通过。补齐 CPU 集合测试模块的测试专用 std 导入。
- 公共 io_uring 35 项通过，覆盖退出与执行重叠、重复撤销、同号复用、其他地址空间和线程、部分完成及多次完成。Linux 层 AIO 和 io_uring 合计 220 项通过、1 项忽略。Session 磁盘队列 3 项、解释器会话的退出和唤醒 13 项通过。其中 7 项需要本机监听，受限环境拒绝后仅重跑这些项。
- Vulkan 传输 38 项、监控器 5 项通过。用可控回调验证正在执行的中断可以并发读出溢出队列，关闭不接纳新事件，最后一次中断返回前不完成撤销。保留现有物理所有者在撤销后直至最后释放的验证。
- 本机 HVF 四核，项目静态 MoltenVK，监控器启用 SESSION_BOOT、SESSION_GPU 和 SESSION_STREAM。首次仅编入前两个开关，计算结果正确但未接入事件循环，队列断言失败。补齐原开关后使用 session_gpu.py 的 `--require-queue-events`、`--wayland shm` 和 `--wayland vulkan`。8 次计算全部异步提交，两个显示路径各 3 帧、校验和均为 26292105040896，Vulkan 场景另有 1 次异步提交。三组均 CAPTURE 0 0 0，lost 为 0。
- 候选 57，四核，复用 20261212 的测试程序摘要和完整 aio、iouring 两组。macOS Hosted HVF、Guest HVF 和 Windows Guest WHPX 的结果一致。aio 14 项通过，iouring 22 项通过、4 项跳过。跳过的 UnsupportedFlags、ReturnedParamsValues、NonNullSigsetTest、OverflowCQTest 在对应历史基线也跳过。未重跑无关套件。

| 构建 | SHA-256 |
|---|---|
| ARM64 Guest | `81aba9c41a087b31cac9cdba20a98658e5d61b08347f53a8b2743ed3f788ba05` |
| amd64 Guest | `84c7b5c53deabbfd73e2880e1e6cb00bca58397f30f434f65239c40e838ed4d9` |

macOS、Linux 及 ARM64、amd64 两个裸目标的构建检查通过。两个 Guest 正式镜像已生成，执行边界和 native-mm 审计通过。以上本地测试合计 332 项通过、1 项忽略，不含三组 gVisor 和单独的 GPU 实机验证。

## 收尾后的性能调查

在同一台 ARM64 Mac、四核 HVF 上，用同一份 Alpine 根文件系统输入和 gVisor 的 `socket_bind_to_device_distribution` 程序，单独选择 `BindToDeviceTest/BindToDeviceDistributionTest.{Udp,Tcp}/0`。先 UDP 后 TCP，每项先 Hosted 后 Guest，各跑一次。Hosted 用 release 的 trames-mac-run 和 [batch.py](../../tests/gvisor/batch.py) 的 `trames --fresh-store --jobs 1 --cpus 4 --timeout 150`。Guest 用上表 ARM64 镜像和 [resident.py](../../tests/gvisor/resident.py) 的 `--backend hvf --chunk-size 1 --memory-mib 4096 --timeout 150`。表中是无采样时的测试用例耗时，四次都通过。

| IPv4 回环负载 | Hosted | Guest | Guest / Hosted |
|---|---:|---:|---:|
| UDP 10,000 次收发 | 1.362 s | 0.690 s | 0.51 |
| TCP 10,000 次短连接 | 1.588 s | 91.164 s | 57.41 |

TCP 客户端循环建连、发送 4 字节并关闭，服务端接收连接后只读 2 字节就关闭，测试意图是触发 RST。总耗时摊到每次尝试，Guest 多出约 8.96 ms。这个差值包含并发的服务端处理，不能等同于单次 connect 延迟。Hosted 使用内部桥，Guest 未挂外部网卡。两者均连接回环地址，网络配置仍有差异。这一对照只把调查范围缩到了短连接中的额外等待，尚不能外推到 Firefox 或 WHPX。

另用同一镜像做两次限时诊断，提前结束的窗口只用于定位，不参与上表计时。

- 约每 6 ms 暂停 vCPU 读取 PC，按镜像符号归类。13,600 个样本中 13,035 个落在 `Events::sleep`。这会扰动运行，且包含空闲的核，无法直接推算请求耗时占比。
- 独立窗口约每 2 ms 只读监控器中的 [Guest 等待记录](../../guest/common/session.rs)。5,392 个完整采样点共 21,568 条 vCPU 记录，队列等待 20,940，已返回 505，控制等待 99，执行器等待 24。5,036 个点的四核最近记录均为队列等待，其中 4,916 个点最新的记录显示 running、ready、completing 均为零。取四核最早截止时间减去最晚登记时间，按毫秒四舍五入，3–4 ms 有 825 个点，14–16 ms 有 3,547 个点。各核独立发布，重复采样会放大长等待。这是登记的等待窗口，不能当成实际睡眠时间或协议定时器触发次数。

下一步沿同一连接对齐 connect、accept、短读关闭、[协议进展与截止时间](../../crates/trames-net/src/virtualnet/mod.rs)、就绪通知、任务入队及恢复。区分协议何时可前进、就绪后有没有通知、通知后任务等了多久。当前证据不足以把延迟归因于某个定时器或锁，未调整协议、调度或超时参数。

## 留待验收

这批验证了设备关闭时回调与撤销并发、实际异步提交及显示结果。真实设备运行途中强制重置、各宿主的混合设备持续压力及五端整包仍归 R7。原有 Hosted 构建的 Retiring 类型 Send 推导深度警告仍在，没有提高递归上限或手工声明 Send。保留控制区的禁止调度规则，未增加普通 Guest 操作的主动宿主往返。
