# 通用内核 io_uring 请求调度、等待与取消

[通用内核计划](../roadmap/trames-kernel-tramix-20261213.md#guest-内核同步与互斥锁) · 2026-12-15

实现提交 `19684c78`。

## 共享边界

原先的 Hosted 控制分派文件已移除。现在两端共用三组逻辑。

- [请求状态](../../crates/trames-kernel-files/src/uring/request.rs)保存提交者、依赖、超时、轮询边沿、资源标签和重试状态。一次读取 timespec 同时得到初始时间和重复周期。跨页等待后继续读剩余字节。Hosted 的快速字节操作、原始执行者和单进程执行路径共用轮询边沿判断。
- [请求调度](../../crates/trames-kernel-files/src/uring/execution.rs)处理可执行顺序、轮转、等待、运行中索引、取消、链接超时、缓冲组管理、CQ 容量、多次完成及标签释放。一次调度最多产生 64 个后续仍会重复的完成项，其余请求保留到下一轮。这个值不限制环上的请求总数。调用文件操作之前移出请求并登记身份，释放环借用，执行完成后再恢复或退休。批量取消单次遍历，保持幸存请求的顺序。
- [进入与等待](../../crates/trames-kernel-files/src/uring/enter.rs)统一参数规范化、最短等待和常规截止时间的切换、超时完成计数以及信号与已有 CQE 的优先级。Hosted 保留信号掩码租约和原调用回执。Guest 通过自己的计时器和文件事件订阅恢复等待。

[Guest 环文件](https://github.com/project-trames/trames-runtime/blob/829a37fa9dd5ed0467e5d172e63924bed7150bec/guest/common/uring/mod.rs)、[注册](https://github.com/project-trames/trames-runtime/blob/829a37fa9dd5ed0467e5d172e63924bed7150bec/guest/common/uring/registration.rs)、[执行适配](https://github.com/project-trames/trames-runtime/blob/829a37fa9dd5ed0467e5d172e63924bed7150bec/guest/common/uring/execution.rs)与针对这些代码的测试移到 guest/common/uring。用户地址上限由现有向量访问接口提供。当前由 AArch64 Guest 文件层使用，AMD64 Guest 尚未接入这个文件层。

## Linux 对照和修正

- Linux 的 [ETIME_SUCCESS](https://github.com/torvalds/linux/blob/v7.0/io_uring/timeout.c#L245-L260) 影响链接失败传播，完成值仍为 -ETIME。对照程序使用零时长超时和软链接 NOP，检查前一项返回 -62，后一项返回 0。
- [超时更新](https://github.com/torvalds/linux/blob/v7.0/io_uring/timeout.c#L417-L475)区分 UPDATE 与 LINK_TIMEOUT_UPDATE。原生验证两位同时置位且找不到目标返回 ENOENT，UPDATE 搭配 REALTIME 返回 EINVAL。保留原截止时间的错误用例改用后一种组合。
- 按[异步取消匹配](https://github.com/torvalds/linux/blob/v7.0/io_uring/cancel.c#L29-L62)组合操作码、原打开文件和用户数据。普通取消按环查找，退出清理按原地址空间及任务查找。对照[批量计数](https://github.com/torvalds/linux/blob/v7.0/io_uring/cancel.c#L156-L188)，无目标的 ANY 返回 0。更新轮询记录后清除其旧边沿状态。

## 验证

- [原始系统调用程序](../../tests/abi/guest/arm_ring_execution.h)在 ARM64 Linux 7.0.0-44-generic、Hosted 1 CPU 和 4 CPU 上均返回 0。除上述情形外，验证轮询更新后按 fd、操作码和新用户数据精确取消，以及取消余下两个轮询。按身份比较完成项，允许原生异步完成顺序变化。
- [通用层新增测试](../../crates/trames-kernel-files/src/uring/execution_tests.rs)验证跨页时间输入、边沿复位、多条件取消和任务隔离、执行中与等待中的取消、绝对墙钟超时、双阶段等待和信号。通用文件层 134 项及 Clippy 通过。AArch64 与 x86_64 裸目标编译、链接和指令检查通过。
- macOS、Linux 各通过定向测试 421 项和完整会话测试 44 项，两端 guest-amd64 会话构建检查通过。定向计数包括两个构建配置的重叠用例，跳过手工计时。另通过 21 项内核一致性测试。
- [专用镜像](https://github.com/project-trames/trames-runtime/blob/829a37fa9dd5ed0467e5d172e63924bed7150bec/guest/common/uring/fixture.rs)在 EL1 操作真实环页。等待期间替换 fd 并写入下一条 SQE，原始 eventfd 触发后恢复同一等待，SQ head 未额外前移。另覆盖跨页时间输入、链接超时、重复定时器、两个环使用相同标识时的取消隔离，以及关闭环后清理剩余任务引用。HVF 和 KVM 各通过标量、SIMD 和寄存器覆写镜像。普通镜像每个后端通过 maps 78、memfd 48、asid 15、sparse 21 次，六种布局通过检查。

## 尚未开放

专用镜像直接在 EL1 驱动控制类请求和轮询，等待测试在同一个任务内分步执行。它没有验证真实多任务调度、冷文件页外部返回或普通程序进入 425–427。Guest 还需补齐文件、管道和套接字的请求执行、环间引用关系、后台进度、完整的用户参数与信号掩码接入，再整组开放。尚不能据此判断 WHPX 或 Firefox 性能。
