# 通用内核的 futex 等待队列与抢占决策

2026-12-13 · [迁移方案](../roadmap/trames-kernel-tramix-20261213.md) · Runtime `34bff2e0` · Windows `53a74d5`

## 生产路径

- `trames-kernel::futex::queue` 拥有 64 个分片、等待票据、向量等待、唤醒选择、取消、迁移、PI 交接与 robust list 退出处理。多个分片沿编号升序获取。向量的所有成员共享一次完成状态，并通过弱引用指向最初的调度票据。
- 共享地址身份、U32 条件和时间格式检查由内核复用。Session 保留跨页重试所需的输入快照、宿主时钟、原有 CpuMemory 访存和线程通知。内核在锁内完成赢家选择，解锁后由 Session 分组投递到既有运行队列。没有增加服务线程或全局锁。
- 无竞争或读写失败的 PI 加锁不再留下空队列。测试在所有者 CAS 完成时注入候选线程超时，确认在释放分片前继续交接给下一位有效等待者，且只投递一次。
- `scheduling::Policy` 保存亲和性、调度和 I/O 优先级、timer slack 与继承规则。Hosted 继续在任务对象上持有凭据。`preemption::Slots` 用调用方提供的时间点判断空闲槽、已请求退出的槽、亲和性和到期任务。中断句柄由调用方收集并在锁外执行。

## 验证

| 检查 | 结果 |
|---|---|
| `python3 scripts/check-execution-boundaries.py --freestanding` | 裸机双目标和产品依赖边界通过 |
| `trames-kernel --no-default-features` 本机单测，默认 ABI / guest-amd64 | 各 12 项通过。用 RefCell 作为单线程队列锁，Duration 模拟时钟。默认 ABI 的无标准库 Clippy 通过 |
| Hosted 内核定向测试，默认 ABI / guest-amd64 | 各 31 项通过 |
| Session 的 futex 单测和抢占集成测试 | 双 ABI 各 7 项 futex，默认 ABI 3 项抢占通过 |
| iPad 工作区 kernel-conformance | 67 项通过。首次有一项绑定本机回环端口被拒绝，放开沙盒后只复测该项并通过 |
| 平台构建 | `aarch64-apple-ios` trames-core 与 `x86_64-unknown-linux-gnu` Session/KVM + guest-amd64 的 cargo check 通过 |

兼容测试过滤词为 `futex shared_wait_parser schedul preempt affinity timer_slack wake_op requeue`。跨目标检查没有运行裸机或 Linux 二进制。

## Windows Dev

[原始数据](common-kernel-futex-preemption-20261213/)包含安装版本、45 批短调用记录与五次页面回放。Windows 原生 guest-amd64 的 Session 定向测试 7 项通过。Release 安装后恢复已有 Alpine、托盘和呈现进程。使用[同一回放协议](common-kernel-whpx-windows-20261213.md)，关闭额外采样，五次独立启动 Firefox 142。视口 1280 × 888，DPR 2，每次先滚动 12 秒，再在相同页面重复。成对数据按首次 / 重复排列。图片数据为首次滚动期间的新增完成数、完成速率，以及整页从响应结束到 decode 回调的间隔。

| 轮次 | 会话就绪 s | rAF Hz | 回调间隔 p95 ms | 最长间隔 ms | 超过 500 ms 次数 | 图片数 | 张/s | 响应到回调中位 / p95 ms |
|---|---:|---:|---:|---:|---:|---:|---:|---:|
| 1 | 10.56 | 22.22 / 53.20 | 210 / 27 | 780 / 387 | 3 / 0 | 104 | 8.66 | 49.0 / 234 |
| 2 | 9.52 | 19.27 / 52.43 | 198 / 21 | 958 / 1300 | 3 / 1 | 104 | 8.60 | 62.0 / 366 |
| 3 | 9.97 | 17.36 / 52.92 | 270 / 23 | 553 / 1146 | 1 / 1 | 104 | 8.56 | 86.0 / 551 |
| 4 | 9.82 | 14.44 / 56.11 | 302 / 24 | 838 / 333 | 2 / 0 | 104 | 8.53 | 65.5 / 196 |
| 5 | 10.19 | 24.08 / 50.40 | 191 / 24 | 636 / 1077 | 1 / 1 | 104 | 8.66 | 44.0 / 492 |
| 中位数 | 9.97 | 19.27 / 52.92 | 210 / 24 | 780 / 1077 | 2 / 1 | 104 | 8.60 | 62.0 / 366 |

页面按时间推进，图片完成速率上限约 8.67 张/s。五次首次滚动合计 10 次超过 500 ms，重复滚动合计 3 次，最长一次达到 1.30 秒。rAF 衡量页面获得回调的频率，实际显示和用户输入延迟需另测。离线固定页无法直接代表哔哩哔哩首页。

gettid 扣除空循环后，五个进程分别为 6.57、6.55、6.82、6.57、6.54 µs，进程中位数为 6.57 µs，45 批的 p95 为 11.43 µs。每批 2,048 次。这是连续版本复测，没有交替部署新旧版来控制宿主噪声。

## JIT 与内存准入

Runtime `3a6f6bed` 将 ARM64 JIT 常驻映射接到与硬件缺页相同的 `admit_hardware_page`。在同一映射读区间完成宿主页内各 4 KiB 子页的检查和别名安装。故障页保留字节偏移，其余子页独立检查。新建与读转写直接使用首次准入给出的写入发布信息。跨代保留的既有映射仍重新核实写入成员。普通已映射的生成代码读写没有新增锁或回调。

ARM Linux 虚拟机实跑 `aarch64-unknown-linux-musl` 原生 JIT 单测，`cpu_native_and_resident failed_projection journal_sync native::shared_tests` 共 24 项通过。新用例在同一地址依次验证 RW、R、NONE、RW、原址换页为 R，对比 CpuMemory、NativeMemory 与 JIT 别名的结果。现有压力测试覆盖 fork、protect、unmap、多核发布与代码失效。macOS 和 Android 目标的 JIT 检查、ARM Linux 的 JIT Clippy 通过。Android 产品完成 JIT 和纯解释器的交叉编译检查及依赖隔离检查。没有运行 Android 真机应用或 iPad 真机。

## 边界

本批复用了可阻塞调用的队列与抢占语义。锁实现、内存对象、任务停放与恢复、时钟推进、实际执行中断仍由 Hosted 提供。Guest 还需要可抢占环境下的锁与分配器、陷阱入口、跨 CPU 通知及页表撤销。尚未完成跨硬件执行器的同组撤销测试，也没有消除 WHPX 上短系统调用的宿主往返。
