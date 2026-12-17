# 第 408 批 · 多核 Unix 描述符传递和用户内存等待

接续[第 407 批](common-kernel-session-product-network-20261217.md)的 `6a3cd63e`。Debian Firefox ESR 本地截图期间，一次多核 HVF 运行在原 VFS 的 Unix 所有权图插入处收到 `Busy` 并中止。用独立 Linux 程序复查后，确认有两个不同的内核问题。

## 文件描述符所有权

不同 Unix 套接字的消息队列可并行执行。它们与 io_uring 注册文件共同引用一张[所有权图](../../crates/trames-vfs/src/ipc/ownership.rs)。队列准入不能替代共享图的同步，最后一次关闭也可能发生在原任务以外。旧镜像在读取图时同样可以触发 `Busy`。

沿用原来的图及每个实例的锁粒度。Guest 通过现有 ControlMutex 在竞争时订阅对象释放，等待期间不在当前栈上调度其他任务。Hosted 沿用标准库 Mutex。判环和插入仍为一个事务，遍历时只读取监听队列快照。遍历临时持有的强引用和删除的文件在离开图保护后释放，避免最后关闭重新进入同一张图。

## 用户内存等待

修正图同步后，ARM64 KVM 偶发在写入一个字节时得到 EFAULT。同一描述符连续两次从可执行文件的只读区读取返回 -14，改用栈缓冲区成功。诊断镜像在错误转换之前记录了 `async=false Pending(PageFault { address: 2097440, ready: true })`。该地址是 Linux 程序中的字符串，等待已就绪也不会把已经返回的错误撤回。

Guest 中访问页内区域、首次计费都可能产生可恢复等待。普通地址空间没有异步后备或内存压力也可能遇到这种竞争。原内核的[内存对象](../../crates/trames-memory/src/cpu_memory.rs)和[执行视图](../../crates/trames-memory/src/parallel/access.rs)现在共同查询[等待能力](../../crates/trames-memory/src/residency.rs)，在系统调用产生副作用前选择已有的可恢复路径。原 Linux 层负责保存文件引用、已导入的片段和复制进度。不在 socket 写入路径内循环重试，也不放宽真正的地址错误。Hosted 保留原判断。诊断插桩未进入提交。

## 验证方法

[四进程程序](../../tests/abi/guest/session_rights.c)用 SCM_RIGHTS 传递一个独立 socketpair 的一端，发送后立即关闭原描述符。每个子进程做 128 轮，覆盖直接关闭未读队列、普通 read 丢弃附件、两次 MSG_PEEK 再消费、经导入描述符写入并核对对端字节，以及最后一次关闭后的 EOF。四进程共完成 512 轮。测试复用[两种架构的 Session 并发入口](../../tests/abi/guest/arm_session_smp.py)，可传入预编译的同一 ELF 与原生 Linux 对照。

```sh
python3 -B tests/abi/guest/arm_session_smp.py --case rights --native
python3 -B tests/abi/guest/arm_session_smp.py --case rights --kernel "$kernel" --monitor "$monitor"
```

x86_64 使用 `--amd64`。使用预编译 ELF 时附加 `--rights "$probe"`。

## 结果

- 原生 ARM64 Linux 通过。修复前 HVF 在 `Link::rights` 读取所有权图时中止。只修正这张图的中间镜像通过 HVF 和 WHPX，但 ARM64 KVM 暴露了上述 EFAULT。
- 最终镜像上四核 HVF、ARM64 嵌套 KVM 和 Windows Dev x86_64 WHPX 均核对退出码、空输出和四个 vCPU 的运行计数。KVM 另完成 10 次扩展压力测试，每次 4 个子进程各 1,024 轮，共 40,960 轮。扩展程序在写失败时记录返回码并以非零状态退出，不会用之后的成功覆盖失败。
- arm64 镜像检查 3,535,232 条指令，无 hypercall。x86_64 镜像检查 3,955,748 条指令，无 Linux 系统调用。
- HVF 通过原线程与 Alpine 多进程管道测试，另在 4 vCPU、1024 MiB 的桌面 Guest 复测第 407 批的并发路由、出站 DNS、HTTPS、APK 索引签名和离线切换。
- Apple 和 Linux 各通过 75 项 Unix IPC 与 io_uring 相关测试、56 项内存测试、3 项保留输入与流写入测试，以及 53 项文件及跨页等待测试。Apple 首轮文件测试有一项仍断言解除限流后总共发生 3 次读取。原 [VFS 读取窗口](common-kernel-session-mapping-delta-20261217.md)在解除限流后合并剩余两页。[修订后的测试](../../crates/trames-linux/src/direct/file_read_resource_tests.rs)分别要求解除限流时 2 次请求，保留字节限流时 3 次请求。两种路径都核对总读取 12,288 字节、仅交付前 4,096 字节、旧描述符位置和新描述符复用。Apple 仅补跑失败项，Linux 全组通过。

## 性能与未通过项

同机四核 HVF 交错运行只修正图同步的中间镜像和同时修正内存等待的镜像。每个用例分别预热一次并采样 9 次，按监视器内的运行时间取中位数，包含启动。单字节测试由一个进程在本地流式 socketpair 上循环 4,000 次，每次 write 一个栈字节再 read 并核对内容。管道和子进程来自[发行版用例](../../tests/abi/guest/arm_session_check.py)。

| 用例 | 仅图同步 | 加入内存等待 |
| --- | ---: | ---: |
| 单字节往返 | 10.628 ms | 11.741 ms |
| Alpine 管道 | 16.284 ms | 15.995 ms |
| Alpine 子进程 | 12.683 ms | 12.528 ms |

单字节往返在这组样本中慢约 10.5%。需要继续降低无竞争时创建和维护复制状态的开销，保留首次遇到等待时的原始对象、片段和字节游标。管道样本波动较大。以上没有测量 WHPX 吞吐、图形帧率或整机性能。

最终镜像在 HVF 新导入的 Debian Firefox ESR 测试卷上仍未在 34 秒内完成本地页面截图，已停止专用实例。下一步追踪浏览器各进程最后的等待对象、唤醒和退出状态。当前没有证据说明此次竞争修正解决了浏览器停顿。
