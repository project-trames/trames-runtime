# AArch64 Guest 进程资源与 CPU 时间记账

[通用内核计划](../roadmap/trames-kernel-tramix-20261213.md#guest-内核同步与互斥锁) · 2026-12-15

实现提交 `9fc509d6`，基线为[文件缓存提示](common-kernel-guest-arm-advice-20261215.md)的 `317ed0e2`。

## 生命周期与数据来源

- 通用内核复用查询快照和等待输出游标。按照 [Linux 7.0 资源统计](https://raw.githubusercontent.com/torvalds/linux/v7.0/kernel/sys.c)，处理进程、调用线程和已回收子进程三种范围。64 位 rusage 分开编码 utime 和 stime，maxrss 单位 KiB，另含缺页、块 I/O 和上下文切换。保留 Linux 未使用字段的零值。times 使用 USER_HZ 100，允许空指针。Hosted 继续使用原执行时钟，未额外采集宿主内核时间。
- ARM64 动态 Guest 在异常入口与返回读取虚拟计数器。每段运行只保留累计的 EL0 tick，查询、定时器和切换时换算并分给当前线程和线程组。切出后不计入等待、WFI 和其他任务的时间。静态双 vCPU 镜像跳过动态记账。动态 Guest 仍要求单 vCPU，未来并行执行需要各自独立的计数和线程组汇总。宿主暂停该 vCPU 的时间可能包含在虚拟计数器差值内。
- CLOCK_PROCESS_CPUTIME_ID、CLOCK_THREAD_CPUTIME_ID 和[编码 CPU 时钟](https://raw.githubusercontent.com/torvalds/linux/v7.0/kernel/time/posix-cpu-timers.c)的 gettime/getres 读取同一份用量。PROF 和 VIRT 的分辨率沿用对照机的 1 ms，SCHED 为 1 ns。此处没有扩展 CPU 时钟的睡眠和定时器系统调用。
- 稠密与稀疏映射合并维护驻留峰值，零页不计入 RSS。fork 以继承的驻留集起算，exec 前保留进程历史峰值。EL0 缺页和 EL1 首次用户拷贝按成功映射计数。冷映射的异常恢复计为主缺页。块 I/O 依据存储提供方实际完成的数据字节，按 512 字节折算，记到发起者。缓存命中不重复计数。该口径无法测出宿主设备实际访问的物理扇区或写放大。
- [Linux 子进程回收](https://raw.githubusercontent.com/torvalds/linux/v7.0/kernel/exit.c)的资源合并发生在消费退出事件时。进程最后一个线程退出时冻结自身和已回收后代用量。wait4 和 waitid 选中后保留完整快照，输出错误不回滚已消费事件。停止、继续、WNOHANG 未命中和 WNOWAIT 观察均不提前合并。procfs stat 填写自身与子进程 CPU 和缺页字段，status 增加 VmHWM 和切换计数。

## 验证

- Apple 和 Linux `cargo test --offline --locked -p trames-kernel --lib` 各 484 项通过。解释器 kernel-conformance 的 exec、子进程等待和文件描述符三项通过。ARM 六种镜像构建、指令与布局检查通过。AMD64 整数和 SSE 镜像仅完成构建和指令检查。
- `tests/abi/guest/arm_usage.c` 与 `arm_usage.py --native` 在 ARM64 Linux 7.0.0-44-generic 上跑 11 项，包括错误优先级、CPU 时钟、驻留峰值、等待和多代回收、输出失败、线程退出、exec、procfs、用户拷贝和停止继续。六组 Guest 各补充两次持久卷启动，共 78 项通过。子进程写 16 KiB，冷启动后先读取一个 8 KiB 块并验证缓存命中，再经 mmap 触发第二块读取，校验父子归属。
- HVF 和嵌套 KVM 各通过两组进程族、映射、procfs、sysinfo、凭据、Debian、进程、seccomp、间隔定时器、静态 ELF、memfd、Firefox、两种地址布局的缓存、存储等待和双 vCPU 控制测试。包括抢占、暂停恢复和 Q31 破坏负例。

## 动态短调用

相同 SIMD 配置，`arm_usage.py --timing` 在两端交替运行上批、开发中逐次记账版和最终版。每版四次启动，每次 11 批，每批 100,000 次 getpid，丢弃每次启动首批。下表为 40 个批均值的中位数和 P95，单位 ns/次。逐次记账版仅作开发对照，未发布。

| 宿主 | 上批 | 逐次记账 | 最终归并记账 |
| --- | ---: | ---: | ---: |
| HVF | 51.12 / 53.69 | 86.31 / 87.10 | 60.97 / 62.61 |
| 嵌套 KVM | 53.32 / 55.62 | 89.21 / 93.09 | 63.46 / 65.12 |

最终版比上批增加 9.85 和 10.14 ns，约 19%。仍需在后续入口优化时复核。不能把该比例直接套到整个应用。

## 同机工作台

Firefox 153.5.1 与 code-server 4.141.0，每配置一次，默认期限。自浏览器会话建立后开始交互，单位秒。

| 宿主 | 镜像 | 工作台 | 保存 | 终端 | 监听 | shell 退出 |
| --- | --- | ---: | ---: | ---: | ---: | ---: |
| HVF | softfloat | 3.705 | 5.929 | 8.167 | 8.577 | 8.925 |
| HVF | SIMD | 3.77 | 6.584 | 8.714 | 9.451 | 9.806 |
| HVF | clobber | 3.539 | 6.199 | 8.16 | 8.435 | 8.795 |
| 嵌套 KVM | softfloat | 7.477 | 19.142 | 44.594 | 45.212 | 45.588 |
| 嵌套 KVM | SIMD | 7.513 | 19.526 | 24.39 | 24.92 | 25.263 |
| 嵌套 KVM | clobber | 7.422 | 15.699 | 28.165 | 28.982 | 29.421 |

全部通过编辑、终端、监听、退出和冷启动验证。各有一次套接字清理警告。Firefox 和工作台均不再允许 165 返回 ENOSYS。六组日志仍有 60、167、425，涉及 quotactl、部分 prctl 选项和 io_uring_setup。嵌套 KVM 终端延迟仍有波动。本轮未验证 Windows WHPX、可见窗口帧率或长期稳定性。
