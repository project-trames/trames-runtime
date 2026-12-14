# AArch64 Guest 系统参数与资源限制

[通用内核计划](../roadmap/trames-kernel-tramix-20261213.md#guest-内核同步与互斥锁) · 2026-12-15

源码 `d7372ee8`。M6 单 vCPU 动态 AArch64 Guest 增加九个 procfs 参数。以[上一批](common-kernel-guest-arm-keys-20261215.md)相同的默认服务为基准，HVF 和嵌套 KVM 每端三轮带终端主动关机日志中，读取参数失败、提高文件上限失败和 RLIMIT_NOFILE 回退信息从各 39 条降到零。额外的服务通过 exec 后的实际读取确认 PID 1 的 nr_open 和 max_dgram_qlen 设置。

## 接口和约束

[公共文件层](../../crates/trames-kernel-files/src/sysctl.rs)复用原 Hosted 的进制识别、符号检查、溢出和已消费长度规则。Guest 的[实例策略](../../guest/aarch64/files/sysctl.rs)保存在虚拟机自己的数据段，使用 relaxed 原子值。不同的 proc 挂载视图访问同一份策略。普通归档文件与存储文件即使同名也不会成为控制节点。原生 Linux 的[访问检查](https://github.com/torvalds/linux/blob/v7.0/fs/proc/proc_sysctl.c)和[数值写入规则](https://github.com/torvalds/linux/blob/v7.0/kernel/sysctl.c)作为对照。按有效用户检查打开和实际写入，支持只读挂载、相对路径、显式偏移和向量传输。非零偏移的数值写入消耗输入但不更新。跨冷页输出由本次传输保留快照。

| /proc/sys 下的节点 | 实际作用与边界 |
| --- | --- |
| fs/nr_open | 扩展堆默认 65,536。只约束新的 RLIMIT_NOFILE 设置，降低上限保留已有描述符和既有资源限制。沿用 Runtime 的稀疏表上限 2,147,483,640，与[Linux 64 位常见位图对齐](https://github.com/torvalds/linux/blob/v7.0/fs/file.c)的取整有差异。小堆仍限制为 64。 |
| fs/file-max、fs/file-nr | 按打开文件描述对象计费，dup 和 fork 共享引用。最后一个引用释放后退还额度。新建的管道或套接字对需要两个额度。超过上限的无特权分配返回 ENFILE。file-nr 只读。 |
| kernel/threads-max、kernel/pid_max | 调度器保留槽位前检查，拒绝返回 EAGAIN。当前启动配置只允许 1–16 个任务。PID 上限为 301–4,194,304，排除上界。沿用单调任务号，耗尽时需要提高上限或重新启动实例，尚无 Linux 式回绕复用。 |
| kernel/cap_last_cap | 直接读取公共能力集的末项 40，禁止写入。 |
| kernel/keys/maxkeys、kernel/keys/root_maxkeys | 更新现有用户与 root 的密钥对象额度。仍受 Guest 实例总量限制。 |
| net/unix/max_dgram_qlen | 新建地址型 Unix 数据报套接字复制当前值，默认 10，Guest 支持 0–1,023。按[Linux 的队列比较规则](https://github.com/torvalds/linux/blob/v7.0/net/unix/af_unix.c)，队长等于参数时仍可接收一条。独立保留发送端字节预算。接收释放空间后更新可写事件，覆盖由另一发送者占满队列的情况。 |

## 验证

1. [验收程序](../../tests/abi/guest/arm_sysctl.c)在原生 AArch64 Linux 以普通用户只读对照九个节点的模式、文件系统类型、短读、偏移和拒绝访问。修改策略的测试全部在隔离的 Guest 内运行。每端三种镜像各 16 组，包含降低权限后使用继承的可写 fd、描述符 99,999、任务号边界、密钥配额、归档遮盖、只读挂载与延迟卸载、跨块读写和拒绝访问时零数据块读入。
2. 队列设为 512 时，单一发送者会先碰到自身字节预算。改用多个发送者填入 513 条消息，独立发送者再发得到 EAGAIN。检查 poll 和边缘触发 epoll，包括子进程取走一条消息后唤醒等待者。公共通道另测 513 条消息、拒绝下一条和出队后重新发送。
3. [Debian systemd 257](../../tests/abi/guest/arm_systemd.py) 每端三次常驻服务归属检查通过。默认服务、共享密钥环、参数回读三种服务各覆盖有终端和无终端主动关机，每端合计 18 次关机及 18 次重新挂卷读回。参数回读服务要求 nr_open 为 2,147,483,640 且 max_dgram_qlen 为 512。单独常驻 PID 1 诊断仍由五秒看门狗结束。该窗口及主动关机只有 bpf（280）返回 ENOSYS。仍有挂载传播、netlink、内存压力通知等缺口，未验证完整发行版启动、WHPX、Firefox 或 code-server。
4. 沿用前一批统计口径，HVF 与嵌套 KVM 各通过 1,806 次动态场景，含本批 48 次。另通过 D-Bus、Alpine、终端、管道、存储等待、静态多核、抢占、向量负例以及每端八次双核恢复与损坏检测。HVF 整数镜像首次在存储延迟场景 5 返回状态 1，当时记录两次挂起、一次完成。保留相同阈值和程序，三种镜像的存储等待组重跑通过，整数镜像场景 5 另连续复测十次通过。首次失败原因未定。
5. macOS 和 Linux 各通过公共文件层 93 项、公共网络层 35 项、Hosted VFS 参数相关 13 项，两个公共 crate 的 Clippy 与 Session 全特性检查通过。六种 AArch64 和两种 amd64 镜像通过指令审计。AArch64 栈保护页前最少余 69,784 字节，常量区最少余 6,096 字节。

## 复现

沿用[上一批构建和运行器](common-kernel-guest-arm-keys-20261215.md#复现)。动态探针使用 arm_sysctl.c 与 sysctl-probe。第一条命令可在原生 Linux 增加 `--native`，省略镜像参数，单独执行只读对照。

```sh
a=target/aarch64-unknown-none-softfloat/release
b=target/aarch64-unknown-none/release
set -- "$a/arm.ram" "$b/arm.ram" "$b/clobber/arm.ram"
python3 -B tests/abi/guest/arm_sysctl.py "$runner" "$root" target/sysctl-probe "$@"
python3 -B tests/abi/guest/arm_systemd.py --poweroff --sysctl target/sysctl-probe "$runner" "$systemd_root" "$@"
```
