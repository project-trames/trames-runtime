# 通用内核 io_uring 直接描述符

[通用内核计划](../roadmap/trames-kernel-tramix-20261213.md#guest-内核同步与互斥锁) · 2026-12-15

在[注册环和固定缓冲区克隆](common-kernel-uring-clone-20261215.md)基础上，`a036505d` 将直接描述符分配、关闭和回滚身份放入 [no_std 文件层](../../crates/trames-kernel-files/src/uring/direct.rs)。[Hosted 请求执行器](../../crates/trames-linux/src/direct/uring/actor_direct.rs)保留原始任务、文件和用户内存。Guest 侧仍未开放 425、426、427。

## 槽位和文件所有权

- 支持 FILE_ALLOC_RANGE（注册命令 25）。自动分配在指定范围内从提示位置开始，必要时绕回。显式目标使用一基编码，可以替换范围外的有效槽。更新偏移和返回的槽号均从零开始。检查空范围、加法溢出、表边界、空槽与满表，参见 [Linux 文件表](https://github.com/torvalds/linux/blob/v7.0/io_uring/filetable.c#L14-L148)。
- OPENAT、OPENAT2、SOCKET、ACCEPT 可直接安装到固定槽。创建期间的输出只在本次操作内部可见，不占进程 fd。CLOSE 释放指定槽。FIXED_FD_INSTALL 将同一打开文件描述导出为普通 fd，默认置 CLOEXEC，可以显式关闭。导出服从当前 RLIMIT_NOFILE。参见 [Linux 打开、关闭和导出](https://github.com/torvalds/linux/blob/v7.0/io_uring/openclose.c#L205-L297)和[套接字路径](https://github.com/torvalds/linux/blob/v7.0/io_uring/net.c#L1513-L1659)。
- FILES_UPDATE 支持定点更新、跳过、清空、自动分配和槽号回写。已有成功项时返回完成数量。定点替换中无效的新 fd 会清掉原槽。PIPE 支持普通 fd 对、显式相邻槽和自动分配两个槽。第二端安装失败、输出失败或取消会撤销本次安装，已经被并发替换的槽得以保留。参见 [Linux 数组更新](https://github.com/torvalds/linux/blob/v7.0/io_uring/rsrc.c#L387-L466)和[管道安装](https://github.com/torvalds/linux/blob/v7.0/io_uring/openclose.c#L299-L423)。
- 同批打开、导出、关闭的链式测试在 Linux 成功，首版 HVF 在核对完成项时失败。修正后，可能依赖前序安装的固定文件请求在首次执行时取文件和资源标签，缺页或阻塞后保留原引用。多次接收连接每次成功后释放本轮接收状态，后续连接取得独立文件。

## 验证

- [ARM64 原始系统调用](../../tests/abi/guest/arm_uring.c)在原生 Linux 7.0.0-44-generic、Hosted 解释器和 Mac HVF 通过。后两者各测 1、4 核。把 RLIMIT_NOFILE 软上限降到 0，直接打开目录和创建套接字仍成功，导出返回 EMFILE。还覆盖 Unix 套接字接收和读数据、槽位回绕、失败回滚、导出标志、管道传输和链式调用。
- Apple 和 Linux 各通过 253 项定向测试，各忽略 3 项。用 1,048,576 项稀疏表的最后两槽连续接收两个连接。故障测试在输出跨页时让另一线程重新安装相同的打开文件描述，随后取消原请求，验证新槽保留。另测输入跨页时关闭并复用原 fd，已完成部分不重放。
- 公共文件层全部 108 项库测试、16 项会话测试和 5 项 HVF 测试通过。测试范围有重合。无标准库 ARM64 和 x86_64 编译、公共文件层 Clippy、Linux 的 guest-amd64 会话构建检查通过。

## 仍需处理

PIPE 沿用现有管道提供者，支持流式管道、非阻塞与普通 fd 的 CLOEXEC。O_DIRECT 分包和通知管道仍需在共享管道实现中统一处理。终端文件的注册依然受原有任务权限模型限制。NO_MMAP、REGISTERED_FD_ONLY、SINGLE_ISSUER 等建环模式及 Guest 内核的共享映射、请求执行、等待和取消仍需接通。本批未测 WHPX 或桌面帧率。
