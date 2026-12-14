# AArch64 Guest 描述符扩容与 D-Bus 严格验收

[通用内核计划](../roadmap/trames-kernel-tramix-20261213.md#guest-内核同步与互斥锁) · 2026-12-14

## Debian D-Bus 严格验收

代码版本 `df2f1490`。M6 单 vCPU 动态入口运行 Debian 13 arm64 原版 dbus-daemon 和 dbus-send。服务启动时将 RLIMIT_NOFILE 提高到 65,536。通过抽象地址和文件系统路径分别连接，两个独立客户端先后调用 ListNames 和 NameHasOwner，校验回复、退出状态和三个子进程的回收。原生 Linux 两种地址均通过。HVF 和 Linux 嵌套 KVM 各用三种镜像跑两种地址，合计 12 次，未观测到 ENOSYS、服务警告或 Guest 异常。[测试入口](../../tests/abi/guest/arm_bus.py)已删除允许限额告警的诊断选项。

## 描述符与等待

- [资源策略](../../guest/aarch64/process/resources.rs)默认软限制为 1,024，硬限制为 65,536。旧运行器没有扩展区时仍使用 64。降低软限制后已有高编号句柄继续有效。新分配受限，F_DUPFD 和 F_DUPFD_CLOEXEC 区分非法最小值与表满，dup3 先检查同号和标志。
- [pselect6 与 ppoll](../../guest/aarch64/files/poll.rs)中，pselect6 按分配过的表容量截断 nfds，读取完整 LP64 字并忽略末字越界位。读、写、异常三组分别计数，等待恢复后重新检查输出页。ppoll 按数组长度检查软限制，保留重复项、负值忽略及 POLLNVAL。冷文件映射验证跨页输入和回写。
- [epoll](../../guest/aarch64/files/event.rs)按描述符号与打开对象联合索引。弱引用保持对象地址的唯一性，关闭后复用同一个号码不会替换尚有别名的旧监听。扫描和扩容时回收失效项，等待时按通知对象去重。交付仍需扫描监听表，未引入独立就绪队列。
- [文件表](../../crates/trames-kernel-files/src/lib.rs)增加逐项复制，保留共享打开对象、独立关闭标志及未发布预留的原有规则。Guest 复制前预估元数据开销，close_range 和 exec 逐项释放，避免为回收分配整张表大小的数组。pidfd 和 SCM_RIGHTS 安装也检查剩余空间。

## 内存与保护

[运行器](../../tests/abi/guest/arm.c)为动态镜像增加 96 MiB 匿名地址空间。EL1 只接受约定的结束地址 124 MiB，低于 GIC 起点 128 MiB。28 至 84 MiB 为按需初始化的伙伴分配池，包含管理数据。84 至 124 MiB 按 128 KiB 连续块分配大型数组，单次最多 8 MiB。管道等使用的固定块池不变。预留范围不计入磁盘镜像，实际驻留量未测。

暂停注入版曾触发链接器的栈保护检查。[镜像构建器](../../tests/abi/guest/arm.py)现在把常驻启动堆的数据区放在 0x190000 至 0x1b0000，紧随静态用户 ELF 窗口，仅 EL1 可读写，禁止执行。两个内核栈及保护页的位置、大小和链接断言保持原样。

## 验证范围

- [容量探针](../../tests/abi/guest/arm_capacity.c)在原生 Linux arm64 对照 7 组。两端各 11 组乘三种镜像，另各跑 3 次旧运行器兼容检查。覆盖 65,536 项 ppoll、填满整表后的 fork 与回收、65,532 个独立 eventfd 同时注册并逐条核对 epoll 输出。压力场景在多个监听表耗尽预算后验证 ENOMEM、父表完整性、释放后再次 fork 和句柄复用。每次压力运行记录 459,699 次 Guest 系统调用。
- 两端各通过 975 次动态场景，含上述 33 次扩容测试和上批的 942 次描述符、文件、存储、套接字、等待与 Debian 程序回归。另检查管道、进程、终端、Alpine 程序和存储等待。
- Apple 和 Linux 各通过 93 项 trames-kernel-files 测试、Clippy 及 5 项分配器测试。六个 AArch64 镜像通过指令审计与用户程序一致性检查。两端通过静态单核和双核、抢占、锁持有者暂停、计时器和内存回收验证。三种镜像共保存 24 份双核快照，原端和跨端共恢复 48 次，破坏向量状态的负例通过。amd64 验证线程与双核并行镜像构建和指令审计。
- 限额是每表的编号上限。内存池仍有总预算，多张大表或大型队列可以提前触发资源不足。动态进程和双核静态测试仍分开。此次未验证完整 systemd 引导、Windows WHPX、code-server 或 Firefox 性能。

## 复现

按[存储运行器](common-kernel-guest-arm-store-20261214.md)重建运行器和 ARM 镜像，按[Debian D-Bus](common-kernel-guest-arm-dbus-20261214.md#覆盖与复现)准备依赖并把编译循环的名称改为 `capacity bus`。在 Runtime 根目录执行以下命令。原生 Linux arm64 可同时加 `--native`，进程的描述符硬限制至少为 65,536。旧运行器兼容检查给 arm_capacity.py 加 `--legacy`。

```sh
a=target/aarch64-unknown-none-softfloat/release
b=target/aarch64-unknown-none/release
set -- "$a/arm.ram" "$b/arm.ram" "$b/clobber/arm.ram"
python3 -B tests/abi/guest/arm_capacity.py "$runner" "$root" target/capacity-probe "$@"
python3 -B tests/abi/guest/arm_bus.py "$runner" "$root" target/bus-probe "$@"
```
