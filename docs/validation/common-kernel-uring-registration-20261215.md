# 通用内核 io_uring 注册与 Guest 固定页

[通用内核计划](../roadmap/trames-kernel-tramix-20261213.md#guest-内核同步与互斥锁) · 2026-12-15

实现提交 `8e82499d`。

## 注册及事件投递

[通用注册层](../../crates/trames-kernel-files/src/uring/registration.rs)统一单个环上的固定文件和缓冲区表、分配区间、eventfd、操作探测、提供式缓冲组及状态查询。注册返回需要释放的对象，由调用方离开临界区后销毁。跨环克隆和任务私有环编号仍有单独的所有权协议。

- Hosted 与 Guest 共用真实 UID 对应的锁页账户。固定页计费保留到最后一份引用释放。缓冲组的描述符读取、部分消耗和写回使用同一个解码器，写回范围不覆盖 bid 和生产者 tail。
- 探测参数先检查空地址和 256 项上限，再读取并验证有效输出范围。参照 Linux 的 [注册分派](https://github.com/torvalds/linux/blob/v7.0/io_uring/register.c#L720-L743)和 [probe 处理](https://github.com/torvalds/linux/blob/v7.0/io_uring/register.c#L38-L69)。
- 普通 eventfd 按 CQ 发布批次通知一次。异步监听记录强制异步请求在队列中的位置，处理跨溢出、回绕和临时禁用。参照 [Linux eventfd 触发与去重](https://github.com/torvalds/linux/blob/v7.0/io_uring/eventfd.c#L62-L108)。当前执行器使用 IOSQE_ASYNC 标记区分强制异步完成，尚未覆盖 Linux io-wq 自动转交工作线程的全部情形。

## Guest 物理页

[Guest 注册适配](https://github.com/project-trames/trames-runtime/blob/829a37fa9dd5ed0467e5d172e63924bed7150bec/guest/common/uring/registration.rs)负责访问用户地址、保留原始打开文件、取得物理页和触发唤醒。[页引用](https://github.com/project-trames/trames-runtime/blob/829a37fa9dd5ed0467e5d172e63924bed7150bec/guest/aarch64/memory/address/pin.rs)在写权限及写时复制处理完成后取得。普通内存使用帧引用，卷映射使用卷帧所有权。内核创建的描述符页由共享内存对象持有，已有映射可以继续访问原对象。

- 帧计数单独记录长期写引用。保护恢复和写时复制判断排除这些引用，保持同一进程的用户地址和在途请求指向同一物理页。
- 有写引用时，fork 事先计算需要立即复制的私有页和页表空间。子进程获得快照，父进程继续使用原物理页。共享映射继续引用同一页。覆盖低地址密集页表、高地址稀疏页表和 PROT_NONE。
- 帧信息从每帧 8 字节增加到 12 字节。调整现有每个物理区的控制区布局，编译时检查位图和元数据不重叠，用户数据区大小保持不变。

## 验证

- [原始系统调用](../../tests/abi/guest/arm_ring_registration.h)随 arm_uring.c 在 ARM64 Linux 7.0.0-44-generic 和 Hosted 1、4 CPU 上通过。包括探测边界、无效参数、重复注册、解除通知、同批两个 NOP、禁用通知、异步模式下的普通及强制异步 NOP。
- [EL1 注册测试](https://github.com/project-trames/trames-runtime/blob/829a37fa9dd5ed0467e5d172e63924bed7150bec/guest/common/uring/fixture.rs)使用首进程的真实映射，覆盖跨页固定、部分失败回滚、注销后保留、fork、权限恢复、解除映射、固定文件和缓冲组编号复用。旧组仍有请求时注销并重建，完成旧请求后核对新组内容。测试注入 64 MiB 锁页额度。[EL0 测试](../../tests/abi/guest/arm_ring_pages.c)检查继承的 eventfd、32,768 项描述符区、双重映射、短映射失败、增量更新和关闭后访问。
- HVF、KVM 各通过标量、SIMD、SIMD 寄存器覆写三种专用镜像。普通镜像每个后端通过 maps 78、memfd 48、asid 15、sparse 21 次，共 162 次。六种普通镜像布局检查通过。AArch64 和 x86_64 裸目标编译、链接及指令检查通过。
- 通用文件层 122 项及 Clippy 通过。macOS 和 Linux 各通过 421 项定向测试、44 项完整会话测试以及 guest-amd64 会话构建检查。定向数字包含默认和 guest-amd64 构建中重叠的用例，跳过手工计时。另通过内核一致性测试 21 项。

## 后续

Guest 注册由测试镜像在 EL1 调用。普通用户程序的 425–427 仍未开放。接下来要把真实任务的锁页上限、注册过程中跨缺页等待的输入保留、任务私有环索引和跨环克隆接到 Guest，还需完成请求执行、取消与退出清理。尚未做多 vCPU Guest、WHPX 或 Firefox 端到端性能验证。
