# R2bi · 任务栈驻留、等待与硬件现场

基于 R2bh `3e441932`，沿用 [任务执行计划](../roadmap/common-kernel-task-execution-20261222.md) 和原 Linux 内核。下文候选号是本批构建标识。[逐轮结果](common-kernel-r2bi-20261223/gvisor.csv)保留初次运行、失败和复测。[全阶段进度](common-kernel-native-progress.md)仍以 Hosted 为默认部署。

## 本批改动与边界

- [已接纳请求](../../crates/trames-linux/src/direct/accepted.rs)和任务的 I/O 状态共同持有原文件、等待和完成进度。阻塞后不按可能已复用的 fd 重新选择文件。管道、PTY、Unix 套接字和 VFS 的争用可登记对象可用事件。虚拟网络在已有网络对象的互斥范围内访问成员，移除重复加锁。
- [Guest 内核栈](../../guest/common/scatter.rs)保留 256 KiB 地址和两端保护页，起初只驻留顶部一页。缺页从 CPU 应急栈进入，ARM64 使用 SP_EL0，amd64 使用 IST2。只为已登记的栈页补页。候选 52 的 HVF、KVM、WHPX 各测 512 个尚未运行的任务，初始栈数据页从 128 MiB 降至 2 MiB，未包含虚拟地址、页表、元数据或应急储备。单栈峰值分别为 36、32、32 KiB，三端各回收 517 份栈。
- [CpuSet](../../crates/trames-shared/src/cpu_set.rs)按实际拓扑表达亲和性、放置、proc 与 cgroup。KVM 65 vCPU 运行中 CPU 64 进入 33 次。位图宽度验证不代表所有宿主均支持相同 vCPU 数。
- [物理授权](../../guest/common/growth.rs)区分已授予范围、可扩展上界和范围内的页归还。只在扩展真实二级映射时请求宿主追加授权。三端分别验证压力下 128 → 288 MiB、受控 512 → 576 MiB。候选 52 完成九次磁盘启动及三端每端单核 15 次、四核 25 次回放。

## 回归定位和修复

| 路径 | 根因与改动 | 实测 |
|---|---|---|
| 连续 fork 后的旧 PTE | [内核写入](../../crates/trames-memory/src/residency.rs)在已取得原地址空间的情况下可直接触发私有页复制，硬件没有机会触发写缺页。现将单页和跨页的物理来源变更登记到既有撤销集合，清理旧 fork 关联。保留页表一致性断言。 | HVF 同进程依次执行 JustDetach、BadRip、BadRsp。候选 54 连续 12 组均中断，55 连续 12 组共 36 次通过，56 再通过一组。 |
| Unix 接收和 IPC 等待 | [输入和消息](../../crates/trames-linux/src/direct/message.rs)保留已接纳对象、已读片段和已出队结果。[写回](../../crates/trames-linux/src/direct/file_copyout.rs)区分暂时等待和真实坏地址，只继续未完成的类型、数据或优先级写入。覆盖等待中 fd 复用及再次等待。 | 55 的 25 项接收及消息用例在 HVF 跑三轮、WHPX 跑一轮，全通过。两端各通过 mq 19、semaphore 30、msgqueue 36。两组有重叠。56 的 HVF 再通过 25 项。 |
| amd64 用户返回异常 | [公共分类](../../crates/trames-kernel/src/signal/x86_64.rs)保留寄存器和异常现场。非规范 RSP 按 #SS 交付 SIGBUS/BUS_ADRERR，非规范 RIP 按 #GP 交付 SIGSEGV。Hosted KVM 和 WHPX 共用返回检查，保留其他现场校验。 | 55 和 56 的 WHPX Guest 各通过 sysret 3 项。Hosted WHPX 定向 7 项、Hosted KVM 单核及四核共 24 项通过。 |
| amd64 单步 | 公共 worker 已下发单步请求，Guest CPU 沿用默认空方法。[Guest 用户入口](../../guest/amd64/session/cpu.rs)按本次请求设置 TF，内部缺页修复期间保留，离开后仅清除本次注入的位。复用 #DB 和公共跟踪停止通知。 | 55 拆分原 14 项后 13 通过，SingleStep 单项限时 40 秒和 180 秒均超时。56 在同组运行全部 43 项，42 通过，SetYAMAPtraceScope 按上游平台条件跳过。SingleStep 记录 0.002 秒。 |
| 脚本解释器 | amd64 测试根缺少 /bin/bash。在临时测试根加入 Bash 和动态库，保留原 ELF 和 exec 行为。 | WHPX 的 ExecTest.InterpreterScript 通过。未更换产品根文件系统。 |

## 数据口径和复现

以 tests/gvisor/baselines 下 20261212 Hosted HVF 与 WHPX 的历史通过集合为准，按架构、测试程序摘要、套件和用例匹配。候选 52 首轮 Hosted HVF、Guest HVF 各 14,543 项，Guest WHPX 14,606 项。历史通过项分别为 13,984、13,984、13,907，首轮其中分别有 36、227、238 项未通过或未取得结果。

CSV 每行是一组实际运行，最后一列表示该平台历史通过项中在本批截至该行仍无一次通过记录的数量。跨候选累计三组都降到零。按每项最后一次结果统计，Guest HVF 仍有 8 个 socket_bind_to_device_distribution 的 TCP 用例在单项 20 秒时限下超时。相同输入在候选 54 的 10 项同组、总时限 650 秒时通过，单项耗时 53.578 至 76.312 秒。两种运行的分组和时限均不同。保留这一差异，未调整默认时限。不能据此宣称最终镜像全量通过或性能达标。

使用 [resident.py](../../tests/gvisor/resident.py) 和原测试计划选取对应套件，保留原 ELF 摘要，四核、4096 MiB。sysret 使用 `--chunk-size 3 --timeout 20`，接收组逐项用 `--chunk-size 1 --timeout 20`，IPC 使用 `--chunk-size 50 --timeout 20`，WHPX ptrace 使用 `--chunk-size 50 --timeout 40`。组时限按用例预算求和。WHPX 使用隔离网络及控制台 PTY。

| Guest 镜像 | ARM64 SHA-256 | amd64 SHA-256 |
|---|---|---|
| 55 | `820811cec87910c743c26d85f7d1a0971c341ea4392ea093425c1eaea80a7dcb` | `94d2144754d4798aee60aea86da1db5f2a5ae66f2feaca50582392ed62977ee8` |
| 56 | `ab26c22ee1cd2dffae000ca178c0ef86096ff8bd0562665433c0db5ec6bfde22` | `d092c17bd7c8f465d724eb753c32a9a12e807493765545dcfff1748537040a62` |

本地定向 44 项通过，内存库 643 通过、6 忽略。macOS、Linux 和双架构裸目标检查、双架构正式镜像构建、执行边界和 native-mm 审计通过。原有编译警告仍在。未重跑全量产品矩阵和浏览器性能。调度控制区中的等待、异步 AIO、io_uring、GPU 请求和混合设备重置仍需分别核验其寿命及取消路径，R7 未放行。
