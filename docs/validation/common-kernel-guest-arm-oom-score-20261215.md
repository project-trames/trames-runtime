# AArch64 Guest 进程 OOM 评分与 Debian D-Bus 服务

[通用内核计划](../roadmap/trames-kernel-tramix-20261213.md#guest-内核同步与互斥锁) · 2026-12-15

## 结果

Runtime `430c1a76`。M6 单 vCPU 动态 Guest 的 Debian 13 默认目标测试现在要求软件包原有的 dbus.service 处于 active。HVF 和嵌套 KVM 共 12 次启动、关机、重开卷读回通过。6 份控制台日志均确认 D-Bus 的 READY=1、启动作业完成、STOPPING=1、退出码 0 和停止作业完成。

上一批中 dbus 和 journald 均在 206/OOM_ADJUST 退出。本批六份日志均未再出现该错误。失败启动单元由 10 个降至 9 个。journald 现在与三个 tmpfiles 单元同样停在 243/CREDENTIALS。其余为 journal-flush、logind、random-seed、ldconfig 和 initctl.socket。启动仍降级，未验证图形登录或桌面。

## 实现

- 将 Hosted 已用的 OOM 数值解析、特权下限、评分和 fork 快照放入 trames-kernel-files。调整值和最低允许值保存在同一个 32 位原子量中。非特权写入按当前下限检查，特权写入同时更新两者。
- Guest 在内置与单独挂载的 procfs 上提供 /proc/self 和数字 PID 下的 oom_score、oom_score_adj。线程按 tgid 访问进程记录。fork 复制，exec 保留。已有描述符仍指向打开时的目标，进程回收后不会转向复用的记录。
- 打开遵循挂载只读状态、目标的 dumpable 状态和文件权限。写入时重新检查调用者的 CAP_SYS_RESOURCE。oom_score 根据 Guest 常驻页、可用作分配的总容量和调整值计算。PID 1、僵尸进程与受保护进程显示 0。此次未新增 Guest 内存耗尽时的进程淘汰机制，也未加入旧式 oom_adj 或 /proc/PID/task/TID 目录。

## 验证

- 在 [Debian 默认目标树](common-kernel-guest-arm-vendor-targets-20261215.md) 的同一套软件包上运行 arm_default.py，逐项检查 4 个目标、2 个挂载和 dbus.service。另有管理器、订阅、系统总线及关机回归 48 次通过。
- arm_procfs.py 在 HVF 和嵌套 KVM 分别运行软浮点、SIMD、主动覆盖 SIMD 寄存器三种镜像，共 54 项通过。覆盖越界值与短写、父子进程独立调整、继承描述符、exec、降权、只读和延迟卸载、僵尸与回收。Linux 原生另跑 identity、lifetime、common-score 3 项。原生调整仅提高临时测试进程自身的分数。
- 新增探针代码后，原 RSS 测试循环跨越代码页导致多调入一页。将该函数单独按页对齐，保留原有 64 页写入精确增加 256 KiB、保护变更和释放后的断言。
- 每个后端另外通过 41 组相关回归，含挂载、权限、进程、Node 和 code-server。macOS 和 Linux 各通过通用文件层 97 项、Hosted OOM 筛选 8 项。六种 Guest 构建与布局检查通过。未在 WHPX 或产品应用中运行本批测试。
