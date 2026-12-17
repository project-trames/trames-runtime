# 通用内核 Guest io_uring 直接描述符与管道回写

[通用内核计划](../roadmap/trames-kernel-tramix-20261213.md#guest-内核同步与互斥锁) · 2026-12-15

实现提交 `9aeb460f`，延续[固定槽分配与发布](common-kernel-uring-direct-20261215.md)和[请求调度](common-kernel-uring-execution-20261215.md)。

## 描述符和等待

- [通用文件层](../../crates/trames-kernel-files/src/uring/direct.rs)负责 FILES_UPDATE 的定点替换、跳过、清空、自动分配、部分成功和编号回写。与直接 PIPE 共用分段回写和撤销逻辑。输入使用[定长导入游标](../../crates/trames-kernel-files/src/iovec.rs)，跨页等待保留已读字节。恢复时沿用已经创建的管道，失败或取消时只撤销本次尚未交付的槽，保留并发重新安装的同一打开文件描述。
- [Hosted 适配](../../crates/trames-linux/src/direct/uring/actor_direct.rs)和 [Guest 适配](https://github.com/project-trames/trames-runtime/blob/829a37fa9dd5ed0467e5d172e63924bed7150bec/guest/common/uring/direct.rs)在环表临界区外执行用户内存访问、文件查找和旧引用析构。Guest 的 SOCKET 和 PIPE 可直接创建固定文件，避免占用普通 fd。FIXED_FD_INSTALL 共享原打开文件描述，按标志设置 CLOEXEC 并遵守普通 fd 上限。CLOSE 可关闭普通 fd 或固定槽，拒绝把环本身作为普通关闭目标。
- [描述符表](../../guest/common/descriptors.rs)和[管道](../../guest/common/pipe.rs)从 AArch64 目录移入 guest/common。普通管道在等待输出页前检查标志和配额、预留两个 fd，回写成功才发布。任务销毁时从原提交者的表撤销预留。
- [Guest 执行器](https://github.com/project-trames/trames-runtime/blob/829a37fa9dd5ed0467e5d172e63924bed7150bec/guest/common/uring/execution.rs)对链式、排空及同批可能发生文件表更新后的固定来源，推迟到首次执行时查找并取得标签。独立请求仍保留提交时的引用。首次 HVF 检查发现旧测试在提交后注销文件表，却要求后续链式操作继续使用已注销的固定槽。[拆分后的用例](https://github.com/project-trames/trames-runtime/blob/829a37fa9dd5ed0467e5d172e63924bed7150bec/guest/common/uring/fixture.rs)分别检查独立请求保留文件、链式请求返回 EBADF，以及固定缓冲区保留原物理页。

## 对照与回归

- [原始 SQE](../../tests/abi/guest/arm_ring_direct.h)在 ARM64 Linux 7.0.0-44-generic、Hosted 1 核和 4 核、HVF 与 KVM 专用镜像通过。覆盖分配范围回绕、跨页部分回写、无效 fd 替换、链接更新后导出再关闭、分包管道、普通管道错误优先级及失败后 fd 复用。RLIMIT_NOFILE 软上限为零时直接管道和套接字仍成功，普通管道与导出返回 EMFILE。打开路径和接收连接用例仅在 Linux 和 Hosted 运行。
- [四次启动](../../tests/abi/guest/arm_ring_pages.py)在 HVF、KVM 的标量、SIMD、寄存器覆写镜像各通过一轮。本地阶段存储交接为零，写入 9 次，普通和直接管道跨页回写到冷文件私有映射共 3 次，重启逐字节复查原文件 3 次。每次交接均收到完成响应。
- 通用文件层 140 项及 Clippy 通过，包括跨页输入和回写不重放、取消及失败后保留重新安装的槽。AArch64 和 x86_64 裸目标编译、链接与指令检查通过。macOS 和 Linux 各通过 564 项定向测试和 44 项会话测试，定向计数有配置重叠，各跳过两次手工计时。两端 guest-amd64 会话构建和 21 项内核一致性测试通过。
- 六种普通镜像布局通过。HVF 与 KVM 均回归映射、memfd、地址空间、稀疏内存、Unix 套接字、TCP、管道、终端和存储等待。

## 范围

Guest 仍仅在专用镜像启用 425–427。路径操作、连接与消息收发、跨环引用、后台进度和完整用户参数仍需接入。本批没有测量 WHPX 或桌面应用性能。
