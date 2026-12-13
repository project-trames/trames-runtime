# 属主变更与特权撤销

2026-12-13 · Runtime `19975c40` · [通用内核 M3](../roadmap/trames-kernel-tramix-20261213.md#8-开发顺序)

## 原生对照

在 Linux ARM64 7.0.0-44-generic 上运行 [linux-chown.py](../../tests/abi/linux-chown.py)。以普通用户和 root 分别验证普通文件、FIFO、目录的 06755 和 06745 两种模式，每种省略两个 ID、只传当前 UID、只传当前 GID。沿用[上一批](common-kernel-permissions-20261213.md#下一批的基线)的 18 项探针，Trames 与 Linux 的差异由 8 项降到 0。普通文件在两个 ID 都省略时的 2 项和 FIFO 的 6 项均已修正。

脚本以 root 运行时，在自行创建的临时文件上切换有效身份。属主、组成员、6 种模式和空能力记录有无共 48 种组合，另有 6 项检查原文件组的用例。[VFS 测试](../../crates/trames-vfs/src/storage_tests.rs)在 tmpfs 上重放这些组合，并用持久化存储检查撤销后重新打开的结果。

| 场景 | 结果 |
|---|---|
| 非属主对 0755 文件调用 fchown(fd, -1, -1) | 成功，已有文件能力记录被清除 |
| 非属主对 06755 文件执行同一操作，缺少 FOWNER | EPERM，模式与原能力记录均保留 |
| 属主对 06745 文件换组到自己所属的组 | 若调用者属于原组则留下 02745，否则留下 0745。这里调用者没有 FSETID |
| 无 FSETID 的写入者对同一文件写入或截断 | 同样按原组判断非执行 SGID 是否保留 |
| 目录执行 chown | 保留目录的 SUID、SGID |

## 共享规则与对象寿命

[通用权限模块](../../crates/trames-kernel-files/src/permission.rs)接收挂载点可见的身份，分别判断能否更改 UID、GID 和能否改变模式。原属主或组无法映射时，省略对应 ID 返回 EOVERFLOW。修复缺失 ID 所需的文件系统授权不能用于替换另一个已映射 ID。[通用测试](../../crates/trames-kernel-files/src/permission/tests.rs)遍历 4,096 种模式、组成员与 FSETID 组合。普通写入只在存在非执行 SGID 且无 FSETID 时查询组。

[普通 inode 与套接字](../../crates/trames-vfs/src/credentials.rs)保留各自的事务边界。启用本地权限检查的 [FUSE 操作](../../crates/trames-vfs/src/fuse/mount/attributes.rs)在向守护进程请求移除能力前先授权，刷新属性后计算发给守护进程的模式。HostFS 仍通过保留的宿主描述符执行原生操作。

[直接写入](../../crates/trames-vfs/src/file_io.rs)将调用者的 FSETID 和组身份与可复用的打开文件描述分开。共用一个文件或稍后发布的 FD 时，使用提交者的权限。补充组按捕获时的快照共享。文件所在组随模式保存在现有元数据中，写入时才通过原挂载点换算。[挂载回归](../../crates/trames-vfs/src/mounts/idmap_tests.rs)在卸载后更改底层文件组，再通过原路径和映射路径打开的两个 FD 写入。两者各自使用正确的组视图。此改动没有新增宿主锁或协调线程。

## 验证

| ARM64 宿主 | 通用文件模块 | VFS 默认 | VFS amd64 + HostFS 定向 | trames-linux 默认定向 | trames-linux amd64 定向 | Session 去重后 |
|---|---:|---:|---:|---:|---:|---:|
| Linux | 35 | 1,318 | 576 | 224 | 232 | 42 |
| macOS | 35 | 1,318 | 566 | 224 | 232 | 42 |

VFS 默认列合并首次通过的 1,317 项和修正测试环境后通过的 1 项。最初在不支持文件能力的内存文件上准备数据，setxattr 返回 EOPNOTSUPP。改用 tmpfs 后两端均通过同一组 48 个断言场景。默认配置各忽略两项 iOS 数据生成器。HostFS 定向测试有 563 项相同，Linux 另有 13 项，macOS 另有 3 项，差异涉及原生 ACL、符号链接属性、O_PATH 和锁互操作。

[系统调用回归](../../crates/trames-linux/src/direct/namespace.rs)覆盖 fchown、普通 fchownat 和 AT_EMPTY_PATH，分别通过原对象和 worker 分派。每种配置忽略一项手工订阅开销基准。

Linux 首次运行会话测试时，`entropy_fd_controls_preserve_access_and_policy_without_owner_fallback` 有一次断言失败。两个任务的 PC 都在 0x400c，x0 均已返回预期的 -25，其中一个任务保存结果的 x19 仍为 0。原程序单项重跑 12 次、限制到一个 CPU 再跑 6 次、按原 access 组合重跑 8 次均通过，随后核对的两端 42 项会话测试名单一致。没有调整断言或调度器，首次失败的根因尚未确定。

格式、执行依赖边界、通用文件模块及 VFS、trames-linux、Session 的 Clippy 检查通过。通用内核在 `aarch64-unknown-none-softfloat` 与 `x86_64-unknown-none` 上通过无标准库构建。iOS ARM64 编译、Android ARM64 解释器与 JIT 编译及特性选择检查通过。amd64 列验证用户 ABI。本批没有运行硬件 Guest，未测量 WHPX 或 Firefox 性能。
