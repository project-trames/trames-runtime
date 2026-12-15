# AArch64 Guest 内存屏障与工作台内存占用

[通用内核计划](../roadmap/trames-kernel-tramix-20261213.md#guest-内核同步与互斥锁) · 2026-12-15

实现提交 `eb5049c1`。承接[上一批动态地址空间与同机终端](common-kernel-guest-arm-address-spaces-20261215.md)。

## 内存屏障

- AArch64 动态 Guest 的 283 号系统调用覆盖 [Linux 命令集合](https://raw.githubusercontent.com/torvalds/linux/master/include/uapi/linux/membarrier.h)，QUERY 返回 1023。按 [Linux 注册与权限判断](https://raw.githubusercontent.com/torvalds/linux/master/kernel/sched/membarrier.c) 区分注册读回位和执行权限。只注册 SYNC_CORE 或 RSEQ 时 GET 分别读到 80 或 272，普通 PRIVATE 仍返回 EPERM。
- 注册状态归属地址空间。共享地址空间的线程及 vfork 借用者可见，fork 复制后独立，exec 失败保留，成功重置。回收后清零。
- 仅向单个在线 CPU 的执行路径开放扩展能力。普通屏障走通用内核屏障，SYNC_CORE 由 EL1 执行 `dsb ish; isb`。切出的任务已有 rseq 恢复检查，本地调用不会中止调用者。未新增宿主锁、线程或远端中断。Hosted 保留原能力。多 vCPU 并行执行前须实现远端同步与确认。
- 用同一份 `tests/abi/guest/arm_barrier.c` 和 `arm_barrier.py --native` 对照 ARM64 Linux。非法组合、16 组注册、fork、vfork、exec、线程共享和 rseq 共 7 项。原生 7 项、HVF 和 KVM 各三版共 42 项通过。汇编临界区验证恢复时走中止路径，无法单独区分抢占与请求的作用。
- Apple、Linux 的 `cargo test --offline --locked -p trames-kernel --lib` 各 483 项通过。镜像构建及检查、地址空间、进程族、procfs、凭据、Debian、seccomp、计时、静态 ELF、memfd、Alpine 授权等回归通过。HVF 三版再测每轮 2,265 个子进程与回收。

## 工作台内存与时间

原脚本长期持有 553,533,440 字节归档。单独复用启动文件时 tar 流仍持有数据，嵌套 KVM 仍超时。现在 `arm_workstation.py` 显式关闭流，卷写入一次，每次启动前覆盖完整启动前缀，各版磁盘独立，执行器继续使用私有快照。`arm_alpine.py` 的 24 组新旧镜像及分段写入结果逐字节一致。

同样固定到 Linux CPU 2 的 SIMD 样本中，Python 驻留内存从 597,044 KiB 降至 56,504 KiB，后者完整通过。观察到一个 496 MiB 私有段使用的匿名大页从 46 MiB 增至 354 MiB，采样时刻、内存碎片与驻留量有差异，不能单独归因于大页或屏障实现。

下表使用默认调度、不绑核、不加 `--diagnostic`。Firefox 153.5.1 与 code-server 4.141.0 同机，浏览器期限仍为 76 秒。会话列自启动计时，后五列从会话创建后的交互开始累计，单位秒。每种配置一次。

| 宿主 | 镜像 | 会话 | 工作台 | 保存 | 终端 | 文件监听 | shell 退出 |
| --- | --- | ---: | ---: | ---: | ---: | ---: | ---: |
| HVF | softfloat | 2.10 | 3.72 | 6.03 | 7.88 | 8.16 | 8.51 |
| HVF | SIMD | 2.14 | 3.66 | 5.91 | 7.74 | 8.38 | 8.73 |
| HVF | clobber | 1.91 | 4.04 | 6.19 | 8.06 | 8.33 | 8.67 |
| 嵌套 KVM | softfloat | 3.73 | 6.53 | 15.79 | 27.88 | 28.56 | 28.92 |
| 嵌套 KVM | SIMD | 3.67 | 6.36 | 12.98 | 20.45 | 21.35 | 21.73 |
| 嵌套 KVM | clobber | 3.64 | 6.31 | 17.80 | 21.73 | 22.44 | 22.79 |

六组均通过密码登录、编辑保存、终端写出 42、文件监听、正常退出与冷启动读回，并核对两个数据库和 95 个扩展。均有一次强制套接字清理警告，ENOSYS 列表均为 60、165、167、213、425。独立探针覆盖 283 的语义，应用日志未证明每次都会调用 283。此次只改变工作台测试器的归档生命周期，未测 WHPX、真实窗口帧率或长期稳定性。
