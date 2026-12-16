# inotify 监视登记、队列与用户配额

[通用内核计划](../roadmap/trames-kernel-tramix-20261213.md#guest-内核同步与互斥锁) · 2026-12-16

代码提交 `6552c10d`，第 361 批。

## 实现

- 通用 VFS 的每个实例按源身份和监视编号双向索引，登记、掩码变更、投递、一次性撤销和排队在同一个版本中完成。Hosted 原地更新，Guest 使用按路径复制的有序树，已排队记录按块共享。每个目录项的名称和父节点一起替换。分配、配额操作、主机后端调用、通知和释放旧对象都在 Guest 短锁外执行。
- 监视项跟随创建实例时的有效 UID 和用户命名空间祖先链。传递 fd、dup 和 fork 后仍用原账户。现有监视的掩码更新不占新额度。主动删除、单次触发、文件消失、原生后端撤销及最后一次关闭会归还额度。延迟的通知通过原登记对象核对身份，不能投递到循环使用的编号上。
- `/proc/sys/fs/inotify` 的 max_user_instances 和 max_user_watches 关联初始用户命名空间的对应账户，`/proc/sys/user` 的 max_inotify_instances 和 max_inotify_watches 作用于打开时的用户命名空间。max_queued_events 在创建实例时取值，默认 16384。实例默认上限 128。监视额度按低端内存的 1% 计算，范围为 8192 至 1048576，内存信息尚未提供时使用上界。管理员先行设置的值不会被后续运行时快照重置。计算采用本地 Linux 7.0.0-44-generic ARM64 的 BTF 类型大小，inotify_inode_mark 为 80 字节，inode 为 608 字节。其他原生内核配置的类型大小可能不同。参考 [Linux inotify](https://github.com/torvalds/linux/blob/master/fs/notify/inotify/inotify_user.c) 和 [用户命名空间计数](https://github.com/torvalds/linux/blob/master/kernel/ucount.c)。
- 删除 ARM64 引导实例自己的递增编号。共用队列从 1 至 INT_MAX 循环查找空闲编号，编号空间与账户配额分离。原来的 MAX_WATCHES 常量已移除，外部 Rust 调用者需从相应账户取额度。

## 验证

- macOS 178 项、ARM64 Linux 179 项定向测试通过。包括 8200 个同时有效的监视、额度耗尽及重新分配、跨用户别名、祖先回滚、sysctl 别名、队列上限快照、循环编号、并发回调重新登记、跨目录重命名、原生目录变化和 io_uring。Windows x86_64 MSVC 的 trames-vfs 和 trames-linux 交叉检查及工程边界检查通过。
- 无标准库探针直接链接生产索引和配额代码，保留旧版本验证单次投递、回收和重新登记。ARM64 Linux 返回 arm-probe-result=0，Windows Dev WSL2 返回 x86-link-ok。分别检查 523643 和 537714 条指令，只有测试出口进入 Linux。
- 按[引导验证流程](common-kernel-guest-arm-inotify-20261214.md)重建 ARM64 整数、SIMD 和主动覆盖向量寄存器三种镜像。HVF 与嵌套 KVM 各通过 21 × 3 次运行，原生 Linux 通过 16 组对照。
- 两架构无标准库 VFS 均从 61 个文件 114 条编译错误降至 59 个文件 108 条。消除 inotify.rs 与 inotify/queue.rs 的 6 处直接 std 依赖。

## 范围

完整无标准库 VFS 尚未编通。ARM64 运行覆盖共用队列与编号分配，单 vCPU 引导文件系统仍用自身的挂载和 inode 路由以及启动内存预留检查。尚未通过完整 Guest 系统调用入口验证通用 VFS 索引、用户配额和 sysctl，也未验证多 vCPU 竞争或 WHPX 应用。
