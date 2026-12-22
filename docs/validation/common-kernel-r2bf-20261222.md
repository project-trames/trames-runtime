# R2bf · 未绑定唤醒与退出交接

2026-12-22 · Runtime 基线 `d3a9e06d` · `feat/kernelv2` · [执行计划](../roadmap/common-kernel-task-execution-20261222.md) · [全阶段进度](common-kernel-native-progress.md)

## 谁持有等待

上轮让 futex 桶竞争者让出执行槽。本轮继续处理已经被选中、暂时无法交付的唤醒，以及线程已经决定退出、仍需等待资源的情况。Hosted 和 Guest 复用同一份任务、文件、内存和退出语义。已绑定线程继续直接交给所属执行器。

| 路径 | 删除的职责 | 当前交接点 |
|---|---|---|
| [未绑定 futex](../../crates/trames-kernel/src/futex/ready.rs) | 用控制锁保护整个收件队列、按信号指针查树、在锁内扩容 | 原表保留已选票据或 exec 已解析的键。只有真正订阅资源时才准备回调。选中新执行器后，旧执行器无法领取它的工作。 |
| [线程组退出](../../crates/trames-session/src/exit_groups.rs) | 回调持有目录控制锁，按数值键登记待处理组 | 观察对象持有原组的弱引用及可取消队列登记。领取时核对原观察对象。执行器重新订阅时仍检查已经终止的组。 |
| [任务退出](../../crates/trames-session/src/process_lifecycle_retirement.rs) | 资源通知和地址空间交接共用一个等待数组，每次遍历和重发 | 任务、mm、AIO、文件关闭、页和 futex 等待保留原操作。资源就绪只移动对应记录。内存暂停按 mm 领取。检查点已取得执行权后，新的资源等待直接通知该检查点。最后一颗 CPU 离开或暂停失败时，按原 mm 转交尚未结束的退出任务。 |
| [执行归还](../../crates/trames-session/src/run_queue.rs) | 从混合返回列表反复找退出任务，额外维护一个待退出布尔值 | 退出和停止分别归还，退出队列本身决定是否有工作。exec 仍核对原任务身份。最终停止时收齐两种返回。 |

## 同步和撤销

[公共完成队列](../../crates/trames-shared/src/queue/completions.rs)复用原有 FIFO 链接。资源回调与提交在同一队列上会合。登记前触发由提交者检查信号，登记后只有匹配该次订阅的回调能取走链接。任务准入复查成功后放弃的旧信号不能代替随后真正阻塞的信号。回调把原节点从等待队列移至就绪队列。最终接管同时摘下两条队列并更换代号，迟到回调无法操作已移交的链表。

选择执行器时先取选择锁，再摘下就绪队列。队列内只交换驻留状态与单个链接。生产者先放开队列再选择通知目标，避免反向锁序。订阅析构、重新尝试、分配和执行器通知在短锁外。组通知按观察对象、队列、单个链接的顺序登记，消费者摘下整批再处理观察对象。持锁 vCPU 被外部暂停时，同一短锁仍可能等待持有者。没有新增线程、宿主锁服务或 Guest 驱动。

## 验证范围

- [公共队列反例](../../crates/trames-shared/src/queue/completions.rs)覆盖同 PID 独立登记、订阅前释放、废弃信号、重复通知、并发提交与最终接管。Hosted 和无默认特性配置分别运行。
- [执行器检查](../../scripts/check-session-completion.py)新增五项反例，拒绝重新引入地址索引、收件控制锁、退出组控制锁、全表退出等待和额外的退出通知标志。执行边界与独立硬件旧内存清单检查通过。
- 解释器任务夹具按 futex、退出、回收、exec 替换和终态判定筛选。新增用例单独触发两个 mm 及两个资源中的一个，检查其他等待仍由原任务持有。另用原组被重新登记后的迟到信号检查旧观察对象不能代替新对象。

## 候选 44 的结果

| 检查 | 结果 |
|---|---|
| 公共队列及 Hosted 内核和 Session | 无默认特性下公共队列 3 项通过。Hosted 下 Shared 4 项、Kernel 41 项、Session 10 项通过，包括单个资源同时释放多个独立登记的用例。 |
| 解释器任务夹具 | 相关筛选分别通过 73、6、102 项，按完整测试名去重共 151 项。包括单槽遇忙、原任务取消、最后 CPU 退出、两种归还及旧组重新登记。 |
| 构建 | macOS、Linux x86_64 musl 及两个 no_std Guest 目标检查通过。Linux 默认交叉编译器缺失，改用现有 Clang、Alpine sysroot 和 llvm-ar。Clippy 检查的改动文件无告警。 |
| 四核 Guest | [8 组输入与内核哈希](common-kernel-r2bf-20261222/correctness.csv)与候选 43 的输入逐一比对。HVF、KVM、WHPX 各 8 项通过，合计 24 次。覆盖四线程 futex、寄存器线程切换与生命周期、同核、共享、跨核和 fork 交接。 |
| 独立事务 | 初次链接发现测试用单 CPU 票据不能交给跨核回调。夹具采用与 Guest 相同的票据短锁，未添加线程安全豁免。两种 ISA 均通过独立链接和 ELF 检查。ARM64 独立 ELF 已在本机 Lima Linux 运行，退出码 0。amd64 独立 ELF 未执行。 |

可用 `cargo test --locked -p trames-shared --no-default-features --lib -- queue::completions` 和 `cargo test --locked -p trames-kernel -p trames-session -p trames-shared --lib -- futex retirement queue::completions` 复查队列。解释器夹具用 [check-task-conformance.py](../../tests/abi/check-task-conformance.py) 的测试清单，按 futex、retirement、exit、retir、closed、reap、exec_、unbound、terminal_idle_probe 和 take_replaced 关键词筛选。三端使用 [正式四核内核](../../tests/abi/guest/arm_session.py)与 [R2be 的程序](common-kernel-r2be-20261222.md)，只判定行为。回放过程没有记录每一次锁争用，也不能用作性能比较。

## 未覆盖

普通检查点仍在调度器的 custody_waits 中登记，带期限的资源还涉及计时器和关机时的原检查点归还。跨核迁移、部分任务状态、报告汇总和设备写回仍有同步协调。本批没有修改这些协议，也没有修改 CPU 拓扑、调度策略、MMU 或寄存器保存策略。未执行性能比较、浏览器测试、全量 gVisor 或五端产品放行。保留 Hosted 默认部署。
