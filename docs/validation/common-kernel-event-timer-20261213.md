# 周期计时与事件计数

[通用内核计划](../roadmap/trames-kernel-tramix-20261213.md#6-任务与系统调用) · 代码 `c0337840`

## 原生 Linux 对照

ARM64 Linux 分别用 CLOCK_MONOTONIC 和 CLOCK_BOOTTIME 创建非阻塞 timerfd，首次和间隔均为 10 ms。用 EPOLLIN 加 EPOLLET 注册，首次就绪后保留未读，等待 55 ms，再以零超时取事件，随后读 8 字节并等下一次到期。

| 首次收到事件后 | 第二次取事件 | 此次实测读数 | 读取后下一次到期 |
|---|---|---:|---|
| 不操作 | 无 | 6 | IN |
| 立即执行 timerfd_gettime | IN | 6 | IN |

两种时钟结果一致。实测读数受调度影响，自动测试以推进时间代替按墙钟断言次数。固定首次到期后再经过四个周期，旧版在 macOS 和 Linux 的可读代际都从 2 增至 6。修复后未读时代际不变，读取得到 5。gettime 允许新的到期通知，同时保留旧计数。重新计时本身会通知已订阅的执行器重算等待期限，不产生新的可读边沿。两种时钟分别验证了 1,024 次查询期间没有重复通知，以及 read 和 gettime 两条恢复路径。该测试由同一线程顺序调用。

文件内核统一处理时钟和标志校验、itimerspec 编解码、周期相位、累计与饱和、实时时钟取消和一次性读取。Hosted 继续负责用户内存、时钟投影、对象互斥及原生等待句柄。挂起下一周期期间无需订阅原生闹钟，时钟变更监听仍保留。

eventfd 在同一份原子计数上完成信号量消费、写入上限与双向就绪代际。读用 Acquire，写用 Release，失败不通知。原生 Linux 写入长度 0、1、7、9、16 均返回 EINVAL，8 字节成功。外部完成源的附着和唤醒仍由部署层处理。

## 验证

```sh
cargo test --offline --locked -p trames-kernel-files --lib -- timerfd:: eventfd:: epoll::
cargo test --offline --locked -p trames-vfs --lib -- timerfd timer_io:: epoll_ clock_ eventfd native_event readiness::
cargo test --offline --locked -p trames-linux --lib -- timerfd timer_ eventfd
python3 scripts/check-execution-boundaries.py --freestanding --instructions
```

macOS 和 Linux ARM64 各通过 8 项文件内核、21 项直接系统调用、30 项解释器集成测试。VFS 在 Linux 通过 32 项，macOS 另有 1 项原生时钟变更测试。格式、依赖边界、相关库 Clippy、iOS ARM64、Android ARM64 两种配置和特性检查通过。

另用临时双线程程序链接本批 VFS。每轮触发一次立即到期的 60 秒周期计时器，确认首次可读且等待期限消失。在屏障处同时放行，线程一执行 DirectFd::subscribe 后读取 next_deadline，线程二交替执行 read 和 gettime。再次会合后要求已收到通知或已取得新期限，同时验证可读位与下次期限。每种时钟各 2,048 轮。以下两列独立统计，不能用于推断两种时序出现的概率。

| 环境与时钟 | 收到通知 | 复查已见期限 | 二者皆无 |
|---|---:|---:|---:|
| macOS MONOTONIC | 2037 | 11 | 0 |
| macOS BOOTTIME | 2048 | 0 | 0 |
| Linux MONOTONIC | 1258 | 790 | 0 |
| Linux BOOTTIME | 2047 | 1 | 0 |

独立 ELF 在 Linux ARM64 原生及 QEMU 用户态 amd64 各执行通过。用合成时间检查 timerfd 周期、epoll 边沿和 eventfd 传递累计值。检查 ARM64 的 11,677 条及 amd64 的 14,068 条指令，只有测试结果通过 Linux 退出。尚未接入特权态时钟中断或 Guest 调度器，本批没有测量 WHPX 或应用性能。
