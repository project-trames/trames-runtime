# 通用内核管道页额度

[通用内核计划](../roadmap/trames-kernel-tramix-20261213.md#guest-内核同步与互斥锁) · 2026-12-15

M6 实现 `51aa1d13`，接续[分包管道和 FIFO](common-kernel-pipe-packets-20261215.md)。

## 计费和生命周期

- [通用管道层](../../crates/trames-kernel-files/src/pipe/quota.rs)按每个实例内的真实 UID 记录管道容量占用的页数。空管道也计入容量。UID 目录按需建立并清理失效弱引用，后续调整和释放直接更新原账户的原子计数。Hosted 只在查找账户和访问配置时使用目录锁，ARM Guest 通过本地 Files 持有目录。
- 在 `/proc/sys/fs` 提供 `pipe-max-size`、`pipe-user-pages-soft` 和 `pipe-user-pages-hard`。默认单管道上限 1 MiB、软额度 16384 页、硬额度 0 表示关闭。普通创建默认 16 页，受单管道上限约束。超过软额度后按 2 页重算，再判断硬额度。能力检查区分 `CAP_SYS_ADMIN` 和 `CAP_SYS_RESOURCE`，前者可越过用户额度，只有后者可越过单管道上限。对照 [Linux 分配逻辑](https://github.com/torvalds/linux/blob/v7.0/fs/pipe.c#L725-L795)和 [sysctl](https://github.com/torvalds/linux/blob/v7.0/fs/pipe.c#L1393-L1439)。
- [匿名管道](https://github.com/torvalds/linux/blob/v7.0/fs/pipe.c#L866-L875)超硬额度返回 `ENFILE`，[FIFO 首次打开](https://github.com/torvalds/linux/blob/v7.0/fs/pipe.c#L1050-L1076)返回 `ENOMEM`。FIFO 的后续打开共用首次打开者的额度。最后一个端点关闭后返还，保留 inode 不占用管道容量。创建时描述符不足、输出地址错误和取消都会退还预扣。
- [调整容量](https://github.com/torvalds/linux/blob/v7.0/fs/pipe.c#L1279-L1321)使用调用者权限，差额计入原账户。扩容超过额度返回 `EPERM`，缩容容不下已用及预留槽位返回 `EBUSY`，失败保持原容量。复制描述符、fork 和 Hosted io_uring 固定文件转交都延续原账户。
- 项目适配约定是宿主桥接导入的管道由连接的 Linux 对端 UID 承担容量，导入时不授予 Guest 特权豁免。

## 验证

- [ARM64 原始系统调用探针](../../tests/abi/guest/arm_sysctl.c)用 `--native --pipe-pressure` 对照 Linux 默认配置，覆盖软额度降容、拒绝增长、缩小后恢复和关闭释放。原生对照不修改宿主 sysctl。自定义硬额度、特权、跨 UID、错误回滚、分包缩容、FIFO、别名和 fork 在 Guest 独立配置上验证。
- HVF 和 ARM64 KVM 各跑无 SIMD、SIMD、主动破坏 SIMD 寄存器三种 Guest 镜像。每个后端各通过 57 项 sysctl、57 项匿名管道和 shell 流水线、111 项 FIFO 场景。Linux 原生对照 3 项 sysctl 和压力、17 项管道及流水线、15 项 FIFO。
- [Hosted 两项额度测试](../../crates/trames-vfs/src/pipe.rs)连续 50 轮通过。硬额度 128 页，24 线程并发创建恰好 8 条成功。提高至 160 页，8 条管道同时申请从 16 页增至 32 页，恰好 2 条成功。另覆盖独立实例、固定文件转交和失败回滚。
- Apple、Linux 各通过 453 项定向测试，各忽略 3 项手动测量。通用文件层 112 项通过，进程和调度 59 项通过。Hosted 解释器及 Mac HVF 均通过 1 核和 4 核 io_uring 探针，Mac HVF 的 5 项 Hosted 测试通过。
- AArch64、amd64 无标准库链接和指令检查通过，六种 ARM Guest 镜像布局和 Linux 宿主 amd64 ABI 构建检查通过。

## 边界

本批没有开放 Guest io_uring 的 425、426、427。通知管道和密钥通知仍待实现，`O_NOTIFICATION_PIPE` 沿用未启用 watch queue 时的 `ENOPKG`。未在 WHPX 上测量桌面帧率。
