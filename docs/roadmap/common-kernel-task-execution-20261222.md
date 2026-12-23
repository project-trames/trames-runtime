# 通用内核 · 以原任务为中心的执行模型切换

2026-12-22 · 架构切换与验收依据 · 基线 Runtime `ad225e56` · [总计划](common-kernel-native-execution-20261220.md) · [进度](../validation/common-kernel-native-progress.md) · [常驻 mm](common-kernel-mm-lifetime-20261221.md)

## 1. 决定和边界

**按 2026-12-22 项目所有者最新决定扩大切换范围。** 在同一工作树先把 R1–R6 仍依赖旧机制的生产入口及全部消费者迁走并删除，再集中构建和修复。单项受阻写明原调用者与缺口并继续其他项。禁止为中间产物跑分、采样调优、做浏览器配对或恢复旧路。第 5 节中的测量统一移到结构切换与正确性验证之后。候选 33 及以前的结果仅作历史记录。R7 保留原生差分与五端放行。

| 阶段 | 同一批切换和删除 | 保留的必要边界 |
|---|---|---|
| R1 | 执行权随原任务流转。删除重复等待导入、完成搬运和快照中的第二份可写状态 | 真实任务创建、替换和终结，原文件和进程资源 |
| R2–R3 | 将软件映射刷新、缓存和撤销依赖移出硬件与公共 ABI。核对当前、远端、外部后备与在途授权的回收 | 硬件真实失效、文件写回、软件翻译和异常修复 |
| R4 | 等待对象与调度登记同寿命，移除普通阻塞时的树节点申请与归还。计时条件改变后通知正在运行的原任务 | 真正的时间、设备服务、迁移、停机与最后执行者 |
| R5 | 两个 ISA 原地操作权威寄存器组，统一陷入后的继续、重新调度与观察点。删除冗余临时现场 | ABI 与编译器需要的 FP、SIMD、TLS、嵌套保护必须保留 |
| R6 | 共享 IRQ 按实际来源交付，移除无关网络通知、图形排空自旋和强制结束执行。核对文件、存储、显示和网络的完成、取消与回收 | 现有协议栈、设备转发、真实宿主资源调用，无新增驱动 |

**实施记录。** [候选 34 和 35 的删除清单与正确性回放](../validation/common-kernel-r2bb-20261222.md)覆盖上表入口。[R2bc](../validation/common-kernel-r2bc-20261222.md)继续删除旧板，补齐执行中控制通知、物理回收和设备生命周期。[R2bd](../validation/common-kernel-r2bd-20261222.md)把可恢复文件操作、跨页故障进度和 GPU 提交接入同一任务生命周期。[R2be](../validation/common-kernel-r2be-20261222.md)将 futex 桶竞争、取消和退出交给原任务与原表处理。[R2bf](../validation/common-kernel-r2bf-20261222.md)将未绑定唤醒、退出组与任务退出接到原登记，区分执行停止、真实退出及地址空间交接。[R2bg](../validation/common-kernel-r2bg-20261222.md)移交跨核迁移和检查点等待，设备队列接管文件写回、存储事务与对象生命周期。[R2bh](../validation/common-kernel-r2bh-20261222.md)将 Hosted 与 Guest 切到同一份任务内核栈，明确仍需独立存续的等待和请求。旧测量保留作历史对照，尚未完成产品级验收。

本批起始范围为**把 R1、R3、R4、R5 的执行接口和 R6 的文件工作入口作为一次切换。** 原先先迁完 R3 各调用族、再开始 R4 的顺序会让大量调用先适配待删除的执行接口。按项目所有者的决定，先把相关路径全部切换，最后才按调用族核对差分。R0–R7 的验收责任全部保留。R2bb 从 `6da3e566` 实施，已保留既有数据和可回放版本。缺失的对照从该版本独立重建，集中构建与验证在切换后进行。实际结果以[进度](../validation/common-kernel-native-progress.md)为准。

从已有任务、寄存器、文件和等待对象上删掉额外工作。所有后端复用同一个 syscall 实现、原 Linux 对象和原始 ABI 用例。解释器、原生函数、JIT、Hosted 硬件、Guest 双 ISA 全部在范围内。Hosted 保持默认，保留现有网络、设备转发和宿主驱动。Tramix、网络 v2 和新驱动均不在本次范围。

**切换单元是一次完整的任务生命周期。** 启动、同步调用、真实阻塞、事件早到、部分完成、信号、取消、迁核、复制或替换映像、退出和最后引用释放一起贯通。不得靠只改 getpid、memfd 或 futex 一个分支交付。用于区分机制的最小输入不决定生产实现范围。

## 2. 哪些结论成立

| 基线证据 | 可作出的决定 | 仍需证明 |
|---|---|---|
| [原任务句柄](../../crates/trames-session/src/process_tasks.rs)已管理 Process。[分派](../../crates/trames-session/src/process_dispatch.rs)在初始和新增任务构造 Work、worker_syscalls::Snapshot、Job。[队列](../../crates/trames-session/src/run_queue.rs)移动 Box，已有 futex_handoff_keeps_one_job_and_exit_retires_before_cpu_collection | 保留持久身份和已有唯一执行权。追踪哪些字段在 Process 与执行记录间迁移或出现两处可写值 | Job 大小无法证明每次交接复制了整个 Job。记录每任务构造次数、生命周期边界和热路径实际搬运 |
| [寄存器](../../crates/trames-session/src/registers.rs)已有 Local、Away、AwaitingImage。[执行线程](../../crates/trames-session/src/workers.rs)借用内存时移动 Box，能在本线程继续执行 | 保留单一寄存器组、未物化状态与直接返回，删除重复搬运前先核验编译产物 | 禁止凭类型名推断发生内存快照或寄存器全拷贝 |
| [R2ay](../validation/common-kernel-r2ay-20261222.md#2-工作量与版本差异分开核算)在 HVF 的 mapped-private 中 memcpy 占 36.24% 采样。旧版确认过 1,536 字节调用点。当前 Step 仍内联可选 PendingIo | 审计返回值与等待状态的寿命。让正常返回不按最复杂等待的大小传递结果 | 重测当前 release 的真实调用点。该比例不能代入解释器、WHPX 或 Firefox |
| [R2ba](../validation/common-kernel-r2ba-20261222.md#4-供审查的公共-vfs-开销)在 Hosted 调试测量中，创建一次读工作 308 次分配，完整零字节复制 953 次。Guest 合法零字节与 1 字节墙钟接近 | 删掉临时完整 VFS 的依赖。保留 run_inline、run_owned 已能直接完成的路径 | 尚未测每一次真实 read 的构造率。以真实系统调用分别核对各后端，分开计任务创建与后续每次调用 |
| [R2az](../validation/common-kernel-r2az-20261222.md#4-windows-dev-的-firefox-复测)十对 Guest PNG 吞吐高、环境冷启动慢。Debian Guest 五次均有长停顿 | 保留全部反例。固定 PNG 检查就绪到运行、上次依赖和下一次提交 | 不能把长停顿归给某一分配器、GPU 或 WHPX。需补不同呈现帧及原生同负载 |

## 3. 目标执行路径

| 场景 | 必要动作 | 要消除的工作 |
|---|---|---|
| 已运行线程的无等待调用 | 当前 CPU 进入公共入口，按需取得参数，完成策略、调用、返回与必要记账。无抢占、无信号时继续当前任务 | 等待对象的构造、按最大等待载荷复制、重新捕获资源、队列操作和额外内核线程 |
| 真实阻塞 | 在原对象上登记，复查条件。已满足就在当前 CPU 完成。否则原任务保留已受理的进度，发布等待并交出执行权 | 每次系统调用预建全部可能的等待、换一份文件描述、跨切换保留锁或用户指针借用 |
| 唤醒与调度 | 生产者让原登记进入唯一终态，按亲和性和策略将任务交给目标 CPU。当前 CPU 能继续就继续，空闲核按需通知 | 普通交接经过全局队列选择、无关队列扫描、同 mm 归还重建、Guest 请求宿主调度 |
| 已打开文件、常驻数据 | 沿原 fd 表取打开文件描述，按操作取得真实需要的凭据、限额、计费和后备。可立即完成就返回 | 构造临时 VFS、路径树、网络与 cgroup 根，因命令种类一律切到别的执行者 |
| 信号、跟踪、阻塞中的部分成功、exec 与退出 | 按现有语义在对应观察点导出完整状态。保留已经接受的资源、结果和偏移直到最终交付 | 重新按数字 fd 取对象、重新执行已提交前缀、旧唤醒进入下一次等待、恢复第二个调用副本 |

### 一份任务和一份等待

- 以现有 Handle、Process、Registers、Job 中各自已经正确的部分收敛。任务表管理身份与寿命，执行 CPU 独占运行现场，其他 CPU 只按对象协议访问公开状态。调度记录可以独立分配并长期保留，队列仅转移执行权。不能在整个 syscall 期间持有 Process 写锁，也不能为了消除一个结构复制再造一份 Task。
- 任务的 mm、文件表、fs、信号处理、凭据和命名空间按既有 clone、共享、拆分与替换语义持有。稳定身份、实时状态、进入时必须固定的值分开。继承或共享由原内核决定。保留 seccomp、审计、ptrace 改写和重启顺序。
- 返回结果只携带调用者尚需决定的动作及必要小值。同步结果能直接写回当前寄存器。阻塞的具体内容交给原任务现有在途位置或原异步对象，避免先构造 PendingIo 再复制到多个外层。单纯改成每次 Box 分配、巨型枚举换名字或挪成每 CPU 全量暂存均不合格。
- 同一线程当前可恢复的 syscall 与独立 AIO、io_uring、GPU 请求分开计数。后者可以有多个在途对象。按请求身份和等待代匹配完成，已提交操作延续到真实终态。完成、撤销、信号、超时、退出在原对象上争取一次终结权，锁外释放。先登记再复查，覆盖登记前、交出执行槽前、已休眠后三种唤醒。禁止把原子比较和等待登记拆出丢唤醒窗口。
- 短锁只保护必要状态变化。分配、缺页、外部调用、潜在最后析构与调度都在锁外。按每个新增同步点记录保护的不变量、锁序、持锁者被停调时的进展和反例。保留原内存序和真实撤销保护。

### 栈、现场与后端边界

**2026-12-23 的 [R2bi](../validation/common-kernel-r2bi-20261223.md) 更新 Guest 栈的物理驻留规则。** 每线程保留虚拟栈和两端保护页，创建时只驻留顶部一页。栈内缺页借 CPU 应急栈处理，只补已登记的栈页，保护页保持不可访问。任务切走后按原回收协议释放实际驻留的页和地址范围。CPU 应急栈不承载可挂起的任务调用。调试器单步请求属于本次用户执行，内部页表修复不消费单步，任务原有标志由原寄存器现场持有。

**2026-12-22 决定采用每 Linux 线程一份内核栈。** 以候选 45 为切换前基线。Hosted 与 Guest 共同使用 [TaskStack](../../crates/trames-shared/src/kernel_stack/task.rs)、[原线程](../../crates/trames-kernel/src/signal/io.rs) 和[同一分派](../../crates/trames-session/src/workers.rs)。此前文档中将全部内核调用留在 worker 或 vCPU 栈、阻塞时退出整条 Rust 调用链的规定由本节取代。

1. **归属。** 在发布任务前申请内核栈，失败沿原创建路径回滚。clone 和 fork 独立创建，exec 保留幸存线程的栈，其他线程撤销。线程表、proc、跟踪器保留的旧引用不得延长死线程的栈寿命。正在执行的栈必须切走后释放。CPU 栈负责启动、调度、空闲与必要的异常入口。
2. **进入。** 当前执行槽只向原任务授予一次运行权。普通用户执行、缺页、系统调用、涉及原对象的冷执行和退出清理都进入该线程的栈。当前任务连续执行期间不为每个 syscall 切栈。CPU 借出引擎、用户映射和本地作用域，收到结果前保持这些借用有效。
3. **睡眠。** 先登记原对象并复查条件。完成寄存器物化、撤下执行登记并结束本轮对 CPU 的借用后，可以带着原调用拥有的数据在栈上挂起。可跨核部分只持有能安全转移的自有数据。禁止跨等待保留锁守卫、CPU 局部引用、临时用户页借用或旧执行槽的指针。向其他线程只暴露已有唤醒登记，禁止交出指向栈帧的引用。
4. **恢复。** 唤醒只把原任务交回可运行队列，一次性结果仍由操作本身决定。接收 CPU 提供本次任务记录，先在原栈继续，再使用新的引擎和本地作用域。暂停和关闭一次分派要交还原操作，最终退出和 exec 清理旧线程要在释放栈前完成取消和析构。控制操作可短时借用已挂起的任务栈，不能误唤醒其调用。
5. **外部边界。** 异步 AIO、io_uring、GPU、外部设备完成和跨地址空间请求保留独立寿命。信号可观察的中断条件、超时、故障重试、已提交字节与部分完成仍按原 Linux 规则处理。禁止用睡眠状态替代请求身份，也禁止把普通 Guest 切栈、缺页和唤醒交给宿主处理。
6. **验证。** 覆盖保护页、内存不足、跨 CPU 和跨 worker、早到唤醒、持续等待、暂停、信号、取消、退出及栈复用。报告虚拟预留与物理驻留的差异。检查两种 ISA 的调用约定、用户 SIMD 和 TLS。挂起不代表所有历史进度结构都已消失，后续删除依据是逐个操作实际需要在栈外交给谁观察或持有。

| 后端 | 本地职责 | 公共契约 |
|---|---|---|
| 解释器、原生加速与 JIT | 指令执行、软 TLB、译码与代码失效、直通窗口和高地址退路、精确预算、必要寄存器物化 | 短调用留在当前宿主线程。按实际依赖清理软件 View，保留仍在使用的页寿命与别名协议。没有硬件 MMU 时仍须保障边界 |
| Hosted HVF、KVM、WHPX | 宿主执行线程、虚拟 CPU、授权映射、退出现场和真实等待 | 使用原任务及公共 ABI 入口，维持现有组合。不把 Linux 用户地址直接当宿主指针 |
| Guest ARM64、amd64 | 当前根、故障恢复、栈与特权入口、定时器、目标核通知、设备转发 | 已授权的内部动作不主动退出。休眠核唤醒、外部资源、硬件拦截和测量分账。现场删减前验证编译器隐式 SIMD、嵌套、信号、迁移、异步观察与隔离 |

## 4. 一次完成相关切换

下表为同一工作区的修改依赖。**不按行提交，不为中间状态恢复运行，不给新旧路径加开关。** 保留可重建基线，先移除旧签名并迁移全部调用方。全链修改和测试断言完成后集中编译与修复。已确认的错写、错误返回、隔离、死锁和丢唤醒优先处理。

| 修改范围 | 生产入口与删除责任 | 必须同时迁移的消费者 |
|---|---|---|
| 任务与执行权 | [process.rs](../../crates/trames-session/src/process.rs)、[process_tasks.rs](../../crates/trames-session/src/process_tasks.rs)、[process_dispatch.rs](../../crates/trames-session/src/process_dispatch.rs)、worker_syscalls.rs、workers.rs、run_queue.rs。按字段核对 Work、Snapshot、Job、Done 的读取、更新、失效和析构，删除无独立寿命的往返字段与重复捕获 | 初始创建、clone、fork、vfork、exec 成败、退出、父子等待、跟踪和最后回收。worker_syscalls::Snapshot 是资源集合，须与已删除的冻结内存快照区分 |
| 调用与等待 | [syscall_dispatch.rs](../../crates/trames-session/src/syscall_dispatch.rs)、[direct.rs](../../crates/trames-linux/src/direct.rs)、direct/accepted.rs、entry.rs。删除 Step 对 PendingIo 的按值承载和普通返回的等待搬运 | workers.rs 的 execute_deferred 与 [process_lifecycle_dispatch.rs](../../crates/trames-session/src/process_lifecycle_dispatch.rs) 的 execute 同时改。核对 run_queue 下 accepted、delivery、parked、domains，覆盖字节、文件、网络、管道、poll、epoll、AIO、io_uring、页、定时器、信号、GPU 和退出 |
| 文件对象 | [file_work.rs](../../crates/trames-vfs/src/file_work.rs)、[path_queries.rs](../../crates/trames-vfs/src/path_queries.rs)、proc_file.rs、proc_source.rs、storage.rs 五处临时 Vfs::empty 逐一迁出。保留真实 VFS 初始化 | 追完 file_ops、file_work/write、transfer_io、stream_transfer、memfd、tmpfs、mounts/watch、sysctl、proc、FUSE，以及 Linux 的 direct/file、direct/aio、direct/uring/actor_file、file_calls。嵌套传输复用原资源，保留真实路径解析、特殊文件、限额、SIGXFSZ、回写和设备阻塞 |
| 调度与访问 | [run_queue.rs](../../crates/trames-session/src/run_queue.rs)、run_queue/resident.rs、control.rs、preemption.rs、workers/resident.rs、[futex_entry.rs](../../crates/trames-session/src/futex_entry.rs)。移除普通交接对 Epoch 共享 ready 选择和无关唤醒的依赖，保留真正的停止协调 | 本地与远端发布、亲和性、公平性、优先级、空闲再平衡、提前期限、抢占、离线和最后任务。核对 slot 数组、掩码及真实硬件拓扑，消除人为任务限制。futex 私有与共享键、PI、重排、WAKE_OP、超时、地址复用和中断同步迁移 |
| 后端和封口 | [trames-engine](../../crates/trames-engine/src/lib.rs)、[解释器](../../crates/trames-interpreter/src/lib.rs)、JIT、宿主平台与 Guest 两个 ISA。同步修改 [检查器](../../scripts/check-session-completion.py)中绑定旧调用形式的断言 | 新断言证明共用分派、唯一终态、无普通挂起回交。用故意重新引入旧状态的负例证明检查有效。不得删除断言、放宽旧清单或以空对象恢复编译 |

基线复核可在 Runtime 根运行下列只读查询。结合 scripts/production-source.py 与实际配置区分测试及生产代码。重命名或静态搜索无结果都不能单独证明完成。

```sh
rg -n 'worker_syscalls::Snapshot |Work::<C> |Job::<C>::new|Done::<C> ' crates/trames-session/src
rg -n 'step\.io|Option<trames_linux::PendingIo>|syscall_dispatch::execute' crates/trames-session/src
rg -n 'Vfs::empty\(|FileWork::(new|from_vfs|run_inline|run_owned)\(' crates
rg -n 'Queues<|QueueLock<|\.ready\b|park_io\(' crates/trames-session/src/run_queue*
```

## 5. 如何决定切换成功

1. **冻结基线。** Runtime `ad225e56`，iPad `15aaf66b`、macOS `1f554201`、Linux `e2ccb62a`、Windows `7a9e6ced`、Android `39081b0d`。记录实际二进制哈希、特性、符号和输入。R2az 的浏览器、R2ay 的 memcpy、R2ba 的微测各自只作对应版本证据。从保留的版本补解释器、JIT 和硬件上缺失的同输入基线。每项先同版测噪声，用同机同后端前后配对。原生 Linux 另列。
2. **最小反例。** 对 getpid、常驻单字读、零与单字节复制、即时成功和真实阻塞的管道、同 mm futex 往返分别核对。无阻塞对照中执行框架附加的堆分配、完整等待载荷搬运、任务重建、临时 VFS 初始化及无关排队均为零。按事件计首次建立、重复操作、实际阻塞、恢复与回收，区分真实 Linux 操作自身的分配。增加无关线程、fd、映射和 CPU 数验证工作量。用真实等待、切换、丢弃和设备请求作非零正例。诊断构建与正式计时分开。
3. **集中构建。** 独立解析解释器、JIT、Hosted HVF/KVM/WHPX、混合产品和 no_std 双 ISA Guest 的生产依赖，核对 release 汇编、调用点和实际字节。运行 `python3 scripts/check-execution-boundaries.py` 与 `cargo run --quiet --locked --manifest-path tests/abi/kernel-std/Cargo.toml --target-dir target/std-audit -- --native-mm-clean`。保留硬件旧入口为零及软件后端的必要能力。
4. **集中回归。** 原 run_queue 的提前唤醒、延迟回调、原任务复用和退出用例必须保留行为断言。复用 [交接](../../tests/abi/guest/session_handoff.py)、[寄存器](../../tests/abi/guest/session_registers.py)、[撤销](../../tests/abi/guest/session_withdrawal.py)、[退出](../../tests/abi/guest/session_exit_audit.py)、[文件锁](../../tests/abi/guest/session_locks.c)、[传输](../../tests/abi/guest/session_transfer.c)与 R2ba 的 49 点比对、并发改权和取消。核对软件高地址、翻译撤销、真实文件与跨进程别名、资源回收、信号和错误次序。全量 gVisor 与五端产品按 R7 放行。
5. **产品反证。** 分别记录环境冷启动、Firefox 冷启动和已就绪后的页面阶段，固定 PNG、首页和可信滚轮保留五对交错启动及所有失败。按任务关联每次长停顿中的可运行、获 CPU、阻塞对象、上游依赖、提交、返回、窗口回执和实际不同帧。单项变快不豁免其他稳定退化。缺测维持 Hosted 默认。
6. **失败处理。** 正确性失败就保留输入并处理整类问题。未达到结构条件就沿原调用者继续删除。结构达标但性能不达标则查剩余成本，禁止回填旧框架。交付一份生产切换、删除清单、行为差分和配对引用。回退使用以上完整配对点冷启动，禁止在线双写。

**每次恢复或改序**重读总计划、本文件和常驻 mm 计划，更新全阶段进度。判断进度看已消失的生产职责、可重复差分和实际产品结果。新增文档、脚本、重命名和通过编译均不计作生产迁移。
