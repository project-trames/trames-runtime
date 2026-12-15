# AArch64 Guest 进程目录与 systemd 在线服务管理

[通用内核计划](../roadmap/trames-kernel-tramix-20261213.md#guest-内核同步与互斥锁) · 2026-12-15

代码 `348ff8e1`。M6 接续[关机与持久化](common-kernel-guest-arm-power-20261215.md)和[写时复制及终端重连](common-kernel-guest-arm-cow-20261215.md)。本批沿用单 vCPU 动态 AArch64 Guest、Debian 13 的 systemd 257.13 和配套发行版程序，没有新增系统调用号。

## PID 1 的两种现象

早期 `--pid1` 启动一个没有退出动作的 oneshot。HVF 和嵌套 KVM 上的无终端诊断仍在五秒被结束，均记录 ENOSYS 280。HVF 用原服务和 `--pid1-console` 观察到 true 正常退出，作业返回 done，系统报告启动完成，之后才出现控制台看门狗。常驻管理器可以在启动后等待事件，单独的超时不能判定启动失败，同样也无法证明它仍可响应请求。

增加常驻的 Type=simple 客户端后能复现另一个问题。改动前，PID 1 无法确认 PID 3 是自己的子进程，随即发出 SIGKILL，客户端没有机会执行管理命令。改动后，PID 1 可以识别子进程，客户端经管理器私有 D-Bus 连接执行完整的控制流程。随后发现 `daemon-reload` 被拒绝，日志显示 /run/systemd 只剩 7.4 MiB，低于 systemd 所需的 16 MiB 余量。修正百分比配额后按原版策略通过检查。

## 进程与挂载

- [进程目录](../../guest/common/proc_tasks.rs)同时服务内建 procfs 和显式挂载。按 PID 直接查找、遍历、相对路径打开和读取 comm、stat、status、cgroup。进程退出后保留僵尸身份至回收。旧描述符保留目录记录，不能访问后续复用同一执行槽的进程。通过旧目录再次打开文件返回 ESRCH，重新按已消失的原路径打开返回 ENOENT。目录记录上限为 813，包含仍被旧描述符等引用的历史记录，耗尽时 fork 返回 EAGAIN。
- [调度器](../../guest/aarch64/schedule/family.rs)提供父进程、进程组、会话、开始时间、线程数、状态和退出结果。仅在读取时汇总映射大小和驻留页，vfork 选择借用的地址空间。stat 的长度为 52 个字段，尚无单进程 CPU 时间和缺页计数，未收集字段填零。status 只实现部分字段。RSS 统计固定用户栈及驻留的非零页映射，共享帧按映射计入，区别于全局 sysinfo 按物理帧去重。未实现完整的每线程目录或任意 PID 的 fd 视图。
- [tmpfs 配额](../../guest/common/mounts.rs)的百分比与默认上限改用 Guest 的 MemTotal，先前使用小块内核元数据池。配额是逻辑上限，剩余物理分配能力仍可能更早耗尽。传统 remount 复用重配置流程，先检查活跃写入和现有用量再修改，绑定挂载仅改视图。覆盖 20% 初始配额、25% 重配、缩小失败、绑定重挂和保留显式大小。
- [原生对照](../../tests/abi/guest/arm_procfs.c)在 ARM64 Linux 检查名称转义、身份、目录枚举、继承描述符、僵尸和回收后 16 次子进程复用。另在隔离 Guest 检查显式挂载、延迟卸载后的引用、64 MiB 映射及 256 KiB 写入前后 VmSize 和 VmRSS 的变化。

## 管理器验收

[验收脚本](../../tests/abi/guest/arm_systemd.py)先完成 trames.service。客户端启动后等待 100 ms，核对自身 cgroup 和管理器状态。通过发行版 systemctl 启动、重载、重启、停止 demo.service，验证故意失败的单元返回 exit-code，执行 reset-failed 后复查 inactive。运行时在 /run/systemd/system 新建 Type=notify 服务，重载管理器并启动它，读取 StatusText、复查 active，再停止。客户端成功退出后由 PID 1 主动关机。每次从同一临时盘另起实例，逐字节核对 cgroup 与 start、reload、stop、start、stop、fresh、done 的执行记录。

| 后端 | 内核 | 无终端关机及读回 | 有终端关机及读回 | 最大内核栈字节 | 有终端单元变更广播连接重置次数 |
| --- | --- | --- | --- | ---: | ---: |
| HVF | 整数 | 通过 | 通过 | 33,088 | 0 |
| HVF | SIMD | 通过 | 通过 | 37,824 | 0 |
| HVF | SIMD 覆盖检查 | 通过 | 通过 | 37,824 | 0 |
| 嵌套 KVM | 整数 | 通过 | 通过 | 33,088 | 7 |
| 嵌套 KVM | SIMD | 通过 | 通过 | 37,824 | 7 |
| 嵌套 KVM | SIMD 覆盖检查 | 通过 | 通过 | 37,824 | 7 |

六次有终端运行还检查方法调用、各作业最终结果和同一 systemd-notify 进程的 READY、STATUS 及 barrier 通知。初次 KVM 验收把发送变更信号失败也当作单元执行失败。现在按顺序检查具体作业及持久化结果，另计广播错误。重置原因尚未确定，未验证持久订阅者能收到所有变更。管理器用例记录 ENOSYS 167、220、280，临时跟踪在此前的控制流程观察到 prctl 操作 30，不能由此断定所有回退来源。原有主动关机用例仍只允许 280。

沿用上批运行器构建与 Debian 根目录，包括 /usr/bin/systemd-notify、sleep、cat 和 false。以下命令仅在隔离 Guest 内启动系统管理器。原生比较仅运行进程身份和生命周期探针。

```sh
python3 -B tests/abi/guest/arm_systemd.py --manager "$runner" "$debian" "$image"
python3 -B tests/abi/guest/arm_procfs.py "$runner" "$debian" "$procfs_probe" "$image"
```

## 回归

- 两端各核对 1,941 条常规结果，另验定时器、调度、快照、向量破坏负例、TCP、Unix、SQLite、Node、node-pty、文件监视、服务和关机。Apple 与 Linux 各通过 trames-execution 库测试 36 项。六份 ARM 镜像完成指令与布局检查，数据区最小余量 10,320 字节。
- 嵌套 KVM 曾有一次终端已可操作、重连检查却找不到扩展宿主连接记录。测试运行器现在仅在显式重连模式下，利用已有设备退出检查受限的日志前缀，确认扩展宿主已报告重连宽限期后再断开。两端各三种镜像均在断开八条连接后确认了原有管理及扩展会话、shell PID、变量、编辑结果与冷启动读回。重新链接后的转发压力测试通过，主动取消仍可见 SIGPIPE。工作台仍记录 ENOSYS 165、425。
- 本批没有启动完整 Debian 默认目标或完整停服卸载流程。Firefox 继续运行在 macOS 宿主。未覆盖多 vCPU 动态进程管理、Guest 内浏览器或 Windows WHPX。
