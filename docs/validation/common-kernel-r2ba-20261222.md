# R2ba · 文件传输的偏移、页等待与提交

2026-12-22 · [总计划 R3，目标 9–10](../roadmap/common-kernel-native-execution-20261220.md#r3--用户内存与系统调用)。从 [R2az](common-kernel-r2az-20261222.md) 的 Runtime `27ee91ef` 和五端引用 iPad `e8e9e81e`、macOS `530ef61`、Linux `a6ac784`、Windows `cfacc95`、Android `2aff4ae` 继续。分支 `feat/kernelv2`，默认部署仍为 Hosted。

**结论。** 原来能在无关映射变化下稳定触发的文件传输 EFAULT 已在本批输入中消失。重放 49 个 Linux 返回值、内容与位置观测点，差异由 23 个降至零。正常路径线程核时下降，单字节复制墙钟仍高。独立 profile 指向每个文件工作项都重新建立的 VFS 上下文，见[第 4 节](#4-供审查的公共-vfs-开销)。本批只修正用户访问和恢复语义，未做调度、分配器或 VFS 上下文优化。

## 1. 同一份 Linux 行为

[文件调用](../../crates/trames-linux/src/file_calls.rs)和[可等待的执行入口](../../crates/trames-linux/src/direct/file.rs)共用[传输参数导入](../../crates/trames-linux/src/transfer.rs)、[文件工作](../../crates/trames-vfs/src/file_work.rs)及[结果写回](../../crates/trames-linux/src/direct/file_copyout.rs)。ABI 解码使用原 `CopyArgs`。以下次序经 ARM64 Linux 实际输入比对。

| 操作 | 在哪里取得原文件与读取偏移 | 何时写回 |
|---|---|---|
| [sendfile](https://github.com/torvalds/linux/blob/master/fs/read_write.c#L1370-L1385) | 有指针先取输入偏移，再取文件。输入等页期间复用的 fd 可以影响随后查找 | 输入成功后即使查找或传输失败也尝试存回原偏移。成功时存回实际输入位置。只读地址可在已经传输后返回 EFAULT |
| [copy_file_range](https://github.com/torvalds/linux/blob/master/fs/read_write.c#L1589-L1642) | 先取两个打开文件描述，再取输入和输出偏移，然后处理 flags。等待期间保留两端和已读前缀 | 正数结果才回写显式偏移。第一处失败仍试第二处。隐式位置只按实际完成量提交 |
| [splice](https://github.com/torvalds/linux/blob/master/fs/splice.c#L1283-L1319) | [零长度](https://github.com/torvalds/linux/blob/master/fs/splice.c#L1479-L1498)先返回。非零时校验 32 位 flags、取得两端，管道端指定偏移返回 ESPIPE。先读输出再读输入 | 按成功结果写回。目标已接收的数据和已消耗的管道前缀不因写回失败被回滚或重放 |

- 在真正拷贝时处理地址错误和等待。输入保留原位置、游标与适用的文件引用。普通文件、管道、套接字和 FUSE 继续交给原有 FileWork / StreamTransfer。控制台和特殊设备仍使用原适配器，已接受的原描述在私有表内绑定，不重新使用用户 fd 数值。tee 沿用原管道语义。
- 在[信号交付](../../crates/trames-session/src/run_queue/delivery.rs)中，阻塞操作只中断一次。写回缺页后由已选信号持有结果。等页时不持守卫。成功写回后才按原动作决定 EINTR 或重启。真实 EFAULT 不重启。进程退出或页回调内取消均释放在途资源。无调度能力的同步嵌入接口保留原即时返回契约。
- 已移除传输偏移的提前读写许可检查、`CopyParameters`、`splice_parameters`、`copy_prepared` 以及把用户访存错误塞入 VFS 的 `Result<Option<u64>>`。VFS 接收已成功导入的可选值。生产 Rust 相对 R2az 加 581 行、删 497 行，净增 84 行，包含挂起、取消、信号结果和原设备绑定。按变更块排除测试模块和单独的测量程序。没有增加架构特定 Linux 规则、全局锁、驱动或 Guest 宿主请求。

## 2. 正确性差分

[原始观测值](common-kernel-r2ba-20261222/results.csv)按[有序输入](common-kernel-r2ba-20261222/xt22.c)逐项比较。49 列中包含同一次传输后读取的文件位置和字节。前一次的错误可能改变后续结果，23 个差异不等于 23 个独立缺陷。永久用例 [session_transfer.c](../../tests/abi/guest/session_transfer.c) 明确断言实际内容、管道消费、位置、错误优先级和高 32 位 flags。R2az 在旧行为断言处退出 19，新版与 Linux 对照退出 0。

[并发对照](common-kernel-r2ba-20261222/concurrent.csv)每项每组 2,048 次。0、1、2 个同 mm 同伴反复对各自的独立页执行 mprotect。共用[相同输入](common-kernel-r2ba-20261222/ua22.c)，两项以外的 30 项均无异常结果。实际成功修改次数随调度变化。

| 4 vCPU Guest HVF ARM64 | 无同伴 | 1 同伴 | 2 同伴 |
|---|---:|---:|---:|
| R2az copy_file_range 误报 | 0 | 900 | 666 |
| R2az sendfile 误报 | 0 | 486 | 424 |
| R2ba 两项合计误报 | 0 | 0 | 0 |
| R2ba 实际成功改权次数 | 0 | 342,037 | 210,852 |
| Linux ARM64，Lima，两项合计误报 | 0 | 0 | 0 |

**独立回放。** 正式 Session 4 vCPU，ARM64 HVF、amd64 KVM 与 WHPX 的 transfer 均返回 0。每端混合同页与跨页位置，2,048 轮，每轮一次范围复制、一次 sendfile 和两个方向的 splice。另在 HVF 执行抽取公共并发夹具后的 locks 用例，返回 0。Linux amd64 Hosted KVM 使用原 `amd64-session --splice-only` 和 session-splice，两次硬件执行各 259 次 syscall，输出正确、退出 0。Dev 与 KVM 远端临时文件均已清理。

**本地验证。** 第一轮内核文件、Linux、VFS 共 231 项，含第一次被本机网络权限拦下、单独重放通过的 10 项。补齐特殊设备和中断写回后按受影响范围重放，Linux 39、VFS 48 项通过。外层 kernel-conformance 的背压用例和新增的[信号交付](../../crates/trames-session/src/workers/tests/signal_delivery_tests.rs)均通过。后者同时覆盖重启、写回前解除映射、页回调内取消、唤醒和最终释放。上述集合有重合，不累加。边界检查通过，`--native-mm-clean` 旧入口 0。

**兼容性。** 冻结的 ARM64 gVisor 输入，Guest HVF、512 MiB、每例独立启动。copy_file_range 25、sendfile 20、sendfile_socket 6、splice 29 项通过。SendFileTest.SendPipeWouldBlock 和 SendFileTest.SendToFullPipeReturnsEAGAIN 因测试本身的 `GvisorPlatform() == Platform::kNative` 分支跳过。共 80 通过、2 跳过、0 失败。resident.py 对包含跳过的集合返回 1。保留跳过，另有管道满、非阻塞、等候与信号回归。

## 3. 同一输入下的单位成本

[测量程序](common-kernel-r2ba-20261222/transfercost24.c)使用两个 memfd、显式输入偏移，每次传输 1 字节。sendfile 使用隐式输出位置，copy_file_range 显式指定两端位置。四组依次为 sendfile 同页、跨页，copy_file_range 同页、跨页。每组预热 160 次，计时 8,192 次，核对输出内容和位置。HVF 上 R2az 与本版交错先后顺序做 12 对独立启动。Linux ARM64 在本机 Lima 内核上做 12 次，属方向参照。单位为每次调用的 ns，表格为中位数，变化按每对先求比值再取中位。[全部原始值](common-kernel-r2ba-20261222/cost.csv)

| 输入 | Linux 墙钟 | R2az → R2ba 墙钟 | 墙钟变化 | R2az → R2ba 调用线程 CPU | CPU 变化 |
|---|---:|---:|---:|---:|---:|
| sendfile 同页 | 262 | 23,118 → 22,906 | −0.94% | 5,588 → 5,413 | −4.06% |
| sendfile 跨页 | 273 | 23,799 → 23,261 | −2.09% | 5,980 → 5,539 | −7.30% |
| 范围复制同页 | 275 | 23,585 → 23,279 | −1.70% | 5,702 → 5,512 | −3.76% |
| 范围复制跨页 | 283 | 23,814 → 23,582 | −1.10% | 5,974 → 5,736 | −4.33% |

四组分别有 3、0、2、2 对墙钟变慢，调用线程时间各有 0 对变慢。线程 CPU 使用 CLOCK_THREAD_CPUTIME_ID，未覆盖执行其他工作项的全部核时。不能把墙钟减去该线程计时直接算成 I/O 等待或 VM exit。

## 4. 供审查的公共 VFS 开销

**判别实验。** [同一 ELF](common-kernel-r2ba-20261222/copyprobe24.c)在两个已有的 memfd 上交替访问位置 0 和 1，每次显式指定偏移。四组都核对返回值、文件内容和两端位置。每组预热 128 次，再测 32,768 次，每个配置各六次独立运行。Linux 为 ARM64 Lima 7.0.0-44-generic。R2ba 为 4 vCPU、128 MiB 的 ARM64 HVF Guest，正式计时与 PC 采样分轮。下表为每次操作的中位数，最后一行把两个 syscall 合为一次操作。[逐轮数据](common-kernel-r2ba-20261222/profile.csv)中的 wall_ns、thread_ns 是整轮总数。

| slot 与工作 | Linux 墙钟 ns | HVF 墙钟 ns | HVF 调用线程 ns | 采样轮墙钟 ns | 采样总数 | arena | Cgroups（含 add_node） |
|---|---:|---:|---:|---:|---:|---:|---:|
| 0 · 读完偏移后 flags 错误 | 138.5 | 479.5 | 479.4 | 491.5 | 536 | 1 | 0 |
| 1 · 合法复制 0 字节 | 153.4 | 21,910.8 | 5,046.4 | 22,284.2 | 23,944 | 8,121 | 1,161 |
| 2 · 合法复制 1 字节 | 268.9 | 22,741.0 | 5,421.1 | 23,164.4 | 24,899 | 8,061 | 1,220 |
| 3 · pread64 + pwrite64 各 1 字节 | 324.8 | 26,718.0 | 26,717.9 | 27,311.8 | 29,397 | 10,343 | 1,549 |

合法的零长度操作已付出与 1 字节接近的墙钟。两次独立调用也能重现大量分配器与 cgroup 节点构造样本。错误组同样访问偏移，却在进入 FileWork 前结束。各列为符号命中次数，采样包含启动、未知位置和其他工作，不直接代表 CPU 时间。复制命令的 [host_work 分类](../../crates/trames-vfs/src/file_work.rs#L321)也覆盖 memfd。在 [Guest 派发](../../crates/trames-session/src/workers/resident_disk.rs)与[常驻执行](../../crates/trames-shared/src/embedding/resident.rs)中，工作可以留在 Guest CPU 上排队执行。不能从分类名推断发生了 VM exit。仍须单独核算任务停放后的执行、排队与唤醒。

**追踪对象构造。** 在 macOS Hosted 运行 `cargo run --offline --locked -p trames-vfs --example file-work-allocations`。[测量程序](../../crates/trames-vfs/examples/file-work-allocations.rs)单线程、调试构建，转交 System 分配器，排除进程建立，预热 4 次后统计 32 次构造至释放的平均值。[原始计数](common-kernel-r2ba-20261222/allocations.csv)中每项分配和释放次数相同。字节数表示累计申请量，不能当作峰值或常驻量，也不能直接代入 Guest。

| 操作 | 分配次数 | 申请字节 |
|---|---:|---:|
| 复制两个文件引用，或按 fd 取得两端 | 0 | 0 |
| 新建或保留一次路径查询上下文 | 306 | 37,945 |
| 只构造单字节读工作 | 308 | 39,065 |
| 构造并执行单字节读 | 310 | 39,138 |
| 构造并执行 stat | 327 | 41,241 |
| 只构造复制命令 | 1 | 736 |
| 构造命令和外层复制工作 | 309 | 39,801 |
| 构造并执行零字节复制 | 953 | 120,323 |
| 构造并执行单字节复制 | 957 | 120,748 |

1. [FileWork::new / from_vfs](../../crates/trames-vfs/src/file_work.rs#L1189)都到达 [file_view](../../crates/trames-vfs/src/file_work.rs#L2293)。文件已经打开，仍构造 [Vfs::empty](../../crates/trames-vfs/src/lib.rs#L1160)，初始化 PID、网络、IPC、挂载、文件表和 [cgroup 根及控制文件](../../crates/trames-vfs/src/cgroup.rs#L613)等对象。[路径查询](../../crates/trames-vfs/src/path_queries.rs#L204)也先构造再替换部分字段。
2. [FileCopy::progress](../../crates/trames-vfs/src/file_work.rs#L2917)通过 [transfer_io](../../crates/trames-vfs/src/transfer_io.rs#L257)创建读和写子工作。零长度也会进入。一次外层工作和两次子工作都付出初始化成本，与计数相符。
3. **浏览器反证。** [历史 R2ax WHPX PC 样本](common-kernel-r2ba-20261222/firefox-pc.csv)按 session_scroll_profile.py 的 scroll1 区间复核。固定 PNG 五轮 g61–65 合计 24,037 个内核样本，arena 3,132、Cgroups 56、Vfs::empty 15、file_view 0。有效首页 g61 一轮分别为 7,702、897、23、5、2。叶子采样不能识别所有上游调用者。不能把整个 arena 归到 VFS，或据此解释首页和复滚长停顿。此处样本与 [R2az 正式计时](common-kernel-r2az-20261222.md#4-windows-dev-的-firefox-复测)独立。

**待审查。** 优先考虑让已打开文件的普通操作和嵌套传输直接引用原打开文件描述及实际需要的凭据、限额、记账和资源。只有真实路径查找和特殊对象消费相应命名空间。逐项审核 FUSE、proc、设备、重试、别名、取消、文件大小限制与信号，保留真实 VFS 所有者。目标是删除临时 VFS 的构造和析构，不引入另一份上下文缓存。下一项区分实验是按调用来源记录临时 VFS 次数，另把浏览器长停顿中的就绪、运行、提交和设备返回对齐。本批未落地上述优化。

## 5. 复现与回退

正式 no_std Session 使用 release、4 vCPU。下表为 SHA-256。传输回归通过 [arm_session_smp.py](../../tests/abi/guest/arm_session_smp.py) 的 transfer 入口和对应 amd64 探针执行。独立诊断输入放在[本报告目录](common-kernel-r2ba-20261222/)，与 tests/abi/guest 中的 arm_probe.h、session_spawn.h、arm_probe_start.S 放入同一临时目录，以该目录作为 session_probes.HERE，调用 `build_probes(out, False, ('xt22','ua22','transfercost24','copyprobe24'), strip=True)`。ua22 的工作目录中 control 文件为 4,096 个 ASCII 字符 1。

| 产物或参数 | SHA-256 |
|---|---|
| ARM64 Session | `44186da4155c871dc06aeb9967c53de8ad017f9379eb6e741f1b61dee9414577` |
| amd64 Session | `4e84e02945ff5d9998916598941e14cc3ba04931135ee767c40c44f7bbda8089` |
| ARM64 session_transfer | `43d3942c985f7e112133b984da99338abe44b6e96411b2039a4beac9813cad9d` |
| amd64 session_transfer | `696a211a5850b5d63a1df8cb45aa7c932d90c093320df6211efa46365fe9c1c5` |
| xt22 0 | `411f2f30e4b2290cd0fcc4a89200f4e181bc86b93de86ecd60184a21ebfabac5` |
| ua22 0、1、2 | `7bd928bd08161d50ebe24a46965f4e8d0f692c397e43b23ea20b9185a9bc0f62` |
| transfercost24 | `4dea2202cee8d3f213a15c1ceaee084e2ff057c04dc7ce77e4ef899b7145b5b8` |
| copyprobe24 0–3 | `d0b870c3166db9a10fce51df3afe4bc13c3d56f0544ad84624282a8096d8245f` |
| Hosted KVM amd64-session | `d448a41c606e401c7db8cf5a04a4b0f0e217a6b89d3038f4084a9d9c720e71b0` |
| Hosted KVM session-splice | `88136556bb74c1a111ad4d48d007de5e00fcb83c4b319bfe885cfe27b0fbb6c4` |
| 历史 R2ax WHPX 采样镜像 | `9b2c096342f20121f80295bb481eac672de9716914a64d4334c3b1b7a2016454` |

本批 R3 文件传输回归通过。未覆盖双 ABI 全量 gVisor、各 Hosted 后端独立退化对照或 R2ba 浏览器性能。若出现重放、错写或任务退出无法回收，停止受影响实例、排空在途工作，按本报告开头的 R2az 配对点冷启动回放。R3 后续检查 futex 的当前地址访问和等待交接，R4、R6 仍需解释实际长停顿。
