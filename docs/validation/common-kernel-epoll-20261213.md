# epoll 准入与边沿交付

[通用内核计划](../roadmap/trames-kernel-tramix-20261213.md#6-任务与系统调用) · 代码 `0fa81350`

## 竞争与交付

每个 epoll 的交付、控制和观察操作在同一原子状态上取得所有权。执行器失败后仍用原订阅和复查协议交还执行槽。只有同步嵌入调用在实际竞争时登记阻塞位并等待条件变量，唤醒后重新取得所有权且保留阻塞位，使下一个睡眠者也能收到通知。释放后只在存在阻塞标记时与等待者的互斥锁握手。通知执行器订阅仍通过 notify_atomic。操作可以跨缺页保留交付权，期间没有线程互斥锁守卫。

文件内核统一校验控制参数、判断边沿、单次交付和 proc 变化。仅探测时不改历史，准备阶段的正事件等成功复制后再消费。在旧 WatchState 上按固定代际输入就绪掩码 5、4、5，结果依次为 5、无、无。只要仍可写，旧实现就可能漏记撤销的可读位。现在交付扫描也记录未产生事件的下降，结果为 5、无、5。此处验证状态机，不推断具体应用的漏报频率。

## 无竞争对照

相同 rustc 优化设置下，分别提取 `4035aa1f` 与本批的 Gate、Permit 代码。每轮 250,000 次原对象的 enter 和 drop，保留 Arc 操作，无监听者通知用相同的 Release 原子 RMW 模拟。两版交替先后顺序，预热两轮后取 20 轮中位数。

| ARM64 环境 | 基线 ns/次 | 本批 ns/次 |
|---|---:|---:|
| macOS | 9.99 | 4.15 |
| Linux 虚拟机 | 144.59 | 4.38 |

Linux 单独对两版各 2,000 次准入和释放执行 strace 的 futex 统计，基线调用 2,000 次，本批为零。无竞争时旧版每次都调用 notify_one，具体系统调用行为受宿主实现影响。这里不包含真实 epoll 扫描、竞争时调度、拷贝或 VM 退出，不能换算应用性能。

## 验证

四个同步调用线程各获取 2,048 次，与 4,096 次执行器尝试竞争。验证互斥、同步调用最终取得所有权、撤销和解锁通知。另测在宿主阻塞互斥锁被占用时执行器仍能完成无竞争交付。

```sh
cargo test --offline --locked -p trames-kernel-files --lib -- epoll::
cargo test --offline --locked -p trames-vfs --lib -- epoll exclusive oneshot readiness:: poll_
python3 scripts/check-execution-boundaries.py --freestanding --instructions
```

macOS 和 Linux ARM64 各通过文件内核 3 项、VFS 46 项、解释器集成 21 项，按名称核对。格式、依赖边界、无标准库链接和指令检查、相关库 Clippy、iOS ARM64、Android ARM64 两种配置及特性检查通过。未启动 Guest 调度器。
