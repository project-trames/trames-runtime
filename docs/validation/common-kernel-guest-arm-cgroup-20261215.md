# AArch64 Guest cgroup2 与 Debian PID 1 服务验收

[通用内核计划](../roadmap/trames-kernel-tramix-20261213.md#guest-内核同步与互斥锁) · 2026-12-15

## PID 1 结果

[上一批](common-kernel-guest-arm-layout-20261215.md)的 Debian systemd 257.13 因 cgroup2 不可用而回退到 v1，挂载失败后主动冻结。现在原版 systemd 在 AArch64 Guest 内识别统一层级，创建 system.slice 和 trames.service，通过 CLONE_INTO_CGROUP 放置子进程。原版 systemd-executor 先启动 /bin/dash，服务读取 /proc/self/cgroup 并要求内容为 `0::/system.slice/trames.service`，随后 exec /bin/true。PID 1 回收子进程，记录 `status=0/SUCCESS`、`result=done` 和启动完成。

HVF 与 Linux 嵌套 KVM 在整型、SIMD 和向量破坏检查镜像上分别通过三次。把服务预期的组名改成 wrong.service 后，两端整型镜像都得到退出码 1，任务结果为 failed，[验收器](../../tests/abi/guest/arm_systemd.py)拒绝该输出。

这是一次单 vCPU 动态引导和 oneshot 生命周期验收。PID 1 在服务完成后继续运行，五秒后由测试运行器结束虚拟机。验收要求进程退出状态、启动任务完成和启动结束日志按顺序出现，也检查系统冻结或任务失败。没有验证完整 Debian 默认目标、长期驻留、关机或重启。

## 发生了哪些变化

- [公共规则](../../crates/trames-kernel-files/src/cgroup.rs)与 Hosted 共享组数、深度、pids 文件模式及限额解析。[Guest 层级](../../guest/common/cgroup.rs)由引导命名空间持有。传统与描述符挂载、绑定和重新挂载复用任务归属。打开控制文件保留原对象及其代次。删除组、关闭再开启控制器后，原描述符不能改动新对象。
- [任务创建](../../guest/aarch64/schedule/family.rs)在预留任务槽前检查目标组及其祖先的 pids.max。创建后记录进程和线程，退出时移除。普通 fork 继承归属，写 cgroup.procs 迁移整个进程，exec 保留归属。提供当前数、峰值、限额命中数、控制器开关及子树人口查询。控制文件使用现有读写续体处理冷页和分散缓冲区。
- 测试根目录补入发行版提供的 systemd-executor。临时跟踪曾观察到执行 /proc/self/fd/8 返回 ENOENT。[映像加载](../../guest/common/exec.rs)现在沿用普通文件查找的描述符跳转，在 close-on-exec 前按已打开的 inode 检查执行权限。clone3 的进程路径支持清除信号处理器，保留忽略处置。
- 执行器随后以 205/LIMITS 退出。诊断确认设置 8 MiB 的 RLIMIT_MEMLOCK 时返回 EOPNOTSUPP。[资源策略](../../guest/aarch64/process/resources.rs)通过通用策略保存 CORE 与 MEMLOCK 的软硬限制，支持继承和权限检查。当前没有核心转储或锁页授权能力，调整上限不会启用这些功能。
- 首次回归在 disk-offsets 场景暴露了异步创建文件时提前读取预留节点的问题。现在控制文件识别先排除提供方的编号区间，创建完成前不会查询该节点。临时诊断代码没有进入正式镜像。

## 验证与范围

- [12 个场景](../../tests/abi/guest/arm_cgroup.c)涵盖只读挂载、描述符、归属、继承、层级限额、删除和代次、别名、定向创建、向量读写、描述符执行、资源与信号继承、线程计数和迁移。每端通过 36 次，未提交存储请求，最大内核栈用量 17,104 字节。原生 AArch64 Linux 对照只跑两个只读挂载场景，使用临时目录和私有挂载命名空间，没有改动宿主的组或限额。
- 按上批口径，每端通过 1,446 次动态场景，含 24 次 systemd 离线测试，PID 1 服务另计。D-Bus、终端、管道、进程、Alpine 和等待回归通过。两端通过静态多核、时钟、抢占、压力、持锁暂停、向量负例，各恢复 8 次双核快照并识别损坏。六种 AArch64 和两种 amd64 镜像通过指令审计。AArch64 最小保护页间距 40,952 字节，常量区最少余 10,048 字节。
- macOS 与 Linux 各通过 trames-kernel-files 104 项、trames-vfs 的 cgroup 相关测试 39 项。通用文件层 Clippy 和 trames-linux 全特性构建检查通过。
- 仅实现初始命名空间中的域层级和 pids 控制器。最多 128 组、深度 32，动态任务槽另有限制。没有支持子命名空间委派、跨域线程迁移、冻结、控制文件变更通知、完整 /proc/PID、CPU、内存或 I/O 控制器。没有切换产品默认后端，也未测 WHPX 或 Firefox。
- 原有非终端 `--pid1` 仍是诊断模式，观察五秒后报告超时。两端均记录 ENOSYS 编号 5、9、13、14、88、142、179、219、264、279、280。服务完成不代表这些调用已接入。后续按接口族补齐扩展属性等能力，并验证更复杂的服务。

## 复现

按[前批探针说明](common-kernel-guest-arm-tmpfs-20261214.md#复现)构建 cgroup 探针。systemd 根目录需包含 Debian arm64 的 systemd、systemd-executor、工具和配套库。运行器需支持带临时磁盘的控制台。

```sh
a=target/aarch64-unknown-none-softfloat/release
b=target/aarch64-unknown-none/release
python3 -B tests/abi/guest/arm_cgroup.py "$runner" "$root" target/cgroup-probe \
    "$a/arm.ram" "$b/arm.ram" "$b/clobber/arm.ram"
python3 -B tests/abi/guest/arm_systemd.py --service "$runner" "$systemd_root" \
    "$a/arm.ram" "$b/arm.ram" "$b/clobber/arm.ram"
```
