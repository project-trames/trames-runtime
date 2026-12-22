# R2be · futex 竞争、取消与退出

2026-12-22 · Runtime 基线 `ed45502a` · `feat/kernelv2` · [全阶段进度](common-kernel-native-progress.md) · [任务执行计划](../roadmap/common-kernel-task-execution-20261222.md)

## 交接边界

旧的 Guest futex 桶使用 `ControlMutex`。竞争者进入 `wait_control` 后，即使另一个任务已就绪，也要等当前内核调用返回才能使用这颗 vCPU。持有第一个桶再争第二个桶时，其他线程还会被前一个桶牵连。

[公共队列](../../crates/trames-kernel/src/futex/queue.rs)仍只实现一次 Linux 等待、选择和交接。Hosted 沿用系统锁。Guest 的桶改用[可返回等待对象的互斥锁](../../crates/trames-shared/src/sync/guest.rs)，短小的键和目标更新仍由原有短锁保护。未增加线程、宿主锁服务、驱动或第二套任务队列。

| 场景 | 可暂停位置和恢复规则 |
|---|---|
| 等待、位集和 waitv | 对实际涉及的桶去重并依序获取。失败释放已有守卫。保留已复制的输入和首次确定的期限，恢复后重新解析映射并比较当前字值。注册和比较仍在同一事务内。 |
| 唤醒、重排和 WAKE_OP | 空桶提示保留原来的内存顺序。拿齐相关桶后才能比较、执行用户原子更新和移动票据。唤醒选择完成后再向调度器交付。 |
| PI 获取与交还 | 桶冲突发生在读改写之前。交接 CAS 成功后若候选同时超时，继续转交必须验证原键、原所有者和已提交的字值。退出与正常解锁共用该处理。 |
| 取消、超时和向量清理 | 先确定唯一结果。重排在持有键锁时复核状态。清理遇到忙桶时留下回收请求，发布后再尝试一次。持有者解锁后检查请求。只在发生这种冲突时清理该桶里的终态票据。 |
| 普通退出和冷任务回收 | [退出游标](../../crates/trames-kernel/src/futex/queue/exit.rs)记录 PI 所有者、robust 链接、pending 项、已完成的 OWNER_DIED 写入和 clear_child_tid 的后续通知。原任务保留游标和同一个等待对象。瞬时缺页或桶竞争不重复清零，不重复释放文件或父子关系。 |
| exec 替换同组线程 | 清零后已解析的键如遇桶忙，由原表的收件队列订阅释放通知。驱动切换时仍能继续选择，不持有已替换的地址空间。 |

[系统调用入口](../../crates/trames-session/src/syscall_dispatch.rs)把内存等待和桶等待交还原任务。无 epoch 的队列操作也走该入口，缺少唤醒目标时不会登记新等待。同步快照的独立调用仅用于解释器兼容性测试。桶冲突沿原有资源等待通道传递，无虚构故障地址或新增 Linux 错误码。

## 复查要点

- [驻留执行器](../../crates/trames-shared/src/embedding/resident/tests.rs)在另一 CPU 持锁时，先让等待者返回，再让同一执行槽处理无关任务。最后释放锁，检查此前的通知和恢复后的值。
- [队列测试](../../crates/trames-kernel/src/futex/queue/tests.rs)强制第二个桶失败，检查早先的守卫全部释放、更新未提前执行、超时后保留 PI 交接、清零后复用地址不被覆盖，以及向量取消与重排并发时的最后持有者。
- [四线程程序](../../tests/abi/guest/session_futex.c)使用同一对地址反向执行 512 次 WAKE_OP，两个字各增加 256。另一个 PI 锁保护 512 次计数。四个线程退出，逐一检查 clear_child_tid、robust 普通项和 pending 项。程序加入[内部任务用例](../../tests/abi/guest/session_internal.py)。
- 独立链接程序原来直接包含 VFS 私有文件缓存源码，上一批增加设备请求后脱离了所属模块。现在仅独立链接测试开启 `trames-vfs/kernel-link`，在 VFS 内执行原有缓存断言。另检查资源等待提交前后的可暂停状态。正式 Guest 构建不启用该测试入口。

## 验证结果

最终候选 43 在首次返回前将退出游标与原等待对象一起保留，避免丢掉后备提供者仅以弱引用追踪的请求。候选 42 的三端运行已通过，发现这项生命周期风险后重新构建两套镜像。下表只列最终源码的结果。不同测试配置覆盖范围有交集。

| 检查 | 结果 |
|---|---|
| 无默认特性的 trames-shared 驻留执行器及 Guest 同步 | 17 通过。该部分在两版之间未变化。 |
| trames-kernel 与 trames-session 的 futex、retirement 用例 | 41 和 9 项通过。含 512 轮取消、重排、解锁竞争，保留最后一个 Wait 引用直到检查完全部队列。 |
| 解释器任务兼容性夹具的 futex、retirement 用例 | 72 通过。包括首次缺页、再次检查和完成时的原请求身份，以及原 CPU、冷任务和退出资源的交接。 |
| 构建边界 | Mac 构建、Linux x86_64 musl 的 Session、VFS、Vulkan 和 KVM 检查通过。独立硬件构建的旧内存入口清单为零。两种 ISA 均通过 `tests/abi/kernel-link/check.py` 的独立链接与 ELF 检查，未在裸机运行该测试镜像。 |
| 真实四核 Guest | [24 组输入和内核哈希](common-kernel-r2be-20261222/correctness.csv)。HVF、KVM、WHPX 各 24 项通过，共 72 次。包含寄存器、用户内存、传输、跨核交接和新的四线程程序。 |
| 原生 Linux 对照 | Linux 6.14.8-2-pve 执行与 KVM、WHPX 哈希相同的 amd64 四线程 ELF，退出码 0。只对此程序做了原生对照。 |

[四线程程序的四核记录](common-kernel-r2be-20261222/futex.csv)中，每个后端的四颗 vCPU 都有任务进入记录。HVF、KVM、WHPX 的 `user_ipi` 分别为 0、1、2，`user_device` 均为 0。前者统计中断到达时正在运行用户态的情况，不能推出 VM exit 总数。是否能先跑另一个任务由强制争锁的驻留执行器测试单独判定。真实程序没有记录每次桶竞争。

复现可使用 `cargo test --locked -p trames-kernel -p trames-session --lib -- futex retirement` 和 `cargo test --locked -p trames-shared --no-default-features --lib -- embedding::resident sync::guest`。解释器夹具为 `tests/abi/check-task-conformance.py` 的 futex 与 retirement 过滤项。跨架构用例通过 `session_probes.build_probes` 构建静态、去符号的 `session_futex`，再由 `arm_session.pack` 配合对应的四核正式 Session 内核运行。断言程序退出码为零且标准输出、错误输出为空。

## 验收边界

本批范围是已支持的 futex 操作所用的桶和相关退出交接。没有新增 futex 命令，也没有验证完整的调度优先级继承。未绑定唤醒的收件队列、跨核迁移和部分生命周期协调仍有控制锁。设备写入、日志和元数据事务仍有同步入口。CPU 集、物理内存授权及设备撤销需要单独核对。未做 Firefox 计时、全量 gVisor、完整设备组合或五端产品放行。Hosted 继续作为默认部署。
