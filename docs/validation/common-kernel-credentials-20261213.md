# 任务凭据、文件能力与 exec

2026-12-13 · Runtime `11da0e78` · [通用内核 M3](../roadmap/trames-kernel-tramix-20261213.md#8-开发顺序)

## 归属和同步

[任务身份](../../crates/trames-kernel-files/src/credentials.rs)、[能力集合](../../crates/trames-kernel-files/src/credentials/capabilities.rs)、[文件能力记录](../../crates/trames-kernel-files/src/credentials/file_caps.rs)和[凭据系统调用](../../crates/trames-kernel-files/src/credentials/calls.rs)由独立的 `no_std` 模块实现。它随现有文件模块一起构建，通用内核通过 `trames_kernel::credentials` 导出同一份实现。

- 任务持有 UID、GID、补充组和能力集合。查询直接读取。变更只在临时身份上处理，成功后更新当前任务。失败的 capset 和跨不可读页的 setgroups 都保留原凭据。身份敏感的变更同时清除原地址空间的可转储标志。
- 同一任务的已有视图通过一个单向原子位观察 `no_new_privs`。进入新用户命名空间就地重置能力集合并沿用该位，创建子任务时另取独立副本。身份比较对同一原子位直接判断引用相同，避免两次读取之间的同步更新造成误判。
- 可执行文件仍被固定时，VFS 先换算挂载身份。内核接受模式、UID、GID、nosuid 和适用的文件能力，并检查边界集。每次提交从原凭据重新计算，纳入晚到的 TSYNC、跟踪和外部共享文件系统状态。解释器可读性和转储命名空间仍由 VFS 提供。
- 命名空间映射失败时，只允许向应用显示溢出 ID。即使显示值设置为 0，也不能据此授予 root 权限。文件能力 V2 使用所在命名空间的根，V3 显式携带根 ID。FUSE 返回的记录与存储中的记录共用解码。

[系统调用适配](../../crates/trames-linux/src/credentials.rs)借用本次调用的用户内存、远端任务查询和地址空间标志。成功变更后更新打开文件身份。[Hosted VFS](../../crates/trames-vfs/src/credentials.rs)继续保管 Landlock、任务快照和 pidfd 资源。通用凭据代码没有增加宿主互斥锁、线程或消息往返。Hosted 的发布锁、用户命名空间映射和 setgroups 策略仍待迁移。

## Linux 对照

在 Linux ARM64 7.0.0-44-generic 测试虚拟机中，以 root 运行 [linux-credentials.py](../../tests/abi/linux-credentials.py)。每个用例只修改新建子进程的身份。对照迁移前后的 Hosted VFS，两个版本各 334 项与原生结果逐项一致。

| 场景 | 对照内容 | 一致项 |
|---|---|---:|
| 无特权 UID 和 GID 转换 | 初始真实、有效、保存和文件身份为 1101、1102、1103、1103。对单参数、双参数、三参数和文件身份调用组合省略值、三个已有值及 1104 | 320 / 320 |
| root 的文件身份已切换为 65534 | 比较同值设置、分别省略各 ID 和直接恢复文件身份后的 FSUID、FSGID 及有效能力变化 | 14 / 14 |

值得保留的差异有两处。所有参数都省略时，`setreuid` 恢复为有效 UID，`setresuid` 保留原文件 UID。root 通过普通 UID 调用把文件 UID 恢复为 0 后，先前移除的文件能力位仍然缺失。通过 `setfsuid(0)` 恢复时才重新得到这些位。

[通用凭据回归](../../crates/trames-kernel-files/tests/credentials.rs)通过系统调用入口重放 320 项。两组原生记录去掉 UID/GID 选择列后完全一致，因此只保存[一份输入和预期结果](../../crates/trames-kernel-files/tests/linux-ids.txt)。每行依次为调用种类（单 ID、re、res、fs 对应 0 到 3）、实参、返回值或负 errno，以及最终四种 ID。14 项特权场景另用表驱动断言。执行 `cargo test --locked -p trames-kernel-files --tests` 即可重放，无需 root。

## 验证

| ARM64 宿主 | 通用文件模块及凭据 | VFS 默认 | VFS amd64 + HostFS 定向 | trames-linux 默认定向 | trames-linux amd64 定向 | Session 去重后 |
|---|---:|---:|---:|---:|---:|---:|
| Linux | 42 | 1,318 | 525 | 57 | 57 | 68 |
| macOS | 42 | 1,318 | 515 | 57 | 57 | 68 |

两端的通用模块、两组系统调用和会话测试分别核对了通过名单。会话覆盖准备 exec 后才发生的权限同步、线程同步冲突、命名空间变更和凭据系统调用的 seccomp 检查。默认 VFS 各忽略两个 iOS 数据生成器。带 HostFS 的定向测试有 512 项相同，Linux 另有 13 项，macOS 另有 3 项，涉及原生 ACL、符号链接属性、O_PATH 和锁互操作。

格式、执行依赖边界、通用文件模块、VFS、trames-linux 与 Session 的 Clippy 检查通过。通用内核通过 `aarch64-unknown-none-softfloat`、`x86_64-unknown-none` 无标准库构建。iOS ARM64 编译检查通过，Android ARM64 的解释器与 JIT 构建检查通过，Android 特性选择符合预期。表中 amd64 指用户 ABI，未在硬件 Guest 上运行。本批没有测量 Windows、WHPX 或 Firefox 的性能。
