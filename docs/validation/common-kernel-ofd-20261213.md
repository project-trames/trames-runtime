# 共享文件偏移与状态标志

2026-12-13 · Runtime `fdc7228e` · [通用内核 M3](../roadmap/trames-kernel-tramix-20261213.md#8-开发顺序)

## 同一个打开文件描述的并发规则

`dup` 和 `fork` 得到的描述符共享打开文件描述（OFD）。独立打开同一 inode 各有自己的偏移和状态。FD_CLOEXEC 仍属于描述符槽位。

- [偏移状态](../../crates/trames-kernel-files/src/position.rs)在同一 OFD 上只允许一个等待完成的隐式偏移操作。预留返回起点，提交传入实际终点，取消保留已提交值。普通文件支持通用 SEEK_DATA 和 SEEK_HOLE，虚拟设备只支持基本定位，进程内存地址允许无符号回绕。定位失败不改变偏移。
- [状态位](../../crates/trames-kernel-files/src/status.rs)使用 Runtime 已转换的 Linux 标志。F_SETFL 保留打开时的访问权限，FIONBIO 只切换非阻塞位，O_SYNC 与 RWF_SYNC 任一要求完整同步就不能降级为数据同步。单个标志字使用 Relaxed 原子操作，不借它发布文件内容和异步通知列表。
- [Hosted 的偏移适配](../../crates/trames-vfs/src/file_data.rs)保留每个 OFD 原有的锁和就绪通知。等待期间操作持有原文件及进度，释放执行槽时没有偏移锁守卫。完成时更新偏移、清除占用、发布快照，解锁后再通知。[普通读回复](../../crates/trames-vfs/src/read_reply.rs)按用户实际复制成功的前缀更新，提交和释放合在一次加锁里。同步写在同步成功后发布终点，失败就撤销候选偏移。
- [状态控制](../../crates/trames-vfs/src/fd_status.rs)保留凭据、挂载身份映射和异步通知资源。仅持有标志的调用方先取得状态对象再释放表锁，随后才能等待 OFD 的更新锁。普通状态查询没有新增锁。

## 回归

| 用例 | 修改前实测 | 修正和检查 |
|---|---|---|
| [异步磁盘读与 dup](../../crates/trames-vfs/src/storage_tests.rs) | 第一个读还在等待，第二个读也从相同位置获准提交作业 | 第二个隐式读暂缓。显式读仍能取得 `cd`。取消第一个读后从原点读到 `ab`，共享偏移到 2 |
| [VFS 的 F_SETFL](../../crates/trames-vfs/src/fd_status.rs) | O_PATH 描述符设置非阻塞返回成功 | 返回 EBADF。普通文件忽略没有通知来源的 O_ASYNC，保留同次请求的 O_NONBLOCK |

另一个风险来自代码检查。[原 VFS 入口](../../crates/trames-vfs/src/file_ops.rs)在权限检查和设置标志之间重新查询编号，如果另一个任务替换了该 FD，两个操作可能指向不同 OFD。现在仅解析一次，随后调用已经过编号复用测试的 DescriptorControl。没有单独复现旧入口的并发交错。

## 验证

| ARM64 宿主 | 独立通用文件模块 | VFS 默认 | VFS amd64 定向 | Session 去重后 |
|---|---:|---:|---:|---:|
| macOS | 12 | 1,298 | 485 | 16 |
| Linux | 12 | 1,298 | 486 | 16 |

逐项比较通过名单。VFS 默认配置各有一项平台专属用例，Linux 检查关闭 inode 后的宿主 FD，macOS 检查原生时钟通知。amd64 定向范围包含前者。默认配置和定向配置分别跳过两个和一个默认忽略的 iOS 数据生成器。Session 两端名单一致，覆盖 FIONBIO、文件控制、共享表、进程内存页等待、文件替换和管道背压。

格式、通用文件模块与 VFS 和 Session 的 Clippy、执行依赖边界、`aarch64-unknown-none-softfloat` 和 `x86_64-unknown-none` 库构建通过。iOS ARM64 编译检查通过，Android ARM64 的 JIT 和解释器编译检查与特性检查通过。

amd64 列在 ARM64 宿主上验证用户 ABI。Guest 原生锁、调度器、硬件唤醒和外部资源适配仍需后续接入。本批没有启动 Guest 内核或测量 WHPX 和 Firefox 性能。
