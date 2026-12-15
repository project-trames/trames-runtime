# 通用内核 io_uring 批量提交与完成队列溢出

[通用内核计划](../roadmap/trames-kernel-tramix-20261213.md#guest-内核同步与互斥锁) · 2026-12-15

实现提交 `9d911e5a`。

## 变更范围

[通用提交代码](../../crates/trames-kernel-files/src/uring/submission.rs)在 no_std 中读取一次 SQ tail，根据可信的环容量和本次请求数限定读取范围。批次持有尚未公布的游标、序号、软硬链接和后续文件查找策略。Hosted 可以在导入时交还执行槽，丢弃批次不会提前公布 SQ head。整批已接受请求进入队列后才公布 head 和 dropped。

- 坏数组下标消耗一个槽，递增 dropped 并停止，返回值只计已接收的请求。提交数少于请求数时直接返回。参照 Linux 7.0 的 [SQ 长度](https://github.com/torvalds/linux/blob/v7.0/io_uring/io_uring.h#L431-L439)、[提交循环](https://github.com/torvalds/linux/blob/v7.0/io_uring/io_uring.c#L1854-L1935)和 [enter 短提交](https://github.com/torvalds/linux/blob/v7.0/io_uring/io_uring.c#L2439-L2449)。
- 支持 IORING_SETUP_SUBMIT_ALL。准备失败的 SQE 自己保留错误，所在链中尚未执行的成员取消。默认在准备失败且链已结束时停止，设置 SUBMIT_ALL 时可继续处理下一条。文件描述符查找失败保留到执行阶段。参照 [Linux 的链式准备失败处理](https://github.com/torvalds/linux/blob/v7.0/io_uring/io_uring.c#L1718-L1767)。
- 去掉按 SQ 大小八倍限制未完成请求及按估算元数据大小截断批次的逻辑。请求、待运行队列和溢出队列按需要尝试预留空间。预留失败会缩小本次提交前缀，连一个请求都无法预留才返回 EAGAIN。移除了每次提交前遍历所有挂起请求的估算。64 次多次完成的调度预算继续用于公平轮转。
- 通用层计算 CQ 剩余空间时包含尚未写入共享页的在先完成记录。多次请求无法发布 MORE 时保留本次结果，以一条终态记录进入溢出队列并释放依赖。参照 Linux 的 [poll](https://github.com/torvalds/linux/blob/v7.0/io_uring/poll.c#L276-L284) 和 [timeout](https://github.com/torvalds/linux/blob/v7.0/io_uring/timeout.c#L66-L84)。

## 验证

[原始系统调用对照](../../tests/abi/guest/arm_ring_pressure.h)由 [arm_uring.c](../../tests/abi/guest/arm_uring.c) 调用。原生 ARM64 Linux 7.0.0-44-generic 和 Hosted 单核、四核使用同一静态程序。默认设置及 SUBMIT_ALL 各运行一遍。用 2 个 SQ 槽和 4 个 CQ 槽检查坏下标、越界 tail、无效操作、512 个 NOP 的溢出顺序、128 个挂起轮询的一次性取消、硬链接尾准备失败和满 CQ 多次轮询。Hosted 单元测试另覆盖一次提交 128 份各含 1024 个 iovec 的请求并逐个核对取消结果。

Guest 专用镜像用最后一个 SQ 槽构造回绕批次，从内核侧执行取项、入队、提交、完成和刷新。HVF、KVM 各通过标量、SIMD 和 SIMD 寄存器覆写三种配置，覆盖八种环布局和最大环。EL0 验证共享页可见性、映射和轮询。AArch64 与 x86_64 裸目标编译、链接及指令检查通过，共享文件层 120 项测试及 Clippy 通过。

macOS 和 ARM64 Linux 各通过 421 项定向测试与 44 项完整会话测试。定向数字包含默认和 guest-amd64 构建中重复的用例，按原约定跳过手工计时。两端 trames-session 的 guest-amd64 构建检查通过，另有 21 项内核一致性测试通过。

## 边界与后续

队列容器的预留失败可返回用户态。内部树节点、逐请求导入内存和资源引用仍依赖现有分配器，尚未实现完整的内存压力计费和故障注入。Guest 仍需接入真实请求的文件和缓冲区持有、执行、注册、取消、等待唤醒与任务退出，再整组开放 425–427。没有测量 WHPX、Firefox 或多 vCPU Guest 的性能。
