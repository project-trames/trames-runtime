# 通用内核 io_uring 标量、向量和固定缓冲区读写

[通用内核计划](../roadmap/trames-kernel-tramix-20261213.md#guest-内核同步与互斥锁) · 2026-12-15

实现提交 `c1cdca03`。

## 共享读写路径

- [通用向量导入](../../crates/trames-kernel-files/src/iovec.rs)由 Hosted 文件层、Guest 普通读写和 ring 请求复用。跨页等待保存已经读取的描述符片段。即使达到传输上限，也会继续验证剩余描述符。原始总长度独立记录，用于短传输的软链接判定。两端沿用各自的传输上限，Guest 使用 0x7ffff000，Hosted 的 ring 仍使用原有 1 MiB 上限。
- [Guest 缓冲区](../../guest/common/vectors.rs)和[文件传输](../../guest/common/transfer.rs)从 AArch64 文件目录移入 guest/common。[读写适配](https://github.com/project-trames/trames-runtime/blob/829a37fa9dd5ed0467e5d172e63924bed7150bec/guest/common/uring/bytes.rs)一次接入 READ、WRITE、READV、WRITEV、READ_FIXED、WRITE_FIXED。共享打开文件描述、显式偏移、管道、eventfd、监视描述符、终端、套接字及文件传输的现有实现。固定缓冲区按注册时保留的页和区间内偏移访问。普通用户缓冲区在提交者地址空间复制。
- [环执行](https://github.com/project-trames/trames-runtime/blob/829a37fa9dd5ed0467e5d172e63924bed7150bec/guest/common/uring/execution.rs)让就绪等待中的请求交还执行机会。提供缓冲区的读请求在 EAGAIN 时释放选取，存储或用户页等待期间保留原选取。正在外部存储交接的请求保留在执行中索引，响应先更新内核游标，恢复到原任务后完成复制、访问通知和同步写刷新。普通系统调用继续使用原来的等待队列。

## 验证

- [同一组用户态读写请求](../../tests/abi/guest/arm_ring_transfer.h)在 ARM64 Linux 7.0.0-44-generic、Hosted 1 CPU 和 4 CPU、HVF 与 KVM 专用 Guest 镜像上通过。覆盖六种读写、共享和显式偏移、零长度向量、固定文件及缓冲区、越界、管道短读取消软链接、缓冲区编号和耗尽。
- [EL1 夹具](https://github.com/project-trames/trames-runtime/blob/829a37fa9dd5ed0467e5d172e63924bed7150bec/guest/common/uring/fixture.rs)在提交后覆盖向量表、注销两张表、关闭并复用 fd、替换跨页映射。结果仍写回原页，新映射的哨兵值保持不变。另验空管道重试、NOWAIT、非法标志、eventfd 和 Unix 流套接字同批唤醒。
- [EL0 程序](../../tests/abi/guest/arm_ring_pages.c)在 GETEVENTS 等待子进程写管道。另用两次独立启动共享磁盘，同步向量写入 12,345 字节，重启后冷读并逐字节核对数据、文件位置、链接完成顺序和 CQ 项数。写入阶段创建、两次数据写和刷新共 4 次存储交接，冷读阶段查找和两次读取共 3 次。两个后端各 3 种镜像均通过，分别覆盖标量、SIMD 和寄存器覆写。
- 通用文件层 136 项及 Clippy 通过，AArch64 与 x86_64 裸目标编译、链接和指令检查通过。macOS 和 Linux 各通过 477 项定向测试及 44 项完整会话测试。定向计数包含两种配置的重叠用例，跳过手工计时。两端 guest-amd64 会话构建检查和 21 项内核一致性测试通过。
- 六种普通镜像布局通过。HVF 与 KVM 各通过 maps 78、memfd 48、asid 15、sparse 21 次，另验证 Alpine shell 流水线、管道 ABI、交互终端和 21 次延迟存储及退出场景。

## 开放条件

仅 `--ring-probe` 镜像允许测试程序从用户态进入 425–427，参数页常驻，enter 使用基本标志且不携带信号掩码。普通镜像仍整组关闭。读写标志目前仅接受 RWF_NOWAIT 及零值。后续还需完善读写标志与长度策略、其余文件和套接字操作、跨环引用、后台进度、用户参数与信号掩码。x86_64 裸目标验证覆盖通用库，AMD64 Guest 尚未接入这套文件层。本批没有测量 WHPX 或 Firefox 性能。
