# AArch64 Guest 与 Hosted 文件系统配额接口

[通用内核计划](../roadmap/trames-kernel-tramix-20261213.md#guest-内核同步与互斥锁) · 2026-12-15

代码 `eaa5dad1`。M6 接续[进程控制和匿名映射命名](common-kernel-guest-arm-prctl-20261215.md)。涉及单 vCPU 动态 AArch64 Guest、Hosted ARM64 和 AMD64 系统调用入口。

## 当前挂载支持的语义

[公共配额代码](../../crates/trames-kernel-files/src/quota.rs)处理 Linux [quotactl 与 quotactl_fd 的检查顺序](https://github.com/torvalds/linux/blob/v7.0/fs/quota/quota.c#L717)。Guest 和 Hosted 共用命令拆分、是否需要挂载写权限、设备节点和无配额操作表时的错误规则。

- 路径调用先检查低八位配额类型。空设备指针只允许 Q_SYNC。当前没有需要写回的按 ID 计费记录，三种有效类型的全局同步都直接完成。指定设备时跟随符号链接。按 [lookup_bdev](https://github.com/torvalds/linux/blob/v7.0/block/bdev.c#L1140) 的顺序区分普通文件、nodev 挂载和未挂载的块设备。不会根据来宾设备号打开宿主设备。
- Q_QUOTAON 先处理配额文件，再选择块设备。前者的失败不覆盖设备错误。Guest 预先处理冷页和目录查询。Hosted 使用原命名空间解析器并在 FUSE 等待间保留首个操作数的结果。测试覆盖先失败后成功、已有 inode 引用再遇到路径错误，以及第二个用户指针不可读。
- 描述符调用先取得原始打开文件，接受 O_PATH，再检查配额类型。Q_GETQUOTA 与 Q_GETNEXTQUOTA 等命令需要可写挂载，遇到只读挂载先返回 EROFS。通用和 XFS 命令的只读例外按 Linux 的命令表判断。挂载标志跟随已接受的打开文件，关闭、复用编号和卸载后仍检查原挂载。
- 本批覆盖现有虚拟文件系统的配额接口。它们均未启用 Linux 的按用户、组或项目配额操作表。Linux 在这种情况下先返回 ENOSYS，不会接着检查权限或读取数据缓冲区。此行为与原生 procfs 及未启用配额的 tmpfs 对照一致。现有挂载的总容量和 inode 数量限制继续生效。[启用配额的 tmpfs](https://github.com/torvalds/linux/blob/v7.0/mm/shmem.c#L4790) 所需的独立 ID 记账、软硬限制和宽限期尚未实现。此结果不代表 ext4 或 XFS 配额管理可用。

## 验证

- [arm_quota.c](../../tests/abi/guest/arm_quota.c) 和 [arm_quota.py](../../tests/abi/guest/arm_quota.py) 在 ARM64 Linux 7.0.0-44-generic 运行 4 组，HVF 和嵌套 KVM 的 softfloat、SIMD、clobber 各运行 7 组，共 46 组。包括普通和 XFS 命令、非法类型、无效 FD、O_PATH、管道、eventfd、只读重挂载、延迟卸载、归档和持久卷。冷启动探针从文件映射的偏移 8192、0 依次取回两个块，设备名跨页。仅在确实收到无配额操作表返回值的用例中要求出现 ENOSYS 443。
- ARM 六种镜像通过指令和布局检查，AMD64 整数和 SSE 镜像通过构建及指令检查。AMD64 路径调用号 179 转入通用 60，描述符调用号 443 保留。未启动 AMD64 硬件虚拟机。
- 两端均通过 statfs 持久卷及故障测试、两组进程族、映射、procfs、sysinfo、凭据、Debian、进程、seccomp、间隔定时器、静态 ELF、memfd、Firefox 版本与帮助测试。
- Apple 和 ARM64 Linux 各通过 525 项相关测试，包含 kernel-files 11 项、linux 16 项、vfs 498 项。kernel-conformance 的命名空间测试新增四个配额调用，分别由 4 CPU 配 4 个执行槽、12 CPU 配 12 个执行槽、4 CPU 配 1 个执行槽运行，均在原执行组内完成。

## 同机工作台

Firefox 153.5.1 ESR 与 code-server 4.141.0 在同一 Guest 内运行。每种配置取一次完成全流程的记录，单位为浏览器会话建立后的累计秒数。

| 宿主 | 镜像 | 工作台 | 保存 | 终端 | 监听 | shell 退出 |
| --- | --- | ---: | ---: | ---: | ---: | ---: |
| HVF | softfloat | 3.931 | 6.466 | 8.502 | 8.898 | 9.278 |
| HVF | SIMD | 3.658 | 6.108 | 8.072 | 8.475 | 8.834 |
| HVF | clobber | 3.617 | 6.411 | 8.673 | 8.993 | 9.342 |
| 嵌套 KVM | softfloat | 6.985 | 19.016 | 46.792 | 47.491 | 47.877 |
| 嵌套 KVM | SIMD | 6.769 | 17.553 | 26.027 | 26.75 | 27.164 |
| 嵌套 KVM | clobber | 6.573 | 17.364 | 27.201 | 27.587 | 27.925 |

HVF 三组首轮均通过。嵌套 KVM 的 softfloat 前两次在关闭命令面板后等待工作区信任提示超过 25 秒，第一次超时快照已出现按钮，第二次没有。两次测试都与编译有重叠。编译结束后，在相同期限和断言下分开运行三种镜像，均通过。softfloat 从关闭面板到检测到提示仍用了 24.012 秒。延迟原因和稳定性尚待排查，不能由这几次运行确定编译负载的影响。

六次完成的会话均验证文件编辑、终端输出和文件监听。冷启动复核保存内容、两份数据库和 95 个扩展。每次仍有一条强制清理套接字警告。工作台不再放行 ENOSYS 60，日志只记录 ENOSYS 425（io_uring_setup）。本次没有测 Windows WHPX、可见窗口帧率或图片加载速率。
