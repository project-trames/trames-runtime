# 统一系统负载、运行时间与压力统计

[通用内核计划](../roadmap/trames-kernel-tramix-20261213.md#guest-内核同步与互斥锁) · 2026-12-16

## 迁移范围

| 入口 | 共用代码与删除项 |
| --- | --- |
| [原 Session](../../crates/trames-session/src/proc_views.rs)、[内核](../../crates/trames-kernel/src/system_info.rs)、[Linux](../../crates/trames-linux/src/system_info.rs) | [shared::load](../../crates/trames-shared/src/load.rs) 保留一份负载采样。删除 Hosted 浮点指数、Guest 独自使用的 Q30 采样和运行任务数到 u16 的截断。sysinfo.procs 仍按 ABI 输出 16 位 |
| [VFS](../../crates/trames-vfs/src/pseudo.rs)、[AArch64 Guest](../../guest/aarch64/system_info.rs) | 两端调用同一份 loadavg 和 uptime 文本生成。保留现有时钟、任务、内存和空闲时间采集。Guest 删除两段重复格式化 |
| [Memory](../../crates/trames-memory/src/pressure.rs) | 沿用原有任务、准入、缺页等待、取消、历史窗口和通知，按 CPU 标识稀疏记账。删除 31 号桶折叠和浮点计算。格式化前释放状态锁 |
| [ProcCounters](../../crates/trames-vfs/src/proc_source.rs) | 原 Session 安装观测源时按 CPU 数分配时间与任务身份。调度路径直接访问已分配的计数器，无逐次分配和新增锁 |

## 数值与兼容性

[Linux 定点负载](https://github.com/torvalds/linux/blob/v6.12/include/linux/sched/loadavg.h)采用 11 位小数。经过整段五秒周期后更新，长间隔采用[整数快速幂](https://github.com/torvalds/linux/blob/v6.12/kernel/sched/loadavg.c)。sysinfo 传递 16 位小数的无符号值，[/proc/loadavg](https://github.com/torvalds/linux/blob/v6.12/fs/proc/loadavg.c)按内核偏移量舍入，[/proc/uptime](https://github.com/torvalds/linux/blob/v6.12/fs/proc/uptime.c)截取百分之一秒。Rust 的 SystemInfo.load、RuntimeInfo.load 改用 [u64; 3]，ProcCounters 构造时显式传入 CPU 数。Linux 用户态二进制布局不变。

[PSI](https://github.com/torvalds/linux/blob/v6.12/kernel/sched/psi.c)的 some 和 full 按两秒周期取整百分比，应用 10、60、300 秒的固定系数。监控触发仍使用历史区间的实际重叠时间，独立于显示均值。按前后端现有观测事件推进时间，无新增定时线程。保留原先的可运行任务统计及 PID 来源。没有模拟 Linux 全部调度时钟、不可中断睡眠计数、命名空间 PID 游标和各 CPU 异步聚合时序，数值仍可能与原生系统有差异。

## 验证与边界

- macOS 和 Linux 定向覆盖 sysinfo、压力通知、监控取消、窗口、proc 权限、CPU 迁移与记账。129 个计数槽验证 31、32、64 和 128 号独立记账。压力测试另用稀疏标识验证占比、迁移和回收。
- macOS Session 统计与过滤入口 7 项通过，计数器改造后复核其中 5 项统计测试。Linux Session 构建通过。关闭 shared 默认特性单测 4 项通过，覆盖多周期、上下行舍入、长间隔、非整 CPU 占比与文本精度。
- AArch64 与 x86_64 裸目标均构建 shared 和 kernel。AArch64 HVF 与嵌套 Linux KVM 分别通过整数、SIMD 两种镜像的 16 个 [sysinfo 场景](../../tests/abi/guest/arm_sysinfo.py)。首次 KVM 缺少旧程序，重建发现 guest_store 共用磁盘队列需要显式引入 alloc，修好后重建并通过。
- 没有重跑桌面、完整 gVisor、WHPX 或无关系统调用。没有测量吞吐变化。调度器的槽位、亲和性掩码仍有独立约束。裸目标尚未接入整套 Hosted Memory、VFS 和 Session。PSI 的纯运算可在裸目标编译，原监控对象仍需同步和就绪通知设施。
