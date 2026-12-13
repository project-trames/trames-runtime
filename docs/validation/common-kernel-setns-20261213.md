# 命名空间切换与真实资源共享

2026-12-13 · Runtime `9f5dd31e` · [通用内核 M3](../roadmap/trames-kernel-tramix-20261213.md#8-开发顺序)

## 事务与等待

[通用规则](../../crates/trames-kernel-files/src/credentials/namespace/transition.rs)定义了普通命名空间描述符的类型匹配、pidfd 的可选集合与处理次序，以及两条路径共用的授权检查。普通描述符允许类型为零，pidfd 必须明确指定至少一种命名空间。组合切换先检查用户命名空间，后续检查仍使用调用者原始凭据，并分别核对目标所有者与拟进入的用户命名空间。

[VFS](../../crates/trames-vfs/src/linux_namespace.rs)解析并持有目标对象。[任务事务](../../crates/trames-vfs/src/task_namespace.rs)在整组授权完成后才订阅挂载事务。等待期间保留本次选定的对象和操作进度，不持有锁守卫。恢复时不再根据描述符号码重新选目标，也不使用已经分离的工作目录上下文重复授权。挂载安装成功后才发布共享根目录和工作目录。原任务与工作线程都用同一条检查路径。

## unshare 如何判断共享

旧版用线程组是否只有调用者来限制 `CLONE_NEWPID`，并一律拒绝 `CLONE_VM`、`CLONE_SIGHAND` 和 `CLONE_THREAD`。实际需要区分三种关系。

| 请求 | 正常条件下的处理 |
|---|---|
| `CLONE_NEWPID` | 只改变调用者后续子进程使用的 PID 命名空间，保留当前 PID 和同伴的绑定 |
| `CLONE_THREAD` | 线程组无其他成员时成功 |
| `CLONE_SIGHAND` | 还需没有其他任务共享信号处理表 |
| `CLONE_VM` | 还需没有其他任务共享地址空间 |

后三个标志通过检查后从变更集合中去掉，组合中的 UTS 等真实变更仍要执行。只做检查的请求不会复制地址空间或发布新的资源绑定。用户命名空间、能力和非法标志另行检查。

[Hosted 任务所有权](../../crates/trames-session/src/space.rs)复用已有的每地址空间任务计数。在第一次共享信号处理表时增加该表的计数器。一个地址空间内可以有多个独立的信号处理表。创建真实任务才计数，保留执行器快照不增加计数。退出、失败清理或 exec 替换原地址空间时，原任务只退一次。无须检查线程组的 unshare 和 close_range 跳过成员查询。需要查询时，[组状态](../../crates/trames-kernel/src/task_control.rs)找到其他存活成员即可返回，无须分配完整成员列表。

通用策略没有宿主锁。Hosted 仍负责真实任务计数、线程组访问、挂载等待和资源发布。M4 的 Guest 执行器需要从自身的任务和资源所有权提供这些输入。

## 原生对照

在 Linux ARM64 7.0.0-44-generic 独立测试虚拟机中运行 [linux-setns.py](../../tests/abi/linux-setns.py) 和 [linux-unshare.c](../../tests/abi/linux-unshare.c)。Python 脚本以 root 运行，只切换临时子进程的命名空间。C 程序以普通用户运行，创建不同线程组、共享地址空间的同伴，并分别在同伴存活和退出后调用 unshare。

- **setns 共 22 组**。对普通挂载描述符和 pidfd，分别测试独占与共享工作目录。检查错误码、挂载和 UTS 身份变化，以及调用者和同伴的工作目录。共享时只切换挂载返回 EINVAL。通过 pidfd 同时切换挂载和 UTS 或 PID 可以成功，共享工作目录的同伴也看到目录变为根目录。两种执行路径各重放全部 22 组，结果一致。
- **unshare 共 36 组**。在 macOS 用同一批参数对照 `da6fd61a` 和 `9f5dd31e` 的 VFS。前 20 组比较错误码、命名空间变化及工作目录，后 16 组按真实共享关系输入并比较错误码。旧版共 16 组错误返回 EINVAL，其中单线程与多线程对照 5 组，跨线程组共享对照 11 组。新版 36 组全部一致。

VFS 回放直接提供共享状态。另用[原任务测试](../../crates/trames-session/src/process/tests.rs)检查从真实 fork 资源到系统调用返回值的路径，用[工作线程测试](../../crates/trames-session/src/workers/tests.rs)检查同一地址空间中的两个独立信号处理表、计数回收和 PID 子命名空间。两端各额外重复 16 轮，每轮 6 项，覆盖线程退出、已保留的能力引用、命名空间发布及策略只执行一次。

## 验证

| ARM64 宿主 | 通用文件模块 | VFS 默认 | VFS amd64 + HostFS 定向 | trames-linux 默认 / amd64 定向 | trames-kernel 定向 | Session 去重后 |
|---|---:|---:|---:|---:|---:|---:|
| Linux | 56 | 1,327 | 304 | 33 / 33 | 80 | 18 |
| macOS | 56 | 1,327 | 294 | 33 / 33 | 80 | 18 |

macOS 默认 VFS 先跑 15 项任务命名空间测试，再跑其余 1,312 项。两端各忽略两个 iOS 数据生成器，另有一项平台专用测试不同。HostFS 定向测试共用 291 项，Linux 另有 13 项，macOS 另有 3 项。amd64 指用户 ABI。

格式、执行依赖边界、Clippy 检查通过。通用内核在 `aarch64-unknown-none-softfloat` 和 `x86_64-unknown-none` 上构建通过。iOS ARM64、Android ARM64 解释器和 JIT 编译及特性选择检查通过。本批未运行硬件 Guest 内核，未测 WHPX 或应用性能。
