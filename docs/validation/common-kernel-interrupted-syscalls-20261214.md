# 信号中断后的系统调用重启

[通用内核计划](../roadmap/trames-kernel-tramix-20261213.md#6-任务与系统调用) · 代码 `c5babf68`

通用内核决定何时恢复原调用参数，何时返回结果。I/O 部分成功、带期限的 I/O、Binder、睡眠和永久写回错误不会因 SA_RESTART 自动重试。子进程等待依据实际写回结果决定。只有确实从 futex 等待队列撤下的调用才检查原寄存器中的 futex 入口。生产执行线程与解释器测试运行器共用写寄存器和记账路径。

## 原生对照

Linux ARM64 7.0.0-44-generic，单线程，初始字为零，私有等待期望值为零。用 30 ms 的 SIGALRM 处理器把等待字改为 1。带期限的相对等待使用 3 秒，绝对等待取单调时钟加 3 秒。16 次均进入处理器，若返回后重试会因字不匹配得到 EAGAIN。

| 调用 | 无 SA_RESTART，两种期限 | SA_RESTART 无期限 | SA_RESTART 有期限 |
|---|---|---|---|
| FUTEX_WAIT | EINTR | EAGAIN | EINTR |
| FUTEX_WAIT_BITSET | EINTR | EAGAIN | EINTR |
| futex_waitv | EINTR | EAGAIN | EAGAIN |
| futex_wait | EINTR | EAGAIN | EAGAIN |

macOS 和 Linux 修复前在首个无期限、允许重启的传统等待中均保存了 `0x30004`，应为系统调用地址 `0x30000`。修复后 16 种组合的 ARM64 解释器信号帧逐一核对返回地址、六个参数寄存器和旧票据清理。此项测试检查交付边界，没有在解释器里执行用户处理器或测量耗时。

## 验证

两端各通过 156 项解释器集成测试、33 项 ARM64 和 34 项 amd64 无默认特性测试，按名称与次数核对。Linux ARM64 原生和 QEMU amd64 独立映像验证 16 种决策，探针没有额外分配。格式、独立链接与指令检查、两 ABI 的内核及会话库 Clippy、iOS ARM64 与 Android ARM64 两配置及特性检查通过。未覆盖 PI 调度语义或 WHPX 实机行为。
