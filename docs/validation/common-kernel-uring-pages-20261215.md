# 通用内核 io_uring 环文件与映射

[通用内核计划](../roadmap/trames-kernel-tramix-20261213.md#guest-内核同步与互斥锁) · 2026-12-15

在[直接描述符](common-kernel-uring-direct-20261215.md)和[通知管道](common-kernel-watch-queue-20261215.md)基础上，`b54820d1` 接入了 ARM64 Guest 的环文件、物理页和映射生命周期。Guest 的 425、426、427 仍然全部关闭。本批通过专用镜像预建文件进行验证，应用还不能在 Guest 中自行建环、提交请求或注册资源。

## 环文件和物理页

- [Guest 文件](https://github.com/project-trames/trames-runtime/blob/829a37fa9dd5ed0467e5d172e63924bed7150bec/guest/common/uring/mod.rs)使用现有的文件额度和 fd 预留、发布、撤销路径，持有独立的打开文件描述。参数输出失败会退还文件和页。最后一个 fd 关闭后，存活的 VMA 继续保留文件。接通 fstat、fstatfs、procfs 链接及映射名称和 poll、epoll。
- [Guest 页存储](https://github.com/project-trames/trames-runtime/blob/829a37fa9dd5ed0467e5d172e63924bed7150bec/guest/aarch64/memory/address/ring.rs)在发布时就持有全部物理页。SQ 与 CQ 映射同一对象，SQE 单独持有。内核通过 EL1 别名读写，只有 SQ 尾和 CQ 头使用 acquire，SQ 头和 CQ 尾使用 release。支持 SQE128、CQE32、NO_SQARRAY 组合。没有新增宿主服务或常驻线程。
- [共同就绪规则](../../crates/trames-kernel-files/src/uring/queue.rs)同时检查可读和可写方向。SQ 有空间报告 OUT 和 WRNORM，CQ 有完成或溢出待刷新时报告 IN 和 RDNORM。观察者不消费溢出记录。Hosted 消费 SQ 槽后在锁外通知，包含无效数组下标和请求尚未完成的情形。参见 [Linux 的轮询实现](https://github.com/torvalds/linux/blob/v7.0/io_uring/io_uring.c#L2102-L2136)。

## 原生对照带来的修正

对照 Linux 7.0 ARM64 的实测结果与[区域选择、页插入和地址检查](https://github.com/torvalds/linux/blob/v7.0/io_uring/memmap.c#L220-L324)，同步修正了两端映射行为。

- 非零地址提示返回 EINVAL。区域按偏移掩码选择，队列可只映射前缀，SQE 空间不足返回 EFAULT。允许更长的 VMA，未插入的页访问触发 SIGBUS。Hosted 将两段分开保留，队列末尾不会暴露紧邻的 SQE。
- 私有映射在首次写入时复制。MADV_DONTNEED 后被丢弃的环页无法再次调入，其他别名和已 fork 的地址空间仍然有效。Guest 低地址页和稀疏区间均遵循这一规则。Hosted 由页对象给出丢弃后的空页，其余文件继续沿用原有行为。
- 双平台回归发现，缺少标识的空页会阻止创建整个并行内存视图。修正后使用区域内独立于有效页的标识。并行视图能创建，空页读写仍返回总线错误。

## 验证

- [原生与 Hosted 的系统调用探针](../../tests/abi/guest/arm_uring.c)在 Linux 7.0.0-44 ARM64、Hosted 1 核、4 核通过。[共用映射检查](../../tests/abi/guest/arm_ring_map.h)也由 Guest 执行。覆盖非零地址、非法区域、过短 SQE、禁止执行、私有写时复制、别名和丢弃后用户复制失败。
- 用 [arm.py](../../tests/abi/guest/arm.py) 的 `--ring-probe` 构建专用镜像。[测试程序](../../tests/abi/guest/arm_ring_pages.c)由[运行器](../../tests/abi/guest/arm_ring_pages.py)在 HVF 和 KVM 的标量、SIMD、SIMD 寄存器覆写镜像分别执行。每次覆盖 8 种布局和 32,768 个 SQ 槽、65,536 个 CQ 槽的最大配置。EL1 从最后一个 SQE 读取标识再跨 CQ 尾写入两条测试记录，EL0 检查数据、轮询、关闭后访问、fork、映射切分、权限、procfs 及子进程收到的 SIGBUS。每次运行都没有存储请求。
- 普通镜像各后端通过 maps 78、memfd 48、asid 15、sparse 21 次，共 162 次。六种普通镜像布局检查、裸目标 AArch64 和 x86_64 编译、链接及指令检查通过。
- 共享文件层 117 项、内核一致性 23 项通过。macOS 和 Linux 各通过 481 项定向测试和 44 项会话测试。定向数字包含默认和 amd64 两种构建中重叠的用例，均跳过手工计时。共享文件层 Clippy 通过。

## 后续

下一步是将请求持有、提交和完成、注册资源、等待与取消接到 Guest，再整组开放系统调用。现有 Hosted 对未完成请求和导入元数据的固定预算也需要改为按实际资源计费。专用镜像没有执行真实用户提交。尚未验证多 vCPU Guest、WHPX 桌面性能和应用级负载。
