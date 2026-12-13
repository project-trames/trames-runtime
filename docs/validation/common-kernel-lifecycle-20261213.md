# 线程身份、组退出与子进程等待

2026-12-13 · Runtime `f513fede` · [通用内核 M3](../roadmap/trames-kernel-tramix-20261213.md)

## 哪些状态已经共用

[生命周期模块](../../crates/trames-kernel/src/lifecycle.rs)可在 `core + alloc` 下使用。Hosted 直接把这些对象放进原有锁内。任务只通过原对象的弱引用和原有的标量状态参与决策，没有复制任务图，也没有新增消息队列或全局锁。

| 对象 | 通用内核负责 | Hosted 仍负责 |
|---|---|---|
| [父子关系](../../crates/trames-kernel/src/lifecycle/parents.rs) | 真实父线程、祖先查询、继承、收养、改号和父线程死亡信号的目标选择 | 从当前进程找到等待队列，持有关系锁，在解锁后发送信号并唤醒等待者 |
| [线程组](../../crates/trames-kernel/src/lifecycle/group.rs) | 成员身份、执行与内核工作是否结束、迁移等待、停止确认、继续、组退出状态和最后一次清理 | 后端中断句柄、运行时间和 I/O 记账、信号队列及可读事件 |
| [子进程等待](../../crates/trames-kernel/src/lifecycle/wait.rs) | wait4 和 waitid 参数、等待范围、停止和继续、调试陷阱、退出通知与自动回收、事件选择和消费 | 等待队列和调试器之间的关联、PID 命名空间、pidfd 解析、可中断的用户内存写回和回收回调 |

父线程退出或改号时先转移等待队列的所有权，再更新仍存活的子进程。已经退出、尚未回收的子进程可能只在等待队列中。组退出在首个明确请求时固定状态，普通退出由最后一个成员固定状态。只有最后一份原始资源清理完毕才发布完成。

## 两个可复现的行为修正

1. [非主线程 exec](../../crates/trames-kernel/src/task_control.rs)。让线程 42、43 同时持有执行权，给 43 提交 CPU 迁移，再让 43 接管 42 的编号。旧实现收到旧 42 的结束通知时提前完成了 43 的迁移。现在结束通知和中断绑定都检查任务对象。常规路径只查一次表，编号失效或对应另一个对象时才按身份找回成员。测试还检查旧执行者不能改写接管者的中断绑定。
2. [waitid 的 P_PGID](../../crates/trames-kernel/src/children.rs)。把寄存器中的组号设为 `1 << 32`，低 32 位代表当前进程组。旧实现验证参数时截断、选择组时却比较了整个寄存器，导致明明有同组子进程仍返回 ECHILD。现在按 32 位比较，在 WNOHANG 下正确返回 0。

## 验证

| 宿主 | Hosted ARM64 ABI | Hosted amd64 ABI | 关闭 Hosted 后的两个 ABI | 解释器 Session 定向用例 |
|---|---:|---:|---:|---:|
| macOS ARM64 | 255 | 238 | 各 17 | 9 |
| Linux ARM64 | 255 | 238 | 各 17 | 9 |

- [五项共用测试](../../crates/trames-kernel/src/lifecycle/tests.rs)在四种配置中都运行。另在 macOS 跑了依赖 Hosted 的 task-signals 集成测试，两个 ABI 分别通过 3 项和 1 项。该测试在清单中声明了 Hosted 依赖，避免无标准库测试误引入 VFS 和 Memory。
- Session 的默认单测目标没有启用解释器一致性测试，筛选得到 0 项，不计入表格。macOS 使用产品的 kernel-conformance 目标，Linux 使用 [Runtime 测试脚本](../../tests/abi/check-task-conformance.py)，两边跑到相同的 9 项，包括单槽组停与恢复、vfork 回滚、非主线程 exec、waitid 被中断后的参数恢复、退出前的 AIO 清理。
- 格式检查、无默认特性和全特性 Clippy 检查通过。执行边界脚本为 aarch64-unknown-none-softfloat 和 x86_64-unknown-none 构建了内核库，两者的正常依赖及构建依赖只有 trames-execution。尚未从这些库引导 Guest 内核。
- x86_64-unknown-linux-gnu 测试二进制交叉构建通过。没有在 x86-64 硬件上执行。本地 Linux 的 QEMU 8.2.2 在测试启动阶段访问 /proc/self/maps 时发生模拟器内部 SIGSEGV，未运行到测试。上表中 amd64 指 ABI 配置。
- iOS ARM64 编译检查、Android ARM64 的 JIT 与无默认特性编译及特性检查通过。未重装设备或 Windows Dev，未测 Firefox。

本批保留原对象的 Hosted 互斥和就绪通知。接下来先统一可恢复等待、取消和唤醒协议，再迁移信号队列与处理动作。Guest 原生同步和每 vCPU 栈切换还需要独立的硬件验证。
