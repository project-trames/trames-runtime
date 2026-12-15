# 通用内核管道分包和页槽管理

[通用内核计划](../roadmap/trames-kernel-tramix-20261213.md#guest-内核同步与互斥锁) · 2026-12-15

在[直接描述符](common-kernel-uring-direct-20261215.md)基础上，`b35b9aee` 将分包、容量和短读规则放进 [共享管道](../../crates/trames-kernel-files/src/pipe.rs)。[Guest](../../guest/aarch64/files/pipe.rs) 保留用户拷贝和任务唤醒，Hosted 保留文件身份、等待和跨资源传输。另一个提交 `960344f4` 修正了并发读取内存统计时偶发的额外检查点。

## 管道和 FIFO

- `pipe2(O_DIRECT)` 只在写端设置分包标志。通过 `F_SETFL` 切换时，同一打开文件描述的别名立即观察到变化，已排队的数据保留原有边界。一个写请求中超过 4096 字节的部分分到后续页。短读成功时丢弃本包未读部分，零长度读取和未交付数据的取消保留队首。向量读写按完整请求处理。行为对照 [Linux 的读取和写入](https://github.com/torvalds/linux/blob/v7.0/fs/pipe.c#L300-L507)。
- 一页中已经读走的前缀不能拿来写。普通写入可以把长度对页大小取余的部分合并到可合并尾页。满管道读走 3 字节后，`splice` 仍返回 `EAGAIN`，读完该页才释放槽。缩容、预留和可写事件按页槽计，`FIONREAD` 按有效字节计。跨管道 [splice 和 tee](../../crates/trames-vfs/src/stream_transfer.rs) 传递分包信息，截断传输保留源端剩余字节。读取源布局后释放源锁，再提交目标，不跨文件操作持锁。参见 [Linux 管道间传输](https://github.com/torvalds/linux/blob/v7.0/fs/splice.c#L1620-L1865)。
- Guest 创建空管道时按需分配数据存储。移除 64 KiB 扩容限制，复用共享扩容权限和占用检查。设置 4096 个 fd 的软限制并保留标准输入输出和错误描述符时，成功创建 2046 对空管道。随后逐页写到 `ENOMEM`，验证失败没有增加可读字节，释放另一对管道后重试成功。该数量来自测试的 fd 限制。
- FIFO 打开首先处理读写双方的连接。非阻塞写端没有读者时返回 `ENXIO`，完成连接后直接打开的 `O_DIRECT` 返回 `EINVAL`，预留槽回收。打开后可用 `F_SETFL` 设置分包模式。最后一个打开文件描述关闭时释放数据并恢复默认容量。
- 普通和固定描述符的 `IORING_OP_PIPE` 共用标志检查。amd64 提交项先转换为共享 ABI 的标志位。普通 `pipe2` 在检查用户输出地址之前验证标志和预留 fd。

## 并发读取内存统计

在相同的 29 项进程测试中，旧测试程序和管道提交各自的 35 轮对照都出现过 1 次额外的虚拟内存检查点。单独跑该进程用例 50 次没有复现。新增[确定性回归](../../crates/trames-memory/src/smaps.rs)在第一条 `smaps` 结果唤醒读者时立即提交 `smaps_rollup`，修改前触发了原先的错误判断，修改后通过。

[内存请求分类](../../crates/trames-memory/src/read_export.rs)现在分别判断是否还有工作和是否需要执行者归还内存视图。下一条统计请求有自己的唤醒，可以留给下一轮。混合批次中的真实页读取、回收、控制和传输仍走原来的检查点。原进程测试保留零检查点断言。

修复后首次重跑 100 轮没有再触发检查点断言，但第 24 轮有一次进程没有写入完成标记。追加 200 轮对照，旧版有 5 轮出现额外检查点，修复版 200 轮通过。代码检查发现有界解释器测试收到旧空闲通知后，没有复查待处理的统计等工作。`87d061a8` 在[测试执行器](../../crates/trames-session/src/run_queue.rs)中补上复查和重新通知，并加入[队列无可运行任务但有统计请求的用例](../../crates/trames-session/src/process_lifecycle_memory.rs)。生产会话有独立的终止判断。未能单独还原第 24 轮的确切调度顺序。

## 验证

- [分包探针](../../tests/abi/guest/arm_packet.h) 由 [匿名管道](../../tests/abi/guest/arm_pipe.c) 和 [io_uring](../../tests/abi/guest/arm_uring.c) 共同使用。ARM64 原生 Linux 7.0.0-44-generic、Hosted 解释器和 Mac HVF 上的 io_uring 探针通过，后两者各测 1 核和 4 核。包括普通和固定描述符的创建、导出、短读、`tee` 和 `splice`。
- HVF 和 ARM64 KVM 均执行无 SIMD、SIMD、主动破坏 SIMD 寄存器的三种 Guest 镜像。每个后端验证 57 次匿名管道及 shell 流水线、111 次 [FIFO](../../tests/abi/guest/arm_fifo.c) 场景，包含内存文件系统、持久化和重新打开。原生 Linux 对照 17 项匿名管道及 shell 场景、15 项 FIFO 场景。
- Apple 和 Linux 各通过 382 项定向测试，各忽略 3 项手动测量。进程和调度定向测试 56 项通过，修正空闲判断后原 29 项组合连续 300 轮通过。Mac HVF 的 5 项 Hosted 测试通过。
- 通用文件层 109 项测试通过。AArch64 和 amd64 无标准库构建、静态链接和指令检查通过。六种 ARM Guest 内核镜像通过布局检查。Linux 宿主 amd64 ABI 检查通过。

## 后续范围

当前内核未实现 watch queue 和密钥通知，`O_NOTIFICATION_PIPE` 采用 [Linux 未编译通知功能时的 ENOPKG](https://man7.org/linux/man-pages/man2/pipe.2.html)。对照机启用了该功能，此项仍有差异。仍需补全按用户统计的管道页额度。Guest 的 425、426、427 仍未开放。本批未在 WHPX 上测量桌面帧率。
