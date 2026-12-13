# 信号队列、处理动作与等待

2026-12-13 · Runtime `a9c9c044` · [通用内核 M3](../roadmap/trames-kernel-tramix-20261213.md#8-开发顺序)

## 同号通知丢失

[回归用例](../../crates/trames-kernel/src/signal/io.rs)先向线程排入普通 SIGSEGV 和两个同号的 POSIX 定时器通知，再让线程在 `0x4321` 触发同步异常。旧路径先删除该编号的全部记录，再重新入队。修改前能读出异常地址，随后读取定时器 7 得到空值。两次操作之间其他发送者也有机会抢先入队。

[新路径](../../crates/trames-kernel/src/signal/fault.rs)在处理动作仍有效时取得原线程的队列锁，一次完成替换。同步异常排在最前，只覆盖普通记录，两个定时器仍按 7、8 的顺序送达。释放这两把锁后才通知等待者。此处沿用 Hosted 对象锁，没有增加全局锁。

## 通用内核与部署边界

| 通用内核职责 | Hosted 适配 |
|---|---|
| [队列](../../crates/trames-kernel/src/signal/pending.rs)维护信号位图和当前记录总数。普通信号合并，实时信号按队列额度接收，定时器按 ID 累积超期次数。已接收的记录从跟踪暂停恢复时保留发送者和次序 | 线程和进程各自持有队列。发送者身份由 PID 引用保留至命名空间转换结束 |
| [选择](../../crates/trames-kernel/src/signal/selection.rs)和[处理动作](../../crates/trames-kernel/src/signal/policy.rs)处理 SIGKILL、精确异常、停止、跟踪与默认处置。只有成功取出记录后才能重置一次性处理动作 | 原队列负责最终取出，允许 signalfd 或其他线程先取得同一记录 |
| [等待](../../crates/trames-kernel/src/signal/wait.rs)保存信号集合与截止时间。信号和超时同时就绪时先取信号，输出缺页后复用同一份结果。[屏蔽字](../../crates/trames-kernel/src/signal/context.rs)用代际防止迟到的完成覆盖新等待 | Session 提供时钟、任务引用、用户内存访问和执行槽。跨调度点只需保留操作状态 |
| [备用栈](../../crates/trames-kernel/src/signal/alt_stack.rs)共用切栈、自动解除和边界计算，amd64 保留 128 字节红区 | 寄存器、浮点上下文和用户信号帧的读写仍由各 ABI 的 Hosted 路径执行 |

队列位图和总数不再需要扫描所有编号。队列仍会分配内存，不能把整个操作放进禁止缺页的 Guest 短锁。实际 Guest 锁、任务停放与硬件唤醒仍由 M4 接入。

## 验证

下表各对数字按 ARM64 / amd64 用户 ABI 排列。两个宿主均为 ARM64，amd64 列验证 ABI 选择和数据布局。无标准库配置的单元测试使用宿主测试框架，另有两个独立的裸机目标构建。

| 宿主 | Hosted 内核 | 关闭 Hosted | task-signals | Session 不重复用例 |
|---|---:|---:|---:|---:|
| macOS | 270 / 253 | 33 / 33 | 3 / 1 | 66 |
| Linux | 270 / 253 | 33 / 33 | 3 / 1 | 66 |

[通用用例](../../crates/trames-kernel/src/signal/policy_tests.rs)覆盖满队列恢复、发送者保留、屏蔽字失效、超时与信号同时就绪、停止与追踪。迁移中双 ABI 测试发现直接调用 ARM64 备用栈接口会误用编译时所选 ABI，修正后 ARM64 和 amd64 分别维持 5120 和 2048 字节下限。

Session 的两份通过名单逐项相同。macOS 首次有一个用例在绑定回环端口时被沙箱拒绝，允许本地绑定后单独重跑通过。格式、内核与 Session Clippy、执行边界、Session amd64 配置和 iOS ARM64 编译检查通过。Android ARM64 分别检查了 JIT 和解释器构建，特性边界检查通过。

本批没有启动 Guest 特权内核，没有部署 Windows Dev 或复测 Firefox。位图和计数的变化尚无应用性能数据。
