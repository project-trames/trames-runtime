# 通用内核 io_uring 队列与请求生命周期

[通用内核计划](../roadmap/trames-kernel-tramix-20261213.md#guest-内核同步与互斥锁) · 2026-12-15

[上一批工作台测试](common-kernel-guest-arm-shmem-20261215.md)记录了 Guest 调用 425 时返回 ENOSYS。本批实现 `0516e027` 先让现有 Hosted 入口使用可直接链接进内核的队列代码。Guest 还没有接入这组系统调用。

## 共用实现

- [队列布局与协议](../../crates/trames-kernel-files/src/uring.rs)统一校验 120 字节参数、SQE、操作探测和 mmap 范围。队列使用内核保存的尺寸和游标，用户改写输出掩码不会改变访存边界。SQ tail 和 CQ head 用 acquire 读取，SQ head 和 CQ tail 用 release 发布。其余读取和写回使用现有共享页访问。没有新增全局锁、线程或宿主回调队列。
- [请求顺序和完成](../../crates/trames-kernel-files/src/uring/queue.rs)跟踪前驱、软链接和硬链接、drain、超时计数、重复完成与溢出队列。等待和执行中的取消按同一份请求身份匹配。多次完成在终态才释放依赖。文件引用、页面、时钟、等待和实际执行仍由 Hosted 持有。
- SQ 最大 32,768 项，CQ 最大 65,536 项。CQSIZE 先取整再比较，CLAMP 按各自上限处理。支持 SQE128、CQE32、NO_SQARRAY 自由组合。CQ 起点随实际 SQ 索引区长度对齐，映射方读取返回偏移。普通 4/8 队列和 SQE 共占 2 个 4 KiB 页，原来为 6 页。扩展记录布局没有增加操作码。
- 固定文件表独立于队列大小。注册超过 1,048,576 项或当前 RLIMIT_NOFILE 返回 EMFILE。降低软限额不改变已注册的槽位。原始、延迟恢复和单任务路径使用同一个判定。

对照 Linux 的[队列上限](https://github.com/torvalds/linux/blob/v7.0/io_uring/io_uring.h#L158)、[队列取整](https://github.com/torvalds/linux/blob/v7.0/io_uring/io_uring.c#L2644)、[操作探测](https://github.com/torvalds/linux/blob/v7.0/io_uring/register.c#L38)与[文件注册规则](https://codebrowser.dev/linux/linux/io_uring/rsrc.c.html#556)。

## 验证

- [AArch64 对照程序](../../tests/abi/guest/arm_uring.c)用相同静态 ELF 在原生 Linux 7.0.0-44-generic 和 Hosted 解释器 1、4 CPU 下各返回 0。8 种格式按返回偏移映射，SQ 128 项，CQ 请求 127 项取整到 128。验证逆序索引、CQE32 扩展字段清零、满队列溢出后回填。另测带索引的 32,768 项整批提交与无索引的 32,769 项 CLAMP，逐一比对完成值。1 项 SQ 注册 4,097 个文件槽，超限返回 EMFILE，降低软限额到 8 后仍能在表尾跳过、替换、关闭原 fd 和移除，越界返回 EINVAL。
- Apple 与 Linux ARM64 各运行 `trames-kernel-files`、`trames-linux`、`trames-vfs` 的 `uring` 名称筛选，各通过 4、155、13 项，另各通过 1 项 poll 保留原始环的测试。筛选含名称带 during 的用例，手动订阅耗时基准未运行。Linux ABI 单测启用 guest-amd64。Apple 的 AArch64 kernel-conformance 筛选另通过 15 项。
- macOS 产品测试切换到实际 CQ 偏移。重新生成与当前源码匹配的 Guest CLI 后，HVF 的原始资源、嵌套事件、元数据和信号 4 项硬件回归全部通过。前三项各跑 4、12 CPU，信号另跑 1 CPU。这里使用 Hosted 内核和 HVF 用户指令执行器。
- `trames-kernel-files` 在 aarch64-unknown-none-softfloat 与 x86_64-unknown-none 上通过检查，库测试通过 Clippy。Apple 上默认配置的 trames-linux 测试目标通过编译检查。

## 未完成项

Guest 的 425、426、427 尚未开放。下一步需要接入共享页映射、文件和缓冲区的持有与撤销、操作执行、等待恢复、取消和退出清理，再对整组入口做同一份对照。现有 Hosted 支持 31 个操作码，未实现 SQPOLL、IOPOLL 等模式。未完成请求及导入元数据仍有背压预算，本批放宽到可提交满 SQ 的普通请求，尚未统一为按实际资源计费。没有复测 WHPX、Firefox 帧率或工作台耗时。
