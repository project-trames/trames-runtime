# R2bb · 通用任务执行与旧入口清理

2026-12-22 · Runtime 基线 `6da3e566` · `feat/kernelv2` · [执行计划](../roadmap/common-kernel-task-execution-20261222.md) · [阶段进度](common-kernel-native-progress.md) · [逐项输入与镜像 SHA-256](common-kernel-r2bb-20261222/correctness.csv)

按项目所有者决定，候选 34 和 35 只做迁移、删除和正确性检查。本次切换范围为执行计划第 1 节列出的 R1–R6 生产入口。Hosted 继续默认。五端产品放行、全量 Linux 差分和性能验收仍开放。

## 所有权和删除

| 责任 | 当前持有者和已删除的路径 |
|---|---|
| R1 任务与等待 | [进程](../../crates/trames-session/src/process.rs)和[执行记录](../../crates/trames-session/src/run_queue.rs)移动同一个 WaitState。删除进程自有的等待变体和导入、归还时的重建，含 waitid 和 wait4。IoTask 的信号上下文持有临时掩码，执行端仅记录返回时是否恢复。GPU 已受理的调用保留完整参数。终结直接交还原 CPU、任务身份和跟踪状态。 |
| R1 同步回复 | [分派](../../crates/trames-session/src/syscall_dispatch.rs)把挂起状态交给原任务。Step 不再携带最大的等待载荷。[Linux I/O](../../crates/trames-linux/src/direct/suspension.rs)只在真正挂起或移交已受理工作时使用等待空间，恢复后由同一执行者回收。原文件描述、已提交前缀和出错次序沿用原事务。 |
| R2 原 mm | [TaskMemory](../../crates/trames-memory/src/task.rs)不再逐执行者保存文件发布依赖。映射事务在[原 mm](../../crates/trames-memory/src/mm.rs)统一发布和撤销。解释器和 JIT 保留其翻译状态，纯硬件构建移除 CpuMemory 的软件刷新接口。原始硬件 PTE、后备授权、脏写、失效与最后持有者的回收仍归原对象。 |
| R3 用户访问 | 删除 futex 的独立 Checked 协议。当前 Guest 的对齐原子操作经[真实叶表项](../../guest/common/address_space.rs)和被固定的 RAM 完成，写入仍记脏。缺页或 COW 回到原 mm 决定，未安装的地址空间、用户缺页注册和宿主访问保留原内核路径。amd64 用户 ABI 转发原子操作。 |
| R4 调度 | [每 CPU 队列](../../crates/trames-session/src/run_queue/local.rs)转移原任务的执行权。[等待登记](../../crates/trames-kernel/src/parked.rs)随任务加入和退出，删除重复成员表和普通阻塞、唤醒时的树节点增删。期限使用随注册任务增长的索引堆。真实停机、跨域撤销、exec 和退出仍需协调。CPU 时钟新增期限时，取得已绑定的执行者，释放组锁再发出中断。后绑定的执行者在进入用户态前核对期限。 |
| R5 陷入与现场 | 两个 ISA 在实际设备事件处理后判断是否继续当前任务。amd64 从陷入记录直接判断异常，删除写入寄存器再回滚的中间步骤。保留 ABI、信号、嵌套异常和调度需要的完整现场。配套 macOS 的 HVF 取消按未消费原因合并，维护期间重复取消不再消耗固定重试次数。 |
| R6 文件与设备 | [文件工作](../../crates/trames-vfs/src/file_work/context.rs)按操作取得原文件、凭据和限额，删除五处临时 VFS 构造。路径解析和控制文件保留必要资源。共享 IRQ 中终端读取原事件位，网卡对照消费索引，关闭后撤销观察者。[显示消费](../../crates/trames-shared/src/display_wire.rs)合并重入并复查溢出和通知状态，删除等上一消费者释放的自旋。存储仍走已有设备窗口，沿用现有网络栈、图形 API 和宿主驱动。 |

仍存在的 Work、Job 和 Done 分别承载运行资源、可调度记录和终态归还。原任务表负责身份，执行期间寄存器归执行者。普通唤醒不新建 Job。旧固定窗口镜像由 `tests/abi/guest/build.py` 和 `arm.py` 用于独立启动夹具，产品从两个 ISA 的 `session/main.rs` 进入公共 Session。保留夹具的早期启动、持锁暂停和硬件故障注入覆盖。旧 amd64 夹具的 TID 写入也已迁到其现有用户写接口。

## 集中验证

- [逐项记录](common-kernel-r2bb-20261222/correctness.csv)每行代表一种输入，HVF 为 AArch64，KVM 和 WHPX 为 amd64，各 4 vCPU。候选 34 每端 37 个正式输入、37 个诊断输入，共 222 项通过。正式组含用户访问、5 项寄存器、文件传输、16 项任务交接和撤销、8 项文件并发与记录锁、6 项 CPU 时钟。诊断组覆盖内存、写入、改权、寄存器返回、撤销、重定位、回收和交接。payload 为送入镜像打包器的输入，带参数的程序含启动封装。
- 最后删除按调用号恢复子进程等待的入口后，候选 35 重新构建双 ISA 正式镜像。三端各复验 lifecycle、fork、clone-mm、cow、sparse_cow，15 项通过。无关输入复用候选 34，不能把两组结果写成候选 35 的一次全量回放。
- Hosted HVF 68 项加撤销 1 项，KVM 选定 11 项加撤销 2 项，WHPX 选定 18 项加撤销 2 项均通过。远端临时目录已清理。macOS 以配套的两个 HVF 源文件建测试程序。软件组合、纯硬件组合与 no_std 双 ISA 均通过构建检查。独立 ELF 链接和指令检查通过，三份硬件旧入口清单为零。原任务检查含 19 个负例，另加 6 个等待与所有权负例。
- 内核 499 项，共享设施 114 项通过。内存首轮 638 项通过、1 项失败、6 项忽略，修复后复验硬件共享组 66 项通过、2 项忽略。网络首轮 233 项通过、62 项受本机套接字权限影响、1 项忽略，62 项单独复验通过。执行回归候选 34 为 685 通过、7 忽略。候选 35 为 684 通过、1 项旧夹具失败、7 忽略，迁移该夹具后单项复验通过。
- HVF 诊断镜像验证终端无输入、输入、改尺寸、大块、事件满环、混合 6 项。隔离网络及临时磁盘验证普通、空闲、DNS、间隔和突发 5 项，空闲无网络调用，突发收到 128 帧。64 个 Wayland 客户端完成 128 次同步，共 384 次非终止返回，全部可归到图形调用。正式镜像不导出监视器计数。

### 验证中发现的遗漏

1. 软件执行者接手编辑日志时原登记被清空，mm 的文件依赖仍保留。已通过同一撤销入口同时清空二者，原 `software_mapping_edits_cannot_leave_retired_hardware_domains` 通过。
2. 原先运行中的同组线程可以无限期停留在无时钟期限的用户态。现有进程时钟等待、进程和线程 POSIX 计时器、虚拟及统计间隔计时器、CPU 资源限额接入期限通知。基线和候选 33 超时的 gVisor `ClockNanosleepProcessTest.SleepFiveSeconds` 在候选 34 的 HVF 复验通过。新增的 [CPU 时钟用例](../../tests/abi/guest/session_cpu_clocks.c)让另一 CPU 持续执行用户代码，验证相对、绝对睡眠和四种通知。
3. 共用撤销测试仍调用旧软件刷新入口，独立启动夹具仍引用 Checked。两者随实际接口迁移。一个子进程测试直接制造已删除的数字等待状态，已改用内核 WaitCall，保留原返回值和回收顺序断言，加验最后一个引用释放。

### 复核入口

在 Runtime 下运行以下检查。设备回放需要匹配平台的监视器。CPU 时钟脚本可传入 `--kernel`、`--cpus 4`、`--cpu-clocks` 与 `--monitor`，amd64 加 `--amd64`。设备用例为 `session_console_wake.py`、`session_net_wake.py` 和 `session_display_events.py`，带统计的 AArch64 镜像需启用 write probe。

```sh
python3 -B scripts/check-execution-boundaries.py
cargo run --quiet --locked --manifest-path tests/abi/kernel-std/Cargo.toml --target-dir target/std-audit -- --native-mm-clean
python3 -B tests/abi/kernel-link/check.py --instructions
cargo test --locked -p trames-kernel -p trames-memory -p trames-net -p trames-shared --lib
```

文件验证复用 [49 个 Linux 结果](common-kernel-r2ba-20261222/results.csv)、[传输](common-kernel-r2ba-20261222/xt22.c)、[并发改权](common-kernel-r2ba-20261222/ua22.c)、[记录锁竞争](common-kernel-r2bb-20261222/lockrace.c)和 [OFD 锁](../../tests/abi/guest/session_locks.c)。受测挂载含 app 和 4096 字节的 control，传输传参 0，竞争分别传参 0、1、2。校验每次操作结果和真实发生的改权。

## 尚未验收

独显和统一内存的真实导入与设备重置、持续混合事件、完整网络与桌面产品、五端打包回退、全量 gVisor 和原生 Linux 差分均未由本轮覆盖。保留早期版本的[输入](common-kernel-r2bb-20261222/inputs.csv)、[旧计时](common-kernel-r2bb-20261222/timings.csv)、[调度记录](common-kernel-r2bb-20261222/scheduler.csv)及[复核脚本](common-kernel-r2bb-20261222/compare.py)。本批收尾没有运行 Firefox、跑分或性能采样，不能据此判断性能目标达成。
