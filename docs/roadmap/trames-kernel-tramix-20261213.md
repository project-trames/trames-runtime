# Trames 通用内核迁移与演进方案

2026-12-13 · 设计提案 · 实现基线 `adb2d8f3`

**2026-12-20 起按[通用内核重构计划](common-kernel-native-execution-20261220.md)执行。** 先核对当前阶段和验证记录。下文的历史批次顺序和分支名仅供追溯，继续执行单一内核、Guest 内部自治、Hosted 全后端兼容及产品验收要求。

**2026-12-18 阶段记录**见[第 440 批提前自省](../validation/common-kernel-review-440-20261218.md)和[第 441–460 批实施计划](common-kernel-guest-devices-20261218.md)。Guest 在内核内完成线程交接，按地址空间管理硬件页表。宿主提供硬件、物理资源授权与外部设备。GPU 共用设备协议，按资源选择独显或统一内存路径。第 436 批的窗口验收和第 437–439 批的未完成项继续追踪。

**第 414 批后的主线**见[通用内核执行架构与性能计划](common-kernel-execution-20261217.md)。同一份生产内核已在四种 VM 后端运行。下一阶段以同机实测确认 Guest 的性能优势，保留原 Hosted 各执行后端，逐项清理旧实验内核。第 9 节的绝对体验目标和新计划的相对性能要求同时适用。

[第 416 批共享页写入采集](../validation/common-kernel-session-writes-20261217.md)已接入生产 Guest。E0、E1 部分完成。继续核对 Hosted 回退、首次提交、调度与 SIMD，E2 同时处理进程创建、回收和执行视图重建时的内存耗尽。

[第 417 批文件页与执行视图回收](../validation/common-kernel-session-reclaim-20261217.md)。空回收保留原快照，按淘汰代次撤销旧别名，最后一个物理引用释放时计数。三后端单核与四核共 18 次探针通过。2 GiB HVF 完成交互，1 GiB 仍出现套接字准入断言和并行视图复制时物理堆耗尽。E2 部分完成。

[第 418 批 fork 与首次写入](../validation/common-kernel-session-cow-20261217.md)。私有页在首次写入时分离，独占地址空间的硬件缺页在当前 CPU 完成。修复退出清零等待自身会合的问题。四核 WHPX 上 2,048 页稀疏写与全写的四阶段合计中位数分别由 47.3 / 46.8 降至 14.3 / 33.4 ms，全写中的首次写阶段由 2.1 增至 20.8 ms。最终版 Mac 同配五对中，Guest 的两种合计比 Hosted 低 47% 和 40%。2 GiB HVF 五对 Guest 新旧对照均通过 Firefox 交互与关机，但新版五对就绪都慢，中位数 5.20 → 6.56 s，未通过性能目标。1 GiB 子进程收到信号 9，应用失败。E1、E2 仍部分完成。

[第 419 批多任务首次写入](../validation/common-kernel-session-cow-actors-20261218.md)。原页只剩一个地址空间持有时，完整准入的多线程进程可以直接恢复写权。同时修复最后一个兄弟引用退出时重复转换共享页导致的内核崩溃。有共享任务且原页独占时，四核 WHPX 写 512 页从 28.81 降至 0.44 ms。须实际复制时，Mac 同配置 Guest 仍需 8.95 ms，Hosted 为 0.97 ms。1 GiB 的 fork 在分配 96 字节页计费对象时仍会整机退出。

[第 420 批低内存创建进程](../validation/common-kernel-session-fork-admission-20261218.md)。原 Session 在创建私有地址空间时按实际继承页和待建执行视图核算内存，失败可回滚并返回 ENOMEM。HVF、amd64 KVM、WHPX 单核与四核共 24 次探针通过。四核 HVF 下 1 GiB Firefox 两次均收到 SIGKILL，原连接均能响应且正常停机。2 GiB 全流程单轮通过。E2 的应用完成、回收开销和各分配点失败恢复仍待验证。

[第 420 批自省与 421–440 批目标](../validation/common-kernel-review-420-20261218.md)。相同 245 项 ARM64 gVisor 用例中，当前 Hosted 通过 238 项，Guest 通过 237 项，均跳过 7 项。Guest 另有 1 项多核退出等待超时。先修退出停顿，再推进低内存回收、多线程换页和旧板清理。

[第 421 批退出期间的内存请求](../validation/common-kernel-session-mm-retirement-20261218.md)。通用 Session 按仍在使用的地址空间交接请求。原超时用例在四核 HVF、KVM、WHPX 共通过 16 次，Hosted 通过一次，另有 197 项 ARM64 Guest 回归通过。

[第 422 批进程与线程生命周期](../validation/common-kernel-session-lifecycle-20261218.md)。生产 Session 接管进程、pidfd、等待和调度探针，HVF 通过 50 项，KVM 与 WHPX 各通过 48 项。原 gVisor 的 5 个线程用例在两种部署下显式启用后均通过，默认运行仍跳过。旧板独占 Rust 文件剩 112 个。

[第 423 批低内存追踪](../validation/common-kernel-session-pressure-trace-20261218.md)。四核 HVF 的 1 GiB Firefox 两次均因物理准入失败进入同步内存故障，第二轮与浏览器 PID 对应。每撤销一个映射别名检查约 30 和 48 个索引项，另有反复的干净缓存遍历。低内存应用仍未完成。

[第 424 批按失效地址回收](../validation/common-kernel-session-targeted-reclaim-20261218.md)。通用内核在原地址空间定向检查失效映射，分块登记并发撤销。2,049 个驻留页中一次撤销只查一个地址。四核 HVF 的 2 GiB 浏览器完成，1 GiB 仍因 SIGKILL 失败。

[第 436 批 Vulkan 结果写回](../validation/common-kernel-vulkan-reply-20261218.md)。首次写时复制能稳定复现一次取图执行两次。修复后 HVF、KVM、WHPX 的呈现用例均通过，Windows Dev 上两套 Firefox 各确认 10 次滚轮变色。哔哩哔哩首页均超出 150 秒时限，性能仍未达标。

[第 436 批 Wayland 共享文件竞争](../validation/common-kernel-wayland-retry-20261218.md)。公共显示桥保留待发消息和文件描述符，等待原资源释放后重试。独立用例在原镜像第 5 轮触发 errno 11 断连，修复后分别通过 48 和 512 轮。Firefox 的持续呈现仍需单独验收。

[第 436 批 WHPX Zink 与工作线程故障](../validation/common-kernel-zink-whpx-20261218.md)。两套发行版均在真实 GPU 上完成 GLES 着色器绘制与 256 像素读回。已将等待 GPU 后恢复的用户故障接回 Linux 信号路径。浏览器端到端性能仍未通过验收，保留 Hosted 默认部署。

[第 436 批 Windows Guest 原生窗口](../validation/common-kernel-whpx-desktop-20261218.md)。Alpine、Debian 在 WHPX 驻留环境中通过共享池扩容、WinUI 自动连接和 Vulkan 交换链确认。真实 Firefox 仍有断管和缺帧，两个发行版的 Zink 初始化均停在物理设备属性查询。尚未通过 Guest 桌面性能验收。

[第 436 批 Guest 窗口与交换链](../validation/common-kernel-display-device-20261218.md)。HVF、KVM、WHPX 均在同一个 XDG 窗口完成三帧共享内存和一帧 Vulkan 的离屏呈现。尚需同步共享池扩容、接入桌面产品的原生窗口和输入，并测量真实 Firefox。Hosted 保持默认。

[第 436 批共用显示桥](../validation/common-kernel-display-20261218.md)。原 VFS 显示桥已在四核 HVF、KVM、WHPX 上通过 Guest 内部设备测试，覆盖短写、背压、文件和管道传递。

[第 436 批窗口测量 · Hosted 基线](../validation/common-kernel-window-20261218.md)。WHPX 上 Alpine 和 Debian 分别匹配 10 次滚轮变色帧。哔哩哔哩首页首次滚动的页面回调为 3.12 和 8.45 Hz，最长停顿 1.58 和 2.38 秒。已测到交换链提交确认，尚缺物理显示、Guest 窗口与同机对照。

[第 435 批 Vulkan 提交与离屏读回](../validation/common-kernel-session-gpu-20261218.md)。四核 HVF、KVM、WHPX 的验收监控器通过计算调度、8 次批量提交、2,048 个值读回和跨窗口传输。HVF 项目版异步任务复查由 18 次降至 9 次。多请求合并、按依赖暂存、真实设备复位、窗口呈现和同机 Hosted 性能对照仍待验收。

[第 434 批发行版应用和描述符生命周期](../validation/common-kernel-session-apps-20261218.md)。四核 HVF 上，Alpine 通过 Docker 重启和网桥端口回读，Debian 通过 systemd、Firefox ESR 无窗口编辑保存、终端及系统重启读回。通用收包和成对描述符写回可在缺页后恢复。HVF 和 KVM 各通过 36 项命名空间及密钥环探针。HVF 另有 7 项 uevent 失败，旧板清理和桌面性能验收仍未完成。

[第 433 批通用卷恢复与单次磁盘请求](../validation/common-kernel-session-storage-20261218.md)。HVF 同镜像三次启动的磁盘请求由 13,362 降至 5,089，同步请求保持一致。KVM、WHPX 恢复通过。Firefox 新协议两轮就绪为 8.903 和 8.554 秒，仍慢于 Hosted。旧协议对照有一次退出超时，复测通过，保留追踪。

[第 432 批 Firefox 分段对照](../validation/common-kernel-session-phases-20261218.md)。HVF 两轮当前 Hosted 就绪均为 4.312 秒，Guest 为 8.496 和 9.608 秒。主要差距在建立浏览器会话。两端监视器改用 Release 设备库。迁移前 Hosted 两次在突发图片页出现子进程 SIGBUS。KVM 的 eventfd 写读在 16 对中有 14 对变慢。继续检查同步、写回和内核执行耗时，保留 Hosted 默认。

[第 431 批寄存器与 SIMD 交接](../validation/common-kernel-session-registers-20261218.md)。AArch64 移除 528B 临时 FP 复制与通用寄存器二次复制；amd64 接入内核魔数 `TRAMAVX1`、KVM/WHPX AVX 能力协商、纯 AVX1 YMM0–15 交接及每核 TLS MSR 缓存，修复 `fork` 后 `ptrace` 写入 COW 页误报 `EFAULT`，清理旧板 `lose_q31`/`clobber_q`/`lose_xmm14`。四核 HVF、非 AVX KVM、AVX/非 AVX WHPX 及原生 Linux 全部通过（含 YMM14/XMM14/Q31 三边界故障注入），HVF `getpid`/`gettid` 快 8.3%–9.4%，WHPX 开启 AVX 后 `getpid`/`gettid` 仍快 9.6%–10.2%。

[第 430 批同任务返回](../validation/common-kernel-session-returns-20261218.md)。统一分派继续处理系统调用，同任务在映射许可有效时复用已安装的用户页表。HVF、KVM 和 WHPX 四核各八对，getpid、gettid 和 eventfd 写读均加快。修复并发调试和读取 /proc 时任务退出引发的两处内核崩溃。Firefox 扩展关闭超时与跨部署性能仍待验证。

[第 429 批多任务写时复制](../validation/common-kernel-session-cow-readers-20261218.md)。已休眠的同地址空间任务无需逐页会合。覆盖并发读者、休眠重入、分配失败、独立进程隔离和恢复写权。

[第 428 批跨核撤销与文件缺页](../validation/common-kernel-session-withdrawal-20261218.md)。HVF、KVM、WHPX 通过跨核撤销和共享内存耗尽恢复。低内存时在排队前检查文件缺页，停止预取。Firefox 仍有进程终止和退出超时，保留 Hosted 默认。

[第 427 批迁核页表复用](../validation/common-kernel-session-migrating-tables-20261218.md)。同一地址空间可接手已脱离的页表及写入记录。HVF 十组迁核对照缺页中位数从 2,131 降到 567。并发活跃根与跨核撤销仍待完成，Firefox 性能门槛保留。

[第 426 批文件驻留与 Firefox](../validation/common-kernel-session-file-residency-20261218.md)。通用 ELF 装入复用私有文件映射。HVF 四核 1 GiB 连续五次完成，2 GiB 完成但启动和解码耗时回退。三种硬件后端通过文件启动、映射和压力用例。保留 Hosted 默认部署。

[第 425 批任务准入与回收](../validation/common-kernel-session-task-recovery-20261218.md)。修复内存耗尽后关闭会话时的集中分配崩溃和父进程写栈失败。HVF、KVM、WHPX 的两项回归均通过。512 MiB 首轮回收后的可用内存差额从约 41 MiB 降到 312 KiB。连续两轮创建数量仍差一个，1 GiB Firefox 仍被杀。

**第 290 批后的实施顺序**按[现有 Hosted 内核 no_std 移植计划](hosted-kernel-nostd-20261216.md)执行。先跨整个 Hosted 内核按依赖类别迁移，锁与等待单独审查，暂停在 Guest 独立扩展 Linux 语义。第 4 节的单一状态所有权和第 9、10 节的验收要求继续适用。

**首批进度**见 [M0 测量与 M1 内核抽取记录](../validation/common-kernel-20261213.md)。`9e7d5f2e` 的 Hosted 构建已复用任务身份、CPU 分配、定时器计算和 futex 完成状态。关闭默认特性可单独构建这部分 `no_std` 库。Guest 特权入口与内核 SIMD 对照仍在后续阶段。

**第二批进度**见 [普通 futex 等待与硬件缺页](../validation/common-kernel-waits-pages-20261213.md)。`f10a857f` 统一了普通等待的参数、时间和比较规则。WHPX 与 KVM 的 4 KiB 缺页从同一个 Frame 取得存储和写记录，Windows Dev 已拆分共享页导入锁。页来源、页表更新和等待队列仍由 Hosted 路径持有。M0 的呈现时间线和 M2 的完整撤销验证尚未完成。

**第三批进度**见 [WHPX 共享页登记与缺页并发](../validation/common-kernel-whpx-windows-20261213.md)。Windows `2dff8c3` 在准备普通 4 KiB 后备页时释放页表分块锁，按 64 KiB 区间登记符合条件的共享存储，仍按页授权和撤销。首次滚动诊断区间内，导入登记从 27,728 次降至 2,183 次。下一步要把剩余停顿与呈现、地址空间暂停对齐，并验证稀疏占用和并发撤销。这批沿用 Hosted，尚未测量 Guest 内核的收益。

**第四批进度**见 [Firefox、WinUI 帧确认与暂停时间线](../validation/common-kernel-presentation-20261213.md)。Windows `b367104` 实测首次与重复滚动的帧确认频率中位数为 14.62 和 44.60 Hz。14 次长停顿合计 9.59 秒，其中 6.35 秒未被已排队帧或长暂停覆盖。下一步沿 Firefox 提交、Wayland 场景就绪与宿主取帧继续对齐，并区分进程调度和同一地址空间的暂停。M0 仍缺实际显示与原生输入的端到端验证。M2 增加了稀疏区间回收与重新导入竞争测试，仍需跨执行器撤销对照。

**第五批进度**见 [通用 futex、抢占与 JIT 映射验证](../validation/common-kernel-futex-preemption-20261213.md)。共享等待队列、PI 交接、调度属性与抢占决策已通过双 ABI 的 Hosted 测试和无标准库构建。ARM Linux 原生 JIT 接入统一的缺页准入，24 项定向测试通过。Windows Dev 五次回放首次 / 重复滚动的 rAF 中位数为 19.27 / 52.92 Hz，仍有 13 次超过半秒的停顿。接下来继续对齐 M0 的提交前时间线，补 M2 硬件后端的同组撤销验证。M3 的任务停放、唤醒投递与外部资源仍依赖 Hosted。

**第六批进度**见 [统一变更区间与跨执行器撤销](../validation/common-kernel-revocation-20261213.md)。两个架构的硬件页表复用变更块和叶项筛选，JIT 复用区间合并。HVF 的 4 KiB 缺页也已使用统一准入。同一份撤销用例在解释器、原生函数、ARM64 JIT、amd64 KVM、WHPX 和 HVF 上通过。M2 仍需把各执行器的并发、共享页、截断与额度测试统一到同一组操作，并验证 ARM64 KVM。M0 的提交前时间线仍待测量。

**第七批进度**见 [共享页首次写入与 COW 额度验证](../validation/common-kernel-residency-20261213.md)。通用层接管驻留和 COW 准入。修正了可写共享页仅仅读取就被提前标脏的问题。七条执行路径通过同一组共享别名、截断、额度拒绝与四线程同页写入测试，ARM64 KVM 已覆盖 SMCCC 和 MMIO。M2 还需验证持续可写时的脏页发布与并发撤销，M0 仍需追踪提交前停顿。

**第八批进度**见 [共享写授权保留期间的脏页提交](../validation/common-kernel-dirty-20261213.md)。amd64 KVM 与 WHPX 共用写授权和硬件脏位收集。在两个文件、三个映射的 64 轮交接中，33 轮只读均无误报，31 轮写入仅发布目标文件。通用层已接入稀疏脏页位图。大位图空轮次的开销明显下降，每 64 页均匀写一页时仍有小幅回退。页表扫描、并发撤销对照和 Firefox 提交前的停顿仍待验证。

**第九批进度**见 [Firefox 提交、Wayland 取帧与重复滚动](../validation/common-kernel-scene-20261213.md)。三次 Windows Dev 采样中，2,196 个确认帧均能按窗口版本关联到提交时间。11 次长停顿合计 8.87 秒，提交到入队仅覆盖 46 ms。计入帧等待、长暂停和图片响应结束到回调的时间后，仍有 4.88 秒未覆盖。M0 下一步要拆分提交前的运行、调度和同一地址空间的暂停，区分回顶跳转和连续滚动。M2 仍需跨执行器的并发撤销对照。

**第十批进度**见 [并发撤销与只读页丢弃](../validation/common-kernel-concurrent-20261213.md)。软件访问者、旧页回收条件和硬件映射变更历史已迁入无标准库的执行层。七条路径通过同一组四线程测试，修复了只读匿名页丢弃后恢复写权限需要收回全部视图的问题。JIT 仍在收回视图后修改映射。M2 尚需核对持续写授权下的重复记账，M0 的提交前停顿仍待归因。

**第十一批进度**见 [ARM64 KVM 与 HVF 共用地址空间](../validation/common-kernel-arm-space-20261213.md)。两端共用 TTBR0 同步、写授权维护、TLB 确认和回收流程。SMCCC 和 MMIO 分别通过 16 项硬件测试和 1 项共享撤销测试，HVF 在 12 个 vCPU 上通过 96 轮并发修改。修正了单页与稀疏映射的回收用例。ARM64 和 JIT 持续写授权的发布开销、M0 的提交前停顿与 M3 的任务生命周期迁移仍待处理。

**第十二批进度**见 [ARM64 与 JIT 的共享写授权复用](../validation/common-kernel-writer-masks-20261213.md)。原生 JIT 已复用硬件写授权表。稳定、无别名的共享写授权按位图字重新登记，512 页和 4,096 页的合成登记与提交合计耗时均下降约 34%。七条执行路径通过持续写、降权和恢复测试。ARM64 和 JIT 仍会保守发布，未测到浏览器收益。接下来迁移 M3 的任务亲缘关系、退出及等待所有权，继续保留 M0 未归因项。

**第十三批进度**见 [线程身份、组退出与子进程等待](../validation/common-kernel-lifecycle-20261213.md)。父子关系、线程组退出和等待选择已进入通用内核。修复了非主线程 exec 后旧执行者可能提前完成新线程 CPU 迁移，以及 waitid 错认当前进程组的问题。接下来优先统一 M3 的同步接口和显式等待协议。

**第十四批进度**见 [内核互斥、停放与交接验证](../validation/common-kernel-sync-20261213.md)。Session 的任务与地址空间已共用准入复查流程，通用内核的独占交接协议在 macOS 和 Linux 各通过 50 轮并发复测。Guest 内部同步不依赖宿主锁的约束见[同步与互斥锁](#guest-内核同步与互斥锁)。M4 仍需将独占交接接入 Guest 调度器。

**第十五批进度**见 [信号队列、处理动作与等待](../validation/common-kernel-signals-20261213.md)。信号选择、临时屏蔽字、备用栈和等待规则已在 Hosted 与无标准库构建中共用。修复了同步异常覆盖同号 POSIX 定时器通知的问题。下一步继续迁移 M3 的定时器状态和到期处理，将读钟、投递与调度器唤醒留给部署适配层。

**第十六批进度**见 [定时器、到期队列与进程清理](../validation/common-kernel-timers-20261213.md)。POSIX 和间隔定时器共用状态转换，墙钟和 CPU 时钟各自使用通用到期队列。修复了过期的绝对时间丢失周期相位、进程清理后恢复写回仍能发布旧定时器的问题。下一步进入 M3 的文件描述符表，从编号预留、提交、撤销和复用后的对象身份开始。

**第十七批进度**见 [FD 表、编号复用与原对象身份](../validation/common-kernel-files-20261213.md)。通用 FD 表已接入 VFS。编号预留和发布、dup、fork、执行时关闭、传递与回收共用一份无标准库实现。修复了清空文件表时丢失预留、io_uring 覆盖并发打开的 FD、已退出的文件表接收新资源等问题。下一步迁移打开文件描述（OFD）的共享偏移和状态标志。

**第十八批进度**见 [共享文件偏移与状态标志](../validation/common-kernel-ofd-20261213.md)。通用文件模块接管 OFD 偏移预留、提交和取消、定位以及原子状态位。修复了异步磁盘读可重复占用同一偏移、VFS 的 F_SETFL 在权限检查后重新查询 FD 和接受 O_PATH 的问题。下一步统一普通读写与文件间复制的范围检查、文件大小限制和短写恢复规则。

**第十九批进度**见 [文件范围、复制限额和短写恢复](../validation/common-kernel-file-io-20261213.md)。普通读写、FUSE、文件间复制和流式传输已共用范围与权限规则。修复了 copy_file_range 在内部分块边界多发 SIGXFSZ、源 EOF 掩盖目标限额以及异步磁盘读取遗漏溢出检查的问题。下一步迁移 POSIX 与 OFD 字节区间锁、flock 和等待冲突判断。

**第二十批进度**见 [文件锁、等待图和重复恢复](../validation/common-kernel-locks-20261213.md)。通用文件模块接管 POSIX 与 OFD 区间锁、flock 和 POSIX 死锁检测。修复了已完成的等待被重复执行、旧快照触发虚假死锁和三处文件偏移边界错误。下一步统一 openat 与 openat2 的打开标志、路径解析约束和错误顺序。

**第二十一批进度**见 [打开参数、目录边界与 io_uring 恢复](../validation/common-kernel-open-20261213.md)。普通系统调用与 io_uring 共用打开参数和路径约束，VFS 和 FUSE 共用符号链接目标展开。修复了绝对路径的 IN_ROOT 请求在目录 FD 复用后打开其他目录中的文件，以及标志处理和错误顺序的偏差。下一步迁移文件访问权限、POSIX ACL 与创建继承规则。

**第二十二批进度**见 [文件访问权限、POSIX ACL 与创建继承](../validation/common-kernel-permissions-20261213.md)。通用文件模块接管权限位、ACL 掩码与继承、SGID 和粘滞目录规则。修复了设置 ACL 的标志检查、错误顺序和 Linux HostFS 命名项顺序问题。下一步统一 chown 的授权与文件属主或内容变化时的特权撤销，覆盖普通存储和 FUSE。

**第二十三批进度**见 [属主变更与特权撤销](../validation/common-kernel-chown-20261213.md)。普通文件、套接字和 FUSE 共用属主授权。写入、截断与 chown 按原文件组判断 SGID。前一批的 18 项原生对照从 8 个差异降至 0。下一步迁移任务凭据、文件能力记录与 exec 时的权限转换，覆盖用户命名空间、no_new_privs 和共享凭据视图。

**第二十四批进度**见 [任务凭据、文件能力与 exec](../validation/common-kernel-credentials-20261213.md)。任务身份转换、文件能力记录和 exec 权限计算进入通用内核。UID、GID 与文件身份转换的 334 项原生对照全部一致。下一步迁移用户命名空间的映射、授权和 setgroups 策略，处理 gid_map 首次发布与禁止补充组变更的竞争。

**第二十五批进度**见 [用户命名空间映射与补充组权限](../validation/common-kernel-userns-20261213.md)。通用内核负责映射、层级授权和 setgroups，GID 表与补充组策略一起原子发布。36 组原生对照从 9 组差异降至 0。下一步迁移命名空间配额与祖先计费，统一 proc 和 pidfd 的跨任务访问检查。

**第二十六批进度**见 [命名空间配额与跨任务访问](../validation/common-kernel-inspection-20261213.md)。通用内核按原始创建者计入祖先额度，统一 proc 与 pidfd 的跨任务访问规则。8 组原生对照修复了 4 组 pidfd 越权。下一步迁移嵌套 PID 的分配、双向查找与引用回收，保留根命名空间直接映射。

**第二十七批进度**见 [嵌套 PID 的双向查找与回收](../validation/common-kernel-pid-maps-20261213.md)。通用内核负责嵌套 PID 发布、双向索引和身份回收。4,096 项表的反查成本显著降低，维护反向索引增加了创建和回收开销。根路径仍直接映射。修复了已经被拒绝的 pidfd setns 请求仍等待挂载锁的问题。下一步统一普通命名空间描述符和 pidfd 的 setns 准入，验证多项变更失败时的回滚与等待恢复。

**第二十八批进度**见 [命名空间切换与真实资源共享](../validation/common-kernel-setns-20261213.md)。通用内核统一 setns 授权，在 unshare 时区分线程组、信号处理表和地址空间。22 组 setns 和 36 组 unshare 对照符合原生结果，修复了旧版的 16 组误拒绝。下一步迁移 clone 与 clone3 创建准入，消除 Session 独有的标志组合和资源共享规则。

**第二十九批进度**见 [clone、clone3 与任务名额](../validation/common-kernel-clone-20261213.md)。通用内核负责创建参数、资源共享选择、子寄存器初始化和任务名额。按 Linux 普通用户和 root 各 27 项结果修正了 IPC 命名空间与信号量撤销表冲突的错误顺序。下一步迁移 vfork 和 exec 的完成通知，统一等待登记、完成复查和子 PID 的保留期。

**第三十批进度**见 [vfork、exec 与本地完成通知](../validation/common-kernel-completion-20261213.md)。通用内核负责完成发布、等待登记与复查、调试暂停后的恢复条件以及 vfork 子 PID 引用。Guest 本地广播和可睡眠互斥锁共用等待链表，实际短锁和调度器接入仍在 M4。下一步迁移 rseq 的注册、抢占与迁移事件，以及等待用户页之后的恢复进度。

**第三十一批进度**见 [rseq 注册、抢占和跨页恢复](../validation/common-kernel-rseq-20261213.md)。两种部署共用每线程注册和恢复进度。已映射内存上的抢占恢复、临界区中止和注销注册均未观察到堆分配。下一步迁移进程资源限制、CPU 时间超限信号和 prlimit 的跨页恢复。

**第三十二批进度**见 [进程资源限制与跨页交换](../validation/common-kernel-limits-20261213.md)。进程限制、CPU 超限信号、跨进程授权和按 UID 判断任务额度的策略已进入通用内核。prlimit 与 rseq 共用短结构跨页游标。下一步迁移任务用量统计、times、getrusage 与健壮锁链表查询。

**第三十三批进度**见 [任务用量和可恢复的元数据查询](../validation/common-kernel-query-20261213.md)。任务 I/O 记账、用量合并和三种元数据查询已共用无标准库实现。下一步统一线程组成员退出、身份变更和用量归集，核对非主线程 exec 时迟到的退出。

**第三十四批进度**见 [线程组退出身份与用量归集](../validation/common-kernel-accounting-20261213.md)。修复迟到的旧组长单步退出误删接管线程的问题。通用线程组在移除成员时归集用量，完整子进程快照只遍历一次。接下来拆开组锁内的中断目标选择和锁外的后端通知。

**第三十五批进度**见 [线程组中断目标和锁外通知](../validation/common-kernel-interrupts-20261213.md)。线程组按原任务保存可替换的中断目标，实际通知与后端句柄释放均离开组锁，迁移或终止先于绑定时补发请求。下一步迁移 membarrier 命令、执行槽登记和确认协议。

**第三十六批进度**见 [Linux 内存屏障的登记与完成](../validation/common-kernel-barrier-20261213.md)。membarrier 的命令、选域、参与者登记和最后一次确认已进入通用内核。下一步迁移执行租约的准入、中断绑定和映射暂停恢复。

**第三十七批进度**见 [执行租约与映射暂停恢复](../validation/common-kernel-execution-20261213.md)。准入、中断绑定和映射交接已共用执行租约，修复了暂停升级后提前撤销退出标志的问题。下一步迁移暂停期间的内存视图所有权与等待协议。

**第三十八批进度**见 [映射视图的归属和单次分发](../validation/common-kernel-handoff-20261213.md)。视图交接已共用可恢复状态，检查点按原顺序线性分发视图。下一步合并调度器中重复的空闲槽选择规则，减少就绪任务堆积时的扫描。

**第三十九批进度**见 [就绪任务、唤醒与抢占目标](../validation/common-kernel-ready-20261213.md)。执行槽选择、就绪竞争和加权派发已共用通用策略。候选槽全部确定后无需扫描剩余任务。下一步迁移空闲唤醒与维护任务的执行权分配。

**第四十批进度**见 [空闲唤醒与维护任务选举](../validation/common-kernel-wake-20261213.md)。唤醒对象与维护任务执行者由通用内核选择，只有可能改变唤醒决定时才读取外部状态。下一步迁移阻塞任务的期限索引、重新登记与超时归还。

**第四十一批进度**见 [阻塞任务与期限索引](../validation/common-kernel-parked-20261213.md)。阻塞任务共用稀疏期限索引和登记快照，原有三棵事件统计树由队列计数替代。下一步优化暂停地址空间时的任务收回，保留无关任务的登记和期限。

**第四十二批进度**见 [暂停时保留其他任务的登记](../validation/common-kernel-capture-20261213.md)。调度器按原执行域收回任务，未暂停的等待者保留登记和期限。下一步统一检查点就绪通知、领取、归还和退役的状态。

**第四十三批进度**见 [映射暂停升级后的检查点通知](../validation/common-kernel-checkpoint-20261213.md)。检查点的发布和领取使用共用状态，修复映射暂停升级后完整返回可能缺少通知的问题。下一步迁移关联地址空间的传递暂停规则，避免无关地址空间的反复扫描。

**第四十四批进度**见 [地址空间的传递暂停范围](../validation/common-kernel-dependencies-20261213.md)。通用内核只为需要共同提交的地址空间计算暂停范围，长链按需建立临时索引。下一步统一父进程与调试者等待子任务的登记、原对象身份校验和撤销。

**第四十五批进度**见 [子任务身份与父进程等待登记](../validation/common-kernel-child-members-20261213.md)。自然子进程与调试等待共用登记表，撤销和改号核对原对象。下一步迁移 wait4 和 waitid 的结果保存、分段写入和恢复。

**第四十六批进度**见 [子进程等待结果与缺页恢复](../validation/common-kernel-wait-output-20261213.md)。wait4 和 waitid 共用固定大小的输出状态，成功写入的片段不会因缺页重放。下一步继续迁移进程生命周期中的子进程通知和退出处理。

**第四十七批进度**见 [被调试子进程的退出交接与通知](../validation/common-kernel-child-exit-20261213.md)。调试退出交接、命名空间回收条件和通知顺序进入通用内核，单次 pidfd 通知无需额外分配。下一步开始拆分网络边界，先迁移套接字地址、选项和额度。

**第四十八批进度**见 [套接字 ABI 和命名空间配额](../validation/common-kernel-socket-abi-20261213.md)。两种网络后端与独立内核共用地址编解码、关闭选项和配额，下一步处理消息辅助数据和超时。

**第四十九批进度**见 [接收辅助数据和超时](../validation/common-kernel-recv-control-20261213.md)。通用内核编码 IP 收包辅助数据、时间戳和超时，调用方提供固定临时空间。下一步迁移发送控制消息解析和短传输进度。

**第五十批进度**见 [消息收发进度与发送参数](../validation/common-kernel-message-progress-20261213.md)。短传输、等待后重试、发送控制消息和网络命名空间参数进入通用内核。下一步统一批量消息发布与等待。

**第五十一批进度**见 [批量消息传输与长度写回](../validation/common-kernel-message-batch-20261213.md)。普通调用、IP 和 Unix socket 共用报文提交与重试条件。下一步统一套接字等待和超时后的写回。

**第五十二批进度**见 [套接字等待和超时写回](../validation/common-kernel-socket-wait-20261213.md)。统一套接字等待条件，修复宿主接手的部分接收超时后丢失输出缺页。下一步迁移 Unix socket 凭据与描述符辅助数据。

**第五十三批进度**见 [Unix 套接字凭据与描述符](../validation/common-kernel-unix-control-20261213.md)。统一控制消息解析和编码，限制描述符暂存空间。下一步迁移 Unix 流与数据报队列。

**第五十四批进度**见 [Unix 通道与流短读](../validation/common-kernel-unix-channel-20261213.md)。迁移通道的收发、关闭、流控与就绪判断，短读改用队首偏移。下一步接入跨接收队列的发送额度和原子唤醒。

**第五十五批进度**见 [Unix 数据报发送额度与跨队列唤醒](../validation/common-kernel-datagram-budget-20261213.md)。共享发送额度与来源快照，跨队列退还额度使用原子通知。下一步收拢进程关系和 PID 复用时的清理。

**第五十六批进度**见 [进程关系与 PID 复用](../validation/common-kernel-family-graph-20261213.md)。进程关系、孤儿进程组判断和命名空间退出依赖迁入通用内核，修复复用 PID 后残留的反向索引。下一步迁移 amd64 线程基址操作和关机准入。

**第五十七批进度**见 [amd64 线程基址与 Guest 关机请求](../validation/common-kernel-tls-power-20261213.md)。无标准库构建接入 arch_prctl 和关机请求的准入规则。下一步验证通用内核最终链接和独立执行。

**第五十八批进度**见 [通用内核独立链接与执行](../validation/common-kernel-kernel-link-20261213.md)。两个无标准库目标均已链接并执行单线程内核事务。M3 尚需继续统一外部资源等待和产品行为验收，未进入 VM 特权级切换。

**第五十九批进度**见 [操作等待与挂载就绪](../validation/common-kernel-operation-20261213.md)。命名空间和 seccomp 安装共用可恢复操作，挂载就绪查询不再占用事务锁。M3 继续迁移外部资源语义。

**第六十批进度**见 [终端行规程与回显背压](../validation/common-kernel-terminal-20261213.md)。独立内核可处理 PTY 行编辑和流控。M3 仍需接管外部输出进度与等待。

**第六十一批进度**见 [控制台输出进度](../validation/common-kernel-console-output-20261213.md)。外部输出的缓冲与进度一并移交，短写、失败交还与恢复使用同一未送达后缀。M3 继续统一终端控制和等待。

**第六十二批进度**见 [终端控制与多行可读字节](../validation/common-kernel-terminal-control-20261213.md)。终端属性查询、队列清空和 FIONREAD 计数进入文件内核。M3 下一步覆盖管道和 FIFO。

**第六十三批进度**见 [管道与 FIFO](../validation/common-kernel-pipe-20261213.md)。文件内核接管管道事务、容量预留、FIFO 握手和就绪判断。M3 下一步移除剪贴板管道跨宿主调用的持锁区。

**第六十四批进度**见 [剪贴板管道与设备通知](../validation/common-kernel-clipboard-20261213.md)。剪贴板管道中继在外部读写前释放管道锁，等待对应描述符唤醒。M3 接续 epoll 的准入与事件交付。

**第六十五批进度**见 [epoll 准入与边沿交付](../validation/common-kernel-epoll-20261213.md)。就绪策略和交付准入移入文件内核。无竞争准入不调用条件变量，M3 接续定时器及事件描述符。

**第六十六批进度**见 [周期计时与事件计数](../validation/common-kernel-event-timer-20261213.md)。文件内核统一 timerfd、eventfd 和周期到期后的等待规则。M3 接续信号队列的同步和领取。

**第六十七批进度**见 [信号队列与解除屏蔽](../validation/common-kernel-signal-mailbox-20261213.md)。通用内核接管线程和进程信号队列的同步。M3 接续信号处置表、处理器领取与失败恢复。

**第六十八批进度**见 [信号处置表与 exec](../validation/common-kernel-sighand-20261213.md)。处理器领取与失败恢复采用通用处置表，修正 exec 后残留的忽略信号字段。M3 接续 amd64 信号帧与寄存器恢复。

**第六十九批进度**见 [amd64 信号帧与跨页恢复](../validation/common-kernel-amd64-signal-frame-20261213.md)。无标准库内核可构造和恢复 amd64 信号帧，跨内存视图保留已接受的输入。M3 接续 AArch64 信号帧和扩展寄存器。

**第七十批进度**见 [ARM64 信号帧与标量恢复](../validation/common-kernel-arm64-signal-frame-20261213.md)。统一帧构造与标量恢复，扩展记录直接写入最终缓冲区。M3 接续 ARM64 向量和矩阵恢复。

**第七十一批进度**见 [ARM64 向量和矩阵恢复](../validation/common-kernel-arm64-vector-restore-20261213.md)。扩展记录扫描与向量恢复保留读进度。M3 接续信号帧恢复的任务锁边界。

**第七十二批进度**见 [信号帧恢复与取消](../validation/common-kernel-frame-slot-20261213.md)。任务短锁只保护帧所有权和代际。M3 接续 ARM64 返回阶段和备用栈恢复。

**第七十三批进度**见 [ARM64 信号返回](../validation/common-kernel-arm64-sigreturn-20261213.md)。同步和可暂停的信号返回共用一个状态机。M3 接续两种 ABI 的 rseq 修正和处理程序入口。

**第七十四批进度**见 [信号处理程序入口与 rseq](../validation/common-kernel-signal-handler-20261213.md)。两种 ABI 共用 rseq 修正和信号写帧流程。M3 接续 futex 唤醒交付。

**第七十五批进度**见 [futex 唤醒交付](../validation/common-kernel-futex-dispatch-20261213.md)。通用内核处理原始票据、目标分组和失效交付。M3 接续 Apple 首次获取票据锁的分配。

**第七十六批进度**见 [Apple futex 锁和分片](../validation/common-kernel-apple-futex-20261213.md)。消除 Apple 首次访问票据锁的分配，隔离相邻队列。M3 接续任务唤醒回调和信号选择。

**第七十七批进度**见 [信号唤醒重入和成员选择](../validation/common-kernel-signal-wake-20261213.md)。执行器唤醒回调离开绑定锁，普通信号省去全组快照。M3 接续进程组与会话规则。

**第七十八批进度**见 [进程组与会话](../validation/common-kernel-job-membership-20261213.md)。通用内核决定进程组和会话变更，发布前校验原进程身份。M3 接续停止代次和调试器恢复。

**第七十九批进度**见 [调试器停止代次](../validation/common-kernel-ptrace-stop-20261213.md)。调试器继续请求只放行原先观察到的停止代次。M3 接续调试器的监听和中断协议。

**第八十批进度**见 [调试器监听与中断](../validation/common-kernel-ptrace-listen-20261213.md)。通用内核处理监听前后的组停止和中断竞争。M3 接续调试器复制用户数据时的任务锁边界。

**第八十一批进度**见 [调试器用户复制](../validation/common-kernel-ptrace-copy-20261213.md)。调试器写入在锁外复制，提交前检查原停止对象。M3 接续跨进程内存传输。

**第八十二批进度**见 [跨进程内存传输](../validation/common-kernel-process-vm-20261213.md)。进程间和本地复制共用传输进度与 ABI 校验。M3 接续传输期间的调用方缺页等待。

**第八十三批进度**见 [跨进程复制与调用方缺页](../validation/common-kernel-process-buffer-20261213.md)。跨进程传输保留调用方缺页前的输入与输出进度。M3 接续向量导入和同一地址空间的等待。

**第八十四批进度**见 [向量导入与本地复制恢复](../validation/common-kernel-process-import-20261213.md)。向量导入和同地址空间读写可等待原页，完成导入后才查找目标。M3 接续目标进程的缺页与退出。

**第八十五批进度**见 [目标页等待与退出](../validation/common-kernel-process-target-20261213.md)。跨地址空间复制遇到目标缺页时等待补页或原地址空间退出，恢复后只提交剩余部分。M3 接续 futex2 等待协议。

**第八十六批进度**见 [futex2 系统调用入口](../validation/common-kernel-futex2-entry-20261213.md)。通用内核接管 futex2 等待、唤醒与重排，按 Guest 架构解析地址。M3 接续传统 futex 的缺页恢复。

**第八十七批进度**见 [传统 futex 的缺页恢复](../validation/common-kernel-futex-entry-20261213.md)。普通 futex 等待与队列操作和 futex2 共用任务恢复路径。M3 接续优先级继承锁的交接。

**第八十八批进度**见 [PI 锁交接与缺页](../validation/common-kernel-pi-handoff-20261214.md)。优先级继承锁的交接现在能跨缺页保留进度，并核对超时后的锁字。M3 接续睡眠时钟和缺页恢复。

**第八十九批进度**见 [睡眠参数与统一挂起入口](../validation/common-kernel-sleep-entry-20261214.md)。通用内核导入睡眠参数，睡眠、futex 与 arch_prctl 共用每个任务的挂起位置。M3 接续睡眠中断与信号交付。

**第九十批进度**见 [信号交付与睡眠中断](../validation/common-kernel-signal-output-20261214.md)。睡眠中断在通用内核保留剩余时间和写回位置。信号交付在锁外调用资源与缺页提供者，取消时禁止恢复已撤销的任务。M3 继续统一等待协议。

**第九十一批进度**见 [子进程与信号等待协议](../validation/common-kernel-accepted-waits-20261214.md)。通用内核接管可恢复调用的执行权、订阅替换、撤销和结果复读。子进程及信号等待已接入。M3 继续统一中断后重启规则。

**第九十二批进度**见 [信号中断后的系统调用重启](../validation/common-kernel-interrupted-syscalls-20261214.md)。通用内核统一信号中断返回及重启规则，修复无超时传统 futex 等待被中断后的寄存器恢复。M3 继续清理重复分派。

**第九十三批进度**见 [统一 futex 分派](../validation/common-kernel-futex-dispatch-20261214.md)。通用内核确定 futex 入口，常驻调用、任务执行线程和测试运行器复用一个分派函数，移除旧等待入口。M3 继续统一时钟和期限。

**第九十四批进度**见 [futex 绝对期限](../validation/common-kernel-futex-deadline-20261214.md)。通用内核执行 futex 分派并保留时钟类型，绝对单调期限从会话起点换算。M3 继续迁移宿主资源准入和用户参数导入。

**第九十五批进度**见 [perf 事件属性与目标范围](../validation/common-kernel-perf-import-20261214.md)。通用内核按页导入软件事件属性并决定目标范围。M3 继续合并信号投递和等待所有权。

**第九十六、九十七批进度**见 [信号所有权和唤醒目标](../validation/common-kernel-wait-binding-20261214.md)。信号投递与管理操作复用通用内核的单次交接协议。修复旧订阅覆盖新执行器导致的缺页丢唤醒。M3 继续迁移用户参数读写和信号等待。

**第九十八至一百批进度**见 [信号等待、发送和控制](../validation/common-kernel-signal-transfers-20261214.md)。信号等待、排队发送和控制的参数读写使用通用内核的固定大小状态。M3 继续迁移文件描述符、调度和定时器的资源访问。

**第一百零一至一百零三批进度**见 [文件控制、调度和定时器唤醒](../validation/common-kernel-controls-timers-20261214.md)。文件状态、调度和定时器读写使用固定容量状态。定时器先提交累计次数并释放锁，再通知等待者。M3 继续统一时钟与进程对象的同步。

**第一百零四、一百零五批进度**见 [进程 CPU 定时器与睡眠到期](../validation/common-kernel-cpu-deadlines-20261214.md)。通用内核接管 CPU 间隔计时和睡眠就绪，修复采样时插入更早等待导致的漏唤醒。M3 继续统一进程生命周期。

**第一百零六、一百零七批进度**见 [进程身份与命名空间退出](../validation/common-kernel-process-retirement-20261214.md)。进程身份、首次退出状态、收养和命名空间退出依赖进入通用内核。M3 继续统一回收与资源释放。

**第一百零八至一百一十二批进度**见 [子进程回收和定向等待](../validation/common-kernel-child-reap-20261214.md)。通用内核顺序派发回收回调，按原始身份匹配 pidfd，定向等待只访问相关子进程，立即完成的调用跳过等待登记。M3 继续统一任务和资源同步。

**第一百一十三、一百一十四批进度**见 [线程组控制和 exec 身份变更](../validation/common-kernel-group-control-20261214.md)。线程组按原任务定位中断和冻结状态，通用内核统一选择退出、暂停的通知目标。M3 继续统一调度与信号准入。

**第一百一十五至一百一十七批进度**见 [信号准入与跨进程复制交接](../validation/common-kernel-transfer-handoff-20261214.md)。调度队列和执行线程复用信号准入规则。执行器切换保留跨进程复制和已完成的结果。M3 继续统一资源等待与恢复。

**第一百一十八、一百一十九批进度**见 [进程内存传输与可恢复入口](../validation/common-kernel-process-copy-20261214.md)。进程内存传输的导入、目标查询、复制和缺页恢复在独立内核中串联。M3 继续迁移资源等待与调度。

**第一百二十至一百二十二批进度**见 [执行槽分配与恢复](../validation/common-kernel-slot-placement-20261214.md)。通用内核按有界深度分配 CPU，预留只跟随就绪任务，Hosted 创建 CPU 线程时释放队列锁。M3 继续迁移任务与资源策略。

**第一百二十三、一百二十四批进度**见 [资源复查与到期处理](../validation/common-kernel-resource-expiry-20261214.md)。页请求和已接受操作保留原等待。到期队列处理查询时才就绪的资源，逐个交还任务。M3 继续迁移调度与资源生命周期。

**第一百二十五、一百二十六批进度**见 [空闲复查与单核互斥交接](../validation/common-kernel-idle-preemption-20261214.md)。终止前复查新协议与地址空间回收，独立映像用每 CPU 抢占状态和短锁执行互斥交接。M3 仍在迁移，真实中断与调度入口留到 M4。

**第一百二十七、一百二十八批进度**见 [futex 票据短锁与单次唤醒](../validation/common-kernel-futex-gates-20261214.md)。Guest 单核映像的票据锁和等待桶已分离。普通单次唤醒找到匹配项就停止，单个结果直接存放在返回值中。桶内的访存和分配仍需可恢复路径。

**第一百二十九、一百三十批进度**见 [futex 延后投递与解锁后清理](../validation/common-kernel-futex-retirement-20261214.md)。通用内核按原通知对象取回延迟投递。调度器先提交等待结果，再在解锁后清理超时和向量等待的剩余键。

**第一百三十一至一百三十三批进度**见 [系统调用过滤与策略发布](../validation/common-kernel-seccomp-20261214.md)。过滤程序验证、策略版本与进程组同步迁入通用内核。单任务策略发布移除宿主锁，进程组仍按原成员关系准入。

**第一百三十四至一百三十六批进度**见 [系统调用判定与恢复](../validation/common-kernel-seccomp-entry-20261214.md)。通用内核在实际分派时按原任务、调用号、PC 和六个参数恢复过滤结果。SIGSYS 从被拒的原调用取值。

**第一百三十七、一百三十八批进度**见 [I/O 完成与原端点信号处理](../validation/common-kernel-io-completion-20261214.md)。通用内核统一解释返回寄存器、读写记账和 SIGPIPE 策略。阻塞写入恢复后按原端点处理描述符复用。

**第一百三十九、一百四十批进度**见 [运行队列之外的资源查询](../validation/common-kernel-queue-resource-review-20261214.md)。移出保管中检查点的资源截止时间查询及缺页等待的就绪、截止时间查询。下一步直接进入 M4，保留 M3 剩余项的验收责任。

**第一百四十一、一百四十二批进度**见 [M4 首次特权执行与嵌套缺页](../validation/common-kernel-guest-boot-20261214.md)。同一份静态用户 ELF 已在 amd64 KVM 与 WHPX 上完成两种内核构建的特权调用、用户缺页和内核嵌套缺页。当前为单 vCPU 单任务，继续接入实际任务切换、等待和唤醒。

**第一百四十三、一百四十四批进度**见 [Guest 同核切换与私有 futex 等待](../validation/common-kernel-guest-switch-20261214.md)。KVM、WHPX 各自通过整数和 SSE2 两版，两个线程交替让出 64 次，随后等待和唤醒共用通用内核 futex 票据。当前仍是固定映像，未完成 M4 性能验收和产品接入。

**第一百四十五批进度**见 [Guest 短调用与向量负对照](../validation/common-kernel-guest-cost-20261214.md)。WHPX 上五次启动的 gettid 中位数为 62.66 ns（整数）和 109.57 ns（SSE2）。只覆盖固定任务的最小分派。应用、用户计算和内存吞吐对照仍决定选型。

**第一百四十六批进度**见 [Guest 定时抢占与独立异常栈](../validation/common-kernel-guest-interrupt-20261214.md)。KVM 和 WHPX 均从用户计算循环中抢占，持锁时的同步中断延迟到系统调用完成后再调度，主栈保护页故障进入紧急栈。继续把静态程序装载交给 Guest。

**第一百四十七批进度**见 [Guest 自行装载静态 ELF](../validation/common-kernel-guest-elf-20261214.md)。通用 ELF 解析与段规划已被 Hosted 和 Guest 复用。两个硬件后端直接接收静态程序字节，由 Guest 完成 ELF 映射、初始栈和入口选择。仍限固定窗口和测试程序。

**第一百四十八、一百四十九批进度**见 [用户线程创建与退出唤醒](../validation/common-kernel-guest-clone-20261214.md)。静态用户程序通过 clone 创建第二个线程，并通过共享 futex 等待子线程清理 TID。KVM 和 WHPX 均通过两版。移除了调度器预造的第二份线程现场。

**第一百五十批进度**见 [普通 Linux 静态程序与 Guest 输出](../validation/common-kernel-guest-init-20261214.md)。同一 amd64 ELF 在原生 Linux、KVM 和 WHPX 上都输出 `Trames init` 并返回 37。Guest 使用通用描述符表，普通程序禁用探针专用调用。

**第一百五十一、一百五十二批进度**见 [Guest 描述符互斥与普通程序线程等待](../validation/common-kernel-guest-mutex-20261214.md)。原生 Linux 与两种虚拟化后端运行同一双线程程序，Guest 的描述符操作接入可睡眠互斥锁。两种内核配置都验证了提前交接与挂起后唤醒，竞争从单核注入开始。

**第一百五十三批进度**见 [Guest 的 AVX 用户现场与短调用成本](../validation/common-kernel-guest-avx-20261214.md)。WHPX 与 WSL2 内的 KVM 均通过 YMM0–15 恢复与故意损坏高半部的负例。WHPX 开启 AVX 后，整数内核与 SSE2 内核的 gettid 中位数分别为 65.70 和 135.78 ns。

**第一百五十四批进度**见 [Guest 私有匿名映射与缺页计时](../validation/common-kernel-guest-memory-20261214.md)。静态程序可自行建立和回收匿名映射。WHPX 整数版新页直接首写 5953 ns，回收页直接首写 544 ns，单核 futex 往返 1877 ns。首次触及物理页的成本仍需分离。

**第一百五十五批进度**见 [物理页池预触与总成本对照](../validation/common-kernel-guest-prefault-20261214.md)。WHPX 整数版只预触前半池，读后写从 5.97 µs 降到 0.39 µs，后半池仍需 5.87 µs。全部预触耗时 2.85 ms，单次 vCPU 运行时间接近不变。保留按需路径。

**第一百五十六、一百五十七批进度**见 [Guest 堆回收与多线程任务队列](../validation/common-kernel-guest-tasks-20261214.md)。单 vCPU 试验内核可以容纳 16 个任务。KVM 和 WHPX 完成 1,024 轮分批唤醒及任务回收，双线程 65,536 次 futex 往返的堆峰值保持 6,720 字节。仍需多核竞争和实际应用验证。

**第一百五十八批进度**见 [普通 Guest 程序的自动抢占](../validation/common-kernel-guest-quantum-20261214.md)。单 vCPU 遇到就绪竞争时按通用内核时间片启动本地定时器。KVM 和 WHPX 共 30 次运行均完成 64 次纯计算交接，另通过带抢占的多线程回收验证。

**第一百五十九、一百六十批进度**见 [Guest 定时等待、空闲休眠与现场交接](../validation/common-kernel-guest-idle-20261214.md)。KVM 与 WHPX 能在全部线程阻塞时休眠并恢复。线程先将完整寄存器写入自己的任务槽，再交给调度队列。六组配置均通过同一截止时间的 16 线程超时测试，仍限单 vCPU。

**第一百六十一、一百六十二批进度**见 [双 vCPU 启动与跨核页表失效](../validation/common-kernel-guest-smp-20261214.md)。M5 已在 amd64 KVM 和 WHPX 验证独立栈、本地 APIC 双向唤醒与按区间确认的远端失效。当前用户程序仍由启动核执行，第二颗核只处理显式授权的读取和失效。多核用户调度、并发缺页和弹性内存仍待接入。

**第一百六十三、一百六十四批进度**见 [双核用户线程与跨核迁移](../validation/common-kernel-guest-parallel-20261214.md)。M5 的 amd64 Guest 已能并行执行 Linux clone 子线程，并在缺页或需要共享对象时将完整现场交回启动核。WHPX 固定内存计算对照加速 1.90–1.96 倍。下一步让第二颗核直接使用已授权的匿名页，验证并发撤销和回收。

**第一百六十五、一百六十六批进度**见 [双核匿名缺页和运行中撤销映射](../validation/common-kernel-guest-shared-20261214.md)。M5 的 amd64 Guest 已共享匿名页表。第二颗核能在本地完成栈缺页、首次写入和零页转写。固定页池的末页竞争、双向失效、撤销后拒绝访问已在 KVM 与 WHPX 验证。下一步接入双向调度和跨核等待，并推进弹性内存。

**第一百六十七、一百六十八批进度**见 [双核 futex 等待、恢复和唤醒延迟](../validation/common-kernel-guest-futex-20261214.md)。M5 的 amd64 Guest 已在 KVM、WHPX 和 WSL2 KVM 跑通跨核等待和唤醒。第二颗核能本地登记无期限等待，释放执行槽后再恢复。WHPX 单向唤醒至用户态的中位数为 9.67–10.90 微秒。定时等待、可运行队列和迁移决策仍归启动核，后续需验证竞争时的调度策略、持锁者暂停和弹性内存。

**第一百六十九批进度**见 [持锁 vCPU 暂停和恢复](../validation/common-kernel-guest-lock-pause-20261214.md)。KVM、WHPX 和 WSL2 KVM 的 48 次持锁暂停注入全部通过。对端有限自旋后用 HLT 等待，恢复后完成交接。普通镜像保留原有指令与运行器入口次数。M5 仍需验证多个可运行任务的分配、竞争中的定时等待、弹性内存和 AArch64 后端。

**第一百七十至一百七十二批进度**见 [双核定时等待、任务轮转和迁移中断](../validation/common-kernel-guest-scheduling-20261214.md)。M5 的 amd64 Guest 已能跨核传递定时等待，在 16 个任务争用两个执行槽时抢占并分配可运行任务。修复了迁移系统调用期间定时中断被延迟到下次系统调用、导致父子线程互等的问题。下一步推进弹性内存，后续还需扩展到 AArch64 和真实应用。

**第一百七十三批进度**见 [双核匿名内存按段扩容与归还](../validation/common-kernel-guest-extent-20261214.md)。M5 首个可增删的 256 KiB 物理区间已在 KVM、WHPX 和 WSL2 KVM 完成 1,056 次扩容与等量归还。第二颗核的缺页和跨页系统调用写回均可触发补充。仍需多区间容量策略、宿主按压力回收、暂停恢复与 AArch64 后端。

**第一百七十四、一百七十五批进度**见 [多区间复用、回收期限和宿主中断](../validation/common-kernel-guest-pressure-20261214.md)。M5 的 amd64 Guest 已支持四个独立区间和宿主主动回收。在 WHPX 测试镜像中，启动核休眠或持续执行时，收到中断后归还四个空闲区间用时 0.22–0.34 ms。宿主压力来源仍由测试注入，后续需覆盖实际内存压力、暂停恢复和 AArch64 后端。

**第一百七十六、一百七十七批进度**见 [AArch64 Guest 特权入口、匿名缺页和向量现场](../validation/common-kernel-guest-arm-20261214.md)。M5 的 AArch64 单核镜像在 HVF 和嵌套 KVM 各通过 35 次启动。4,107 次系统调用和 7 次可恢复缺页均在 Guest 内处理。两端 gettid 中位数均约 36 ns，逐次保存并恢复完整 NEON 现场时约 70 ns。接下来接入 ARM 任务切换和多核，继续覆盖弹性内存和暂停恢复。

**第一百七十八、一百七十九批进度**见 [AArch64 线程交接、futex 和宿主异步暂停](../validation/common-kernel-guest-arm-tasks-20261214.md)。M5 的 ARM Guest 已在单 vCPU 上完成多线程调度。HVF 和嵌套 KVM 共记录 767 次宿主异步暂停和原地恢复。每组 8,192 轮测试完成 507,904 次切换和 131,072 次等待与唤醒。ARM 仍需接入多 vCPU 并行、抢占和弹性内存，并验证整机保存恢复。

**第一百八十批进度**见 [AArch64 双核任务迁移、并发缺页与跨核撤销](../validation/common-kernel-guest-arm-smp-20261214.md)。M5 的两颗 ARM vCPU 已在 HVF 和嵌套 KVM 上并行执行。12 组调度压力测试共记录 612,464 次迁移和 293 次早到唤醒，修复退出清零早于槽位释放的竞态。跨核降权与解除映射通过。持锁核暂停可拖长对端等待，仍需压缩锁内工作、接入抢占和区间扩缩容，验证整机保存恢复。

**第一百八十一批进度**见 [AArch64 定时抢占和跨核中断](../validation/common-kernel-guest-arm-preempt-20261214.md)。M5 在 HVF 和嵌套 KVM 上通过单核及双核抢占测试。16 个线程在不主动让出的循环中交接 64 轮。启用 GICv3 后，Guest 用 WFI 和 SGI 实现休眠唤醒。另测持锁时定时器到期，确认释放后再处理。

**第一百八十二批进度**见 [AArch64 双核弹性内存](../validation/common-kernel-guest-arm-extent-20261214.md)。M5 在 HVF、嵌套 KVM 两端按 256 KiB 增删物理映射。12 组正例处理 400,116 次缺页，扩容与归还各 2,906 次。另测拒绝扩容和等待扩容时另一核撤销写权限，均未放行写入。

**第一百八十三批进度**见 [AArch64 物理区间复用和宿主主动回收](../validation/common-kernel-guest-arm-pressure-20261214.md)。M5 在 HVF 与嵌套 KVM 上验证了对运行核和休眠核的回收中断。相同的 32 轮写入与丢弃在保留 1.75 MiB 动态内存时只需首次扩容 7 次。另测回收超时、未确认的归还和抢占共用定时器。

**第一百八十四批进度**见 [AArch64 双核停机保存与跨后端恢复](../validation/common-kernel-guest-arm-checkpoint-20261214.md)。M5 的双核 Guest 通过 HVF 和嵌套 KVM 双向重建测试。18 份镜像各在两个后端恢复一次，覆盖休眠、16 线程抢占和 15 个 futex 等待者。当前限于同一构建、相同计数器频率的可信测试镜像，保存前已完成物理区间请求。

**第一百八十五批进度**见 [AArch64 Guest 时钟与定时等待](../validation/common-kernel-guest-arm-waits-20261214.md)。M5 在 HVF 和嵌套 KVM 上完成单核和双核睡眠、futex 超时与显式唤醒竞争验证。48 次恢复通过，其中 12 次从两核都空闲且有两种期限的状态恢复。仍需扩大多任务计时、信号打断及实际应用覆盖。

**第一百八十六批进度**见 [AArch64 Guest 首次运行 Alpine shell](../validation/common-kernel-guest-arm-alpine-20261214.md)。M6 开始验证真实程序。原版 Alpine 3.22.6 BusyBox 和 musl 在单核 HVF、嵌套 KVM 上通过 36 次启动，六个用例的输出和退出码与原生 Linux 一致。输入为预装字节流，待接入根文件系统、交互终端与 amd64 产品路径。M5 的多核验收仍保留。

**第一百八十七批进度**见 [AArch64 Guest 只读 Alpine 根文件系统](../validation/common-kernel-guest-arm-root-20261214.md)。M6 的单核 Guest 直接从完整 Alpine 归档加载 shell 和 musl。HVF 与嵌套 KVM 共 90 次程序验证均与原生 Linux 对照一致，另有 6 次根目录和写入拒绝检查、84 次异常启动检查通过。下一步仍需接入可写持久化、进程和终端，扩大到 amd64 产品路径。

**第一百八十八批进度**见 [AArch64 Guest 持久化卷与重启读回](../validation/common-kernel-guest-arm-store-20261214.md)。M6 在 Alpine 的空 /tmp 挂载独立 v4 测试卷。HVF 和嵌套 KVM 共 168 次原版程序启动及 12 次系统调用探针与读回通过，覆盖容量不足、截断、同步与重启。当前为单 vCPU 同步传输，限 16 个小文件。产品路径没有切换，仍需按需载入、可挂起的 I/O、子进程和交互终端。

**第一百八十九批进度**见 [AArch64 Guest 存储等待和中断唤醒](../validation/common-kernel-guest-arm-store-wait-20261214.md)。M6 的 v4 测试卷已通过磁盘队列和完成中断让出执行槽。HVF 与嵌套 KVM 的 42 组并发与提前完成检查逐组重启读回通过，覆盖描述符复用、ENOSPC、退出排空和运行中抢占。动态启动仍为单 vCPU、单个在途请求。接下来推进外部命令、进程和终端，继续扩展存储和 amd64 产品路径。

**第一百九十批进度**见 [AArch64 Guest 外部命令、子进程与 SIGCHLD](../validation/common-kernel-guest-arm-process-20261214.md)。M6 的 Alpine shell 已能运行外部命令、嵌套 shell 和后台任务。HVF 和嵌套 KVM 共 66 次新验证通过，创建并回收 150 个子进程，成功替换程序 126 次。当前单 vCPU 最多同时运行 4 个单线程进程。后续推进管道、交互终端和更大地址空间，继续扩展到 amd64 产品路径。

**第一百九十一批进度**见 [AArch64 Guest 管道、就绪等待与 SIGPIPE](../validation/common-kernel-guest-arm-pipes-20261214.md)。M6 的原版 Alpine shell 已能运行三级管线、命令替换及超过管道容量的输出。HVF 与嵌套 KVM 共 114 次新验证通过，另有 17 组原生 Linux 对照。匿名字节流管道复用通用队列，等待和唤醒在 Guest 内完成。接下来接入交互终端，继续扩展地址空间和 amd64 产品路径。

**第一百九十二批进度**见 [AArch64 Guest 交互终端、进程组和信号](../validation/common-kernel-guest-arm-tty-20261214.md)。M6 的原版 Alpine ash 已能在提示符出现后逐次接收输入，支持前台中断、暂停、jobs 和 fg。HVF 和嵌套 KVM 的 18 次终端启动通过，其中 6 次配合 v4 临时卷，逐次重启读回通过。当前仍是单 vCPU 试验入口，下一步扩大地址空间和程序装载范围，向 Debian 和 amd64 产品路径推进。

**第一百九十三批进度**见 [AArch64 Guest 的 Debian 动态程序、文件映射和进程创建](../validation/common-kernel-guest-arm-debian-20261214.md)。M6 的原版 Debian 13 arm64 dash、Bash 和部分 coreutils 已在 HVF 与嵌套 KVM 上通过 78 次启动和 13 组原生 Linux 对照。单 vCPU 动态入口支持归档按页映射、vfork 及缺页信号恢复。Bash 仍尝试未接入的 socket。尚未引导完整 Debian 系统或切换产品入口。

**第一百九十四批进度**见 [AArch64 Guest 本地套接字、批量消息与事件等待](../validation/common-kernel-guest-arm-unix-20261214.md)。M6 在单 vCPU 动态入口接入 AF_UNIX、eventfd 和 epoll。28 组原生 Linux 对照、168 次 Guest 启动和 78 次 Debian 回归通过。已删除 Bash 对 socket 缺失的豁免。当前支持匿名端点和抽象名称，文件系统套接字节点和外部网络仍待接入。

**第一百九十五批进度**见 [AArch64 Guest 定时器、信号文件描述符和 pselect6](../validation/common-kernel-guest-arm-watch-20261214.md)。M6 的单 vCPU 动态入口已接入 timerfd、signalfd4 和 pselect6，复用 Guest 调度器计时和信号队列。31 组原生 Linux 对照与 186 次 Guest 启动通过，另通过 168 次套接字与 78 次 Debian 回归。下一步扩展文件系统节点和路径套接字，继续向实际服务启动推进。

**第一百九十六批进度**见 [AArch64 Guest 文件系统 UNIX 套接字与 v4 节点生命周期](../validation/common-kernel-guest-arm-path-20261214.md)。M6 的单 vCPU 动态入口已支持在可写 /tmp 下绑定 UNIX 套接字、删除、覆盖和交换名称。两端通过 132 次路径测试和 204 次 Alpine 存储测试。下一步扩展可写子目录和链接语义，再继续接入实际应用。

**第一百九十七批进度**见 [AArch64 Guest 可写目录树与链接](../validation/common-kernel-guest-arm-tree-20261214.md)。M6 的单 vCPU 动态入口已接入 mkdirat、symlinkat、linkat 和跨目录操作。已打开的目录和工作目录能跟随重命名，硬链接共享同一份数据。76 项原生对照、228 次路径测试和 282 次 Alpine 卷测试通过。下一步扩展存储容量和按需读取，继续推进真实应用启动。

**第一百九十八批进度**见 [AArch64 Guest 按需文件读取与跨块恢复](../validation/common-kernel-guest-arm-cache-20261214.md)。M6 的 v4 适配器已支持 64 个目录项槽位，按需读取普通文件，Guest 用 128 KiB 缓存处理跨块读写。两端完成 256 KiB 文件复制和比较，并从重新挂载的私有卷执行了 Debian true。下一步推进按需目录查询和更大可执行文件的加载，逐步移除启动窗口约束。

**第一百九十九批进度**见 [AArch64 Guest 从可写卷启动大程序](../validation/common-kernel-guest-arm-exec-stage-20261214.md)。M6 已移除程序与加载器必须同时装入 128 KiB 缓存的限制。HVF 和 KVM 从私有 v4 卷启动 Debian Bash 和动态加载器，验证了并发改写、失败回滚及存储通道轮转。下一步推进按需目录查询，解除启动时枚举目录和固定槽位对应用安装的限制。

**第二百批进度**见 [AArch64 Guest 按需目录查询与分页遍历](../validation/common-kernel-guest-arm-directory-20261214.md)。M6 的 v4 适配器在挂载时只探测授权目录是否为空，按单个路径分量或目录页发放句柄。两端均已验证 141 项目录、255 字节名称、跨位图字回收、冷硬链接身份与消息批次恢复。下一步推进可写卷上的文件映射和缺页恢复，让动态加载器也能从卷内装入依赖库。

**第二百零一批进度**见 [AArch64 Guest 从可写卷映射动态库](../validation/common-kernel-guest-arm-file-map-20261214.md)。M6 的单 vCPU 动态入口已在 HVF 和 KVM 上从私有 v4 卷运行 Debian Bash、加载器、libc 和 libtinfo。映射按 inode 和偏移共用干净页，私有写入在 Guest 内复制。冷数据目前在 mmap 期间读入。下一步把冷块读取推迟到首次使用，覆盖 EL0 缺页与内核访问用户缓冲区时的等待和恢复。

**第二百零二批进度**见 [AArch64 Guest 可写卷按需缺页与用户缓冲区恢复](../validation/common-kernel-guest-arm-file-fault-20261214.md)。M6 动态入口已在 HVF 和 KVM 验证普通文件按需读入，4 MiB 映射访问五块时只读五块。Debian Bash 从私有卷启动的总存储请求从 439 降至 294。普通文件和管道按可传输长度准备缓冲区。下一步继续收敛用户复制的等待协议，把嵌套参数和设备缓冲区的准备工作移入各自的可恢复操作，减少多余探测。

**第二百零三批进度**见 [AArch64 Guest UNIX 套接字按需访问映射缓冲区](../validation/common-kernel-guest-arm-socket-pages-20261214.md)。M6 的单 vCPU 动态入口已将 UNIX 套接字的普通、向量、地址、控制消息和批量收发接入缺页等待。向 4 MiB 冷映射接收一字节，HVF 实测数据读块从 512 降至 1，嵌套 KVM 也只读 1 块。验证了冷页故障、描述符复用和并发读者。接下来把终端和事件设备的用户缓冲区准备移到实际可传输的位置。

**第二百零四批进度**见 [AArch64 Guest 终端和事件设备按需访问映射缓冲区](../validation/common-kernel-guest-arm-device-pages-20261214.md)。M6 的单 vCPU 动态入口已将终端、标准流、eventfd、timerfd、signalfd、epoll、ppoll 和 pselect6 的缓冲区缺页接入等待恢复。HVF 上使用 4 MiB 缓冲区读一个 eventfd 计数，数据读块从 512 降至 1。已验证一次性事件、重复信号、临时信号掩码、并发替换映射及文件描述符。下一步用 Debian 的 D-Bus 守护进程与客户端检验真实服务的启动和通信，继续推进 systemd 所需的运行环境。

**第二百零五批进度**见 [AArch64 Guest 身份权限与 Debian D-Bus 通信](../validation/common-kernel-guest-arm-dbus-20261214.md)。M6 单 vCPU 动态入口复用通用内核的身份、附加组、能力位及相关 prctl 操作。Debian 原版 dbus-daemon 和两个客户端在两种 UNIX 地址上完成认证和方法调用。诊断运行还会触发 5 个不同的未实现调用，严格验收尚未通过。下一步按模块处理描述符范围关闭和分离、文件系统信息与权限、inotify、pidfd 及描述符容量。

**第二百零六批进度**见 [AArch64 Guest 描述符表分离和范围关闭](../validation/common-kernel-guest-arm-descriptors-20261214.md)。M6 单 vCPU 动态入口已支持 close_range 的关闭、标记、分离和组合操作。异步打开按发起任务提交。Debian 私有总线每次运行比上一批减少 63 次 Guest 系统调用。严格验收仍缺 statfs、fchmodat、inotify、pidfd 和更高的描述符容量。

**第二百零七批进度**见 [AArch64 Guest 文件系统容量与挂载信息](../validation/common-kernel-guest-arm-statfs-20261214.md)。M6 动态入口完成 statfs 和 fstatfs。只读根目录和匿名描述符在 Guest 内回答，可写卷通过现有存储队列查询真实配额。已验证删除后延迟释放、跨页输出、并发替换描述符及重启后冷目录查询。D-Bus 仍缺 inotify_init1、pidfd_open 和路径方式的 fchmodat。下一步处理文件权限、所有权和持久化。

**第二百零八批进度**见 [AArch64 Guest 文件权限、所有权与跨引导持久化](../validation/common-kernel-guest-arm-metadata-20261214.md)。M6 动态入口接入 fchmod、fchmodat、fchmodat2、fchown 和 fchownat。私有卷支持非 root 创建、SGID 继承和跨引导保留属主。Debian D-Bus 两种地址的诊断均只剩 26 和 434 两个未实现调用，描述符上限仍为 64。下一步按模块处理 inotify、pidfd 和描述符容量。

**第二百零九批进度**见 [AArch64 Guest 文件事件与 inotify 监听](../validation/common-kernel-guest-arm-inotify-20261214.md)。M6 动态入口接入 inotify_init1、inotify_add_watch 和 inotify_rm_watch，复用 Hosted 的通用队列规则。原生 Linux 对照 16 组，HVF 和嵌套 KVM 各通过 63 次监听验证。Debian D-Bus 已能初始化文件监听，仍缺 pidfd_open 和描述符扩容。下一步处理 pidfd 的创建、信号、描述符获取、等待与回收。

**第二百一十批进度**见 [AArch64 Guest 进程描述符、等待与 fdinfo](../validation/common-kernel-guest-arm-pidfd-20261214.md)。M6 动态入口接入 pidfd_open、pidfd_send_signal、pidfd_getfd、P_PIDFD 等待、clone 与 clone3 的 CLONE_PIDFD，以及 /proc/self/fdinfo。Debian D-Bus 服务和客户端已无未实现的调用，严格模式仍要求解决描述符上限。下一步同步处理 RLIMIT_NOFILE、大编号描述符、pselect6 多字位图、ppoll 和 epoll 的容量与分配。

**第二百一十一批进度**见 [AArch64 Guest 描述符扩容与 D-Bus 严格验收](../validation/common-kernel-guest-arm-capacity-20261214.md)。M6 单 vCPU 动态入口的描述符软限制默认为 1,024，硬限制提高到 65,536。多字 pselect6、ppoll、epoll、表复制和释放已通过高编号与内存压力验证。Debian D-Bus 两种地址在 HVF、嵌套 KVM 各三种镜像共 12 次严格验收通过，未见 ENOSYS 或启动警告。下一步从 Debian systemd 的真实启动路径确认所需接口，按子系统推进。

**第二百一十二批进度**见 [AArch64 Guest Debian systemd 工具与 PID 1 早期挂载](../validation/common-kernel-guest-arm-systemd-20261214.md)。M6 接入大容量只读引导卷、通用 statx 与线程名。原版 systemd 离线工具在 HVF、嵌套 KVM 各三种镜像共 48 次通过。两端直接启动 PID 1 后都在 sysfs、devtmpfs 挂载阶段冻结，本次仅观测到 mount 未实现。下一步按挂载子系统推进，保留真实 PID 1 失败检查。

**第二百一十三批进度**见 [AArch64 Guest 挂载生命周期与 UTS 命名空间](../validation/common-kernel-guest-arm-mounts-20261214.md)。M6 已越过 Debian systemd 的 sysfs、devtmpfs 初始挂载。HVF 和嵌套 KVM 各通过 1,059 次动态场景。PID 1 仍超时，已观测到 fsopen 回退和传统挂载失败。下一步推进可写临时文件系统、设备目录与 cgroup2。

**第二百一十四批进度**见 [AArch64 Guest 临时文件系统与可写共享映射](../validation/common-kernel-guest-arm-tmpfs-20261214.md)。M6 已支持 tmpfs、可写设备目录和文件共享页。HVF 与嵌套 KVM 各通过 1,239 次动态场景。Debian PID 1 可以挂载 /dev/shm、/run 并创建运行目录，仍在 5 秒超时。继续处理 devpts、cgroup2 及文件复制。

**第二百一十五批进度**见 [AArch64 Guest 文件复制、偏移写回与内核零初始化区](../validation/common-kernel-guest-arm-copy-20261214.md)。M6 已在 tmpfs 和持久卷跑通 Debian cat 直接复制，Guest 与 Hosted 对照 Linux 偏移写回。HVF 和嵌套 KVM 各通过 1,332 次动态场景及 8 次双核快照恢复。PID 1 仍超时，继续推进 devpts 与 cgroup2。

**第二百一十六批进度**见 [AArch64 Guest 伪终端与 devpts](../validation/common-kernel-guest-arm-pty-20261214.md)。M6 已在 Guest 内跑通 Debian dash 伪终端会话，PID 1 能挂载 devpts，仍未启动测试服务。HVF 和嵌套 KVM 各通过 1,368 次动态场景和 8 次双核快照恢复。下一步处理 cgroup2 与挂载接口。

**第二百一十七批进度**见 [AArch64 Guest 描述符挂载接口与 tmpfs 共享视图](../validation/common-kernel-guest-arm-mountfd-20261215.md)。M6 接入七个描述符挂载调用。HVF 与嵌套 KVM 各通过 1,410 次动态场景和 8 次双核快照恢复。PID 1 的缺失调用列表为空，cgroup2 仍返回 ENODEV，尚未启动测试服务。

**第二百一十八批进度**见 [AArch64 Guest 常量区与 PID 1 控制台诊断](../validation/common-kernel-guest-arm-layout-20261215.md)。M6 将常量移入独立只读区，最小栈保护页间距增至 61,432 字节。两端各通过 1,410 次动态场景。PID 1 在 cgroup 挂载失败后主动冻结，服务启动仍未通过。

**第二百一十九批进度**见 [AArch64 Guest cgroup2 与 Debian PID 1 服务验收](../validation/common-kernel-guest-arm-cgroup-20261215.md)。M6 在 HVF 和嵌套 KVM 上各通过 1,446 次动态场景及三次 PID 1 服务验收。原版 systemd 通过 CLONE_INTO_CGROUP 创建子进程，服务检查自己的组路径并成功退出。未验证完整发行版启动与关机。

**第二百二十批进度**见 [AArch64 Guest 扩展属性与跨引导持久化](../validation/common-kernel-guest-arm-xattr-20261215.md)。M6 接入扩展属性的 16 个系统调用，支持 tmpfs、cgroup2 目录及持久卷。两端各通过 1,500 次动态场景和三次 PID 1 服务验收。非终端诊断仍超时，观察到的缺失调用从 11 个降至 7 个。

**第二百二十一批进度**见 [AArch64 Guest 文件时间戳与持久卷读回](../validation/common-kernel-guest-arm-times-20261215.md)。M6 接入 utimensat，统一 stat 和 statx 的纳秒时间字段。HVF 和嵌套 KVM 各通过 1,554 次动态场景和三次 PID 1 服务验收。非终端诊断仍超时，缺失调用降至 6 个。

**第二百二十二批进度**见 [AArch64 Guest 系统统计与 proc 视图](../validation/common-kernel-guest-arm-sysinfo-20261215.md)。M6 接入 sysinfo 和三个 proc 文件，按页跟踪驻留内存，启动分配器元数据移入独立段。HVF 与嵌套 KVM 各通过 1,572 次动态场景和三次 PID 1 服务验收。非终端诊断仍超时，窗口内观察到的缺失调用降至 5 个。

**第二百二十三批进度**见 [AArch64 Guest 匿名文件与密封](../validation/common-kernel-guest-arm-memfd-20261215.md)。M6 接入 memfd_create 与六种密封，验证跨进程映射、描述符传递、密封 ELF 执行及最终回收。HVF 与嵌套 KVM 各通过 1,617 次动态场景和三次 PID 1 服务验收。非终端诊断仍超时，窗口内缺失调用降至 4 个。

**第二百二十四批进度**见 [AArch64 Guest 电源管理与 systemd 主动关机](../validation/common-kernel-guest-arm-power-20261215.md)。M6 接入 reboot。HVF 与嵌套 KVM 各通过 1,659 次动态场景。每端另有六次 systemd 主动关机并重新挂卷验证，覆盖有终端和无终端服务。常驻 PID 1 诊断仍由看门狗结束，窗口内缺失调用降至三个。

**第二百二十五批进度**见 [AArch64 Guest 文件句柄与 cgroup 身份](../validation/common-kernel-guest-arm-handle-20261215.md)。M6 接入 name_to_handle_at 和 open_by_handle_at。HVF 与嵌套 KVM 各通过 1,713 次动态场景，另各六次 systemd 主动关机与读回。cgroup ID 获取失败日志清零，PID 1 观察窗口仍有 keyctl 和 bpf 返回 ENOSYS。

**第二百二十六批进度**见 [AArch64 Guest 会话密钥环与 systemd 共享模式](../validation/common-kernel-guest-arm-keys-20261215.md)。M6 接入 add_key、request_key 和 keyctl。HVF 与嵌套 KVM 各通过 1,758 次动态场景，另各十二次 systemd 主动关机并重新挂卷验证。服务可读到用户环链接，PID 1 观察窗口只剩 bpf 返回 ENOSYS。

**第二百二十七批进度**见 [AArch64 Guest 系统参数与资源限制](../validation/common-kernel-guest-arm-sysctl-20261215.md)。M6 接入九个 procfs 参数。HVF 和嵌套 KVM 各通过 1,806 次动态场景，另各 18 次 systemd 主动关机及回读。服务已验证 PID 1 设置的文件和 Unix 数据报上限。PID 1 观察窗口仍缺 bpf。

**第二百二十八批进度**见 [AArch64 Guest 挂载传播与 systemd 根目录共享](../validation/common-kernel-guest-arm-propagation-20261215.md)。M6 在 Hosted 与 Guest 复用传播状态转换。原生 Linux 通过 17 组对照，HVF 和嵌套 KVM 各通过 1,863 次动态场景及 24 次 systemd 主动关机与读回。服务已验证根挂载共享后的双向传播，PID 1 观察窗口仍缺 bpf。

**第二百二十九批进度**见 [AArch64 Guest 匿名临时文件与只读挂载](../validation/common-kernel-guest-arm-tmpfile-20261215.md)。M6 接入 tmpfs 的 O_TMPFILE 生命周期。HVF 与嵌套 KVM 各通过 1,923 次动态场景及 30 次 systemd 主动关机与读回。code-server 原包 Node 在原生 ARM64 Linux 可运行，Guest 仍需扩展归档和用户地址布局，支持固定地址 ELF。

**第二百三十批进度**见 [AArch64 Guest 固定地址 ELF、按需装载与原版 Node](../validation/common-kernel-guest-arm-node-20261215.md)。M6 在 HVF 与嵌套 KVM 跑通 code-server 4.141.0 原包 Node 的版本查询，恢复小程序连续 exec 性能。JS 仍因 V8 地址预留超过 256 MiB 窗口而失败，下一步分离虚拟区间预留和物理页分配。

**第二百三十一批进度**见 [AArch64 Guest 稀疏映射、任务调度与 code-server 命令行](../validation/common-kernel-guest-arm-sparse-20261215.md)。M6 在 HVF 与嵌套 KVM 跑通原版 Node 的 JS、定时器、异步文件访问、工作线程和 code-server 版本查询。后续推进服务启动、工作区和编辑器连接，另需为 EL1 镜像扩容。

**第二百三十二批进度**见 [AArch64 Guest 内核布局与 code-server 服务镜像](../validation/common-kernel-guest-arm-service-image-20261215.md)。M6 扩展 EL1 主代码区和归档，支持 ustar 长路径。原生 Linux 验证到工作台脚本。HVF 与嵌套 KVM 均在多线程 Node 创建子进程时返回 EAGAIN，下一步统一线程和进程生命周期。

**第二百三十三批进度**见 [AArch64 Guest 多线程进程与 code-server 服务](../validation/common-kernel-guest-arm-family-20261215.md)。M6 在 HVF 与嵌套 KVM 跑通多线程 Node 创建子进程。HVF 三种镜像均收到四个 HTTP 200，工作台脚本逐字节一致。嵌套 KVM 的服务仍超时，HVF 仍有 SQLite 文件锁和网卡枚举错误。

**第二百三十四批进度**见 [AArch64 Guest 文件锁与 SQLite 持久化](../validation/common-kernel-guest-arm-file-locks-20261215.md)。M6 接入 POSIX、OFD 和 flock。HVF 与嵌套 KVM 跑通 SQLite 跨进程写竞争和冷启动读回。HVF 上 code-server 两份数据库通过完整性校验，仍需解决 Guest 网卡查询和嵌套 KVM 服务超时。

**第二百三十五批进度**见 [AArch64 Guest 网卡枚举与 code-server 会话读回](../validation/common-kernel-guest-arm-route-20261215.md)。M6 接入只读 NETLINK_ROUTE。HVF 与嵌套 KVM 跑通 Node 网卡枚举。HVF 三种镜像重启后读回实际会话数据和扩展缓存。嵌套 KVM 仍有应用层启动超时，Guest 只有回环接口。

**第二百三十六批进度**见 [AArch64 Guest 地址空间切换与嵌套 KVM 服务验收](../validation/common-kernel-guest-arm-asid-20261215.md)。M6 在单 vCPU 动态镜像按地址空间保留页表和 ASID。Linux 测试运行器对密集区提示使用透明大页。HVF 和嵌套 KVM 的三种镜像均通过 code-server HTTP、会话提交与重启读回。仍需验证外部网络、产品内存压力及桌面交互。

**第二百三十七批进度**见 [AArch64 Guest 回环 TCP、code-server 登录与终端组件](../validation/common-kernel-guest-arm-loopback-20261215.md)。M6 在 HVF 和嵌套 KVM 的三种镜像经 IPv4、IPv6 回环完成原版 code-server 登录、工作台下载、退出和持久化读回。动态任务上限扩至 64。发行包 node-pty、Debian dash 与文件监视组件通过。仍需接入外部网络、浏览器终端和断线恢复。

**第二百三十八批进度**见 [AArch64 Guest 宿主回环接入与 code-server 管理会话重连](../validation/common-kernel-guest-arm-forward-20261215.md)。M6 在 HVF 和嵌套 KVM 的三种镜像中，从宿主连接 Guest，完成密码登录、工作台脚本逐字节验证、WebSocket 管理会话重连和重启读回。8 路并发、背压、半关闭和复位均通过。主动取消下载时仍见 SIGPIPE，尚需验证浏览器工作台、扩展宿主和终端恢复。

**第二百三十九批进度**见 [AArch64 Guest 的 code-server 浏览器工作台与集成终端](../validation/common-kernel-guest-arm-browser-20261215.md)。M6 通过宿主 Firefox 验证 HVF 和嵌套 KVM 各三种镜像的编辑保存、扩展宿主、集成终端、文件监视和冷启动读回。动态镜像支持 16 个地址空间与 128 个任务。嵌套 KVM 在内存压力下仍会超时，终端断线恢复和产品接入待验证。

**第二百四十批进度**见 [AArch64 Guest 写时复制、只读程序页共享和终端重连](../validation/common-kernel-guest-arm-cow-20261215.md)。M6 在单 vCPU 上实现密集与稀疏私有页写时复制，并跨进程复用只读归档页。嵌套 KVM 五组交替复测中，运行器 RSS 采样峰值中位数降低 69.9%。HVF 和嵌套 KVM 各三种镜像均验证工作台短时断线后保留原 shell。尚未覆盖多 vCPU 并发改表或 Windows WHPX。

**第二百四十一批进度**见 [AArch64 Guest 进程目录与 systemd 在线服务管理](../validation/common-kernel-guest-arm-manager-20261215.md)。M6 通过 Debian systemctl 实测常驻 PID 1，覆盖服务启动、重载、重启、停止、失败重置和 Type=notify。两端共 12 次管理器运行完成主动关机及独立读回。无停止动作的原始 PID 1 仍触发看门狗，嵌套 KVM 的单元变更广播仍有连接重置。

**第二百四十二批进度**见 [AArch64 Guest 默认目标、系统总线激活与持续订阅](../validation/common-kernel-guest-arm-subscriptions-20261215.md)。M6 已在 HVF 和嵌套 KVM 验证自定义 default.target、依赖失败、dbus.socket 按需激活及跨重载订阅。36 次主动关机和读回通过，24 次常驻监听共核对 288 个作业结果。私有连接关闭期间仍可见重置警告。

**第二百四十三批进度**见 [AArch64 Guest 定时信号等待与 Debian 关机事务](../validation/common-kernel-guest-arm-shutdown-20261215.md)。M6 已将 rt_sigtimedwait 接入 Guest 调度器，原生 Linux 47 项和两端 Guest 282 项通过。12 次 Debian 关机均按顺序停止服务、等待同步子进程并读回关机记录。缺少 /proc/self/mountinfo，尚未验证实际卸载完成。

**第二百四十四批进度**见 [AArch64 Guest 挂载表与持久卷卸载](../validation/common-kernel-guest-arm-mount-list-20261215.md)。M6 接入 /proc 挂载表、持久卷只读重挂载和同步卸载。HVF 与嵌套 KVM 的 12 次 Debian 关机和重启读回全部通过，6 份控制台日志均确认文件系统卸载完成。两端均验证等待同步期间新开文件会阻止卸载。

**第二百四十五批进度**见 [AArch64 Guest 挂载通知与 Debian 默认目标树](../validation/common-kernel-guest-arm-vendor-targets-20261215.md)。M6 通过挂载表事件唤醒 systemd。HVF 和嵌套 KVM 共 12 次用 Debian 自带目标树启动、主动关机并读回持久卷。仍有 10 个单元启动失败，未运行图形桌面。

**第二百四十六批进度**见 [AArch64 Guest 进程 OOM 评分与 Debian D-Bus 服务](../validation/common-kernel-guest-arm-oom-score-20261215.md)。M6 在 Guest 和 Hosted 共享 OOM 调整规则。Debian 发行版原有的 dbus.service 已通过就绪、正常停止和关机读回验证。仍有 9 个失败单元，journald 和三个 tmpfiles 单元停在凭据准备阶段。

**第二百四十七批进度**见 [AArch64 Guest 的 systemd 凭据目录挂载传播对照](../validation/common-kernel-guest-arm-credential-mounts-20261215.md)。M6 对照 24 次默认和私有 /run 启动。默认组仍有 9 个失败单元。仅测试时切换传播方式后 3 个 tmpfiles 作业完成，journald 停在 seccomp 安装阶段。产品配置未改变。

**第二百四十八批进度**见 [AArch64 Guest 的 seccomp、内存执行权限与进程执行环境](../validation/common-kernel-guest-arm-seccomp-20261215.md)。M6 接入系统调用过滤、线程组策略同步、MDWE 与 personality。私有 /run 对照中的 journald 已越过 228/SECCOMP，随后在 fallocate 遇到 ENOSYS。默认目标仍有九项失败。

**第二百四十九批进度**见 [AArch64 Guest 的文件预分配、UTS 变更与 journald 就绪](../validation/common-kernel-guest-arm-journal-20261215.md)。M6 接入 fallocate、UTS 读写与通知和 F_DUPFD_QUERY。私有 /run 下 journald 与 journal-flush 启动成功，失败单元由六个降至四个。默认组仍有九项失败。存储协议升级到 TRMOBJ11。

**第二百五十批进度**见 [AArch64 Guest 的挂载命名空间与 Debian 凭据准备](../validation/common-kernel-guest-arm-mount-namespace-20261215.md)。M6 接入挂载空间复制、线程级文件上下文拆分、父线程退出信号和三种间隔定时器。默认传播下 journald、journal-flush 和三项 tmpfiles 均已就绪，剩余四个失败单元。

**第二百五十一批进度**见 [AArch64 Guest 的命名管道与 Debian initctl 监听](../validation/common-kernel-guest-arm-fifo-20261215.md)。M6 已接通 tmpfs、归档与持久卷的 FIFO，数据传输和阻塞打开均由 Guest 处理。HVF、KVM 各通过 49 组回归，Debian 两组启动均剩三个失败作业。

**第二百五十二批进度**见 [AArch64 Guest 的随机设备、启动标识与 Debian 状态卷](../validation/common-kernel-guest-arm-random-20261215.md)。M6 接入随机设备、种子混合和六个内核随机参数，支持指定持久卷挂载目录。Debian 的 /var/lib 持久化组连续两次启停验证种子更新，剩余两个启动失败作业。

**第二百五十三批进度**见 [AArch64 Guest 挂载树、换根和资源额度](../validation/common-kernel-guest-arm-mount-roots-20261215.md)。M6 `f9165c93` 按命名空间动态分配挂载，统一 Hosted 和 Guest 的挂载与 FD 默认额度。归档、持久卷、proc、目录及文件可绑定，支持 pivot_root 和 chroot。HVF、KVM 各覆盖 51 组。Debian 可写状态布局下 logind 已越过 226/NAMESPACE，当前因缺少 NETLINK_KOBJECT_UEVENT 而无法创建 udev 监听器。

**第二百五十四批进度**见 [AArch64 Guest Netlink 设备事件与 logind](../validation/common-kernel-guest-arm-netlink-uevent-20261215.md)。M6 的 Debian 可写状态布局下 logind 已正常启停。通用层共享经典 BPF，套接字和在途文件描述符改按资源计费。

**第二百五十五批进度**见 [AArch64 Guest 静态 ELF 与 Debian 启动验收](../validation/common-kernel-guest-arm-static-exec-20261215.md)。M6 支持静态 PIE 和固定地址静态程序。补齐 ldconfig 与可写目录后，HVF 和 KVM 的 Debian 测试配置均无失败启动作业。

**第二百五十六批进度**见 [AArch64 Guest 大归档与 Firefox 动态装载](../validation/common-kernel-guest-arm-archive-window-20261215.md)。M6 在 HVF 与嵌套 KVM 上通过原版 Firefox ESR 版本检查和 36 GiB 稀疏归档测试。无头截图在主线程栈查询时失败，尚未完成页面渲染。

**第二百五十七批进度**见 [AArch64 Guest 进程映射与主线程栈](../validation/common-kernel-guest-arm-proc-maps-20261215.md)。M6 两种 ARM 后端的原版 Firefox 版本与帮助命令均通过。无头截图仍遇到大文件映射失败。

**第二百五十八批进度**见 [AArch64 Guest 进程目录容量与回收](../validation/common-kernel-guest-arm-proc-capacity-20261215.md)。M6 移除固定的进程目录行数限制。原生 Linux 和两种 ARM 后端验证了 900 个已回收进程目录的保留与隔离。

**第二百五十九批进度**见 [AArch64 Guest 稀疏文件映射与可增长进程栈](../validation/common-kernel-guest-arm-sparse-files-20261215.md)。M6 文件映射和主栈进入稀疏区。实验镜像首次读回原版 Firefox 的 Canvas 截图，连续三轮仅通过一次。正式提交尚未通过截图验收。

**第二百六十批进度**见 [AArch64 Guest 按需多级页表与 Firefox 线程耗尽](../validation/common-kernel-guest-arm-demand-tables-20261215.md)。M6 使用 48 位地址空间，2 TiB 预留、按需建表、跨层回收和 fork 已通过 HVF 与 KVM。原版 Firefox 最终镜像连续截图 0/6。三处主动崩溃均指向线程创建失败，已复现 128 个任务槽用尽。下一步要把任务容量与固定位图解耦。

**第二百六十一批进度**见 [AArch64 Guest 动态任务容量与 Firefox 渲染对照](../validation/common-kernel-guest-arm-dynamic-tasks-20261215.md)。M6 单 vCPU 动态镜像解除 128 任务上限。HVF 和 KVM 各通过两轮 1,024 工作线程压力测试。原版 Firefox 本地渲染 36/36，像素和文件摘要一致。HVF 有一次 5.915 秒慢样本。尚无 WHPX、网站交互或帧率结论。

**第二百六十二批进度**见 [AArch64 Guest 共享文件页授权与 Firefox 交互](../validation/common-kernel-guest-arm-interactive-20261215.md)。M6 共享文件页按虚拟机授权分配。HVF、KVM 六组 Firefox 可信键鼠、滚动和批量解码通过，实际窗口帧率仍缺测。同机 code-server 编辑保存和冷启动读回通过，集成终端超时。诊断镜像记录 16 个地址空间全部占用，下一步解耦进程与固定物理区。

**第二百六十三批进度**见 [AArch64 Guest 动态地址空间与同机终端](../validation/common-kernel-guest-arm-address-spaces-20261215.md)。M6 动态镜像按页池分配进程地址空间，HVF 三种镜像共 144 轮耗尽和回收，每轮 2,265 个子进程。同机 Firefox 和 code-server 的终端、监听和持久化在 HVF 逐版复测通过。嵌套 KVM 工作台仍超时，另有偶发的 membarrier 未实现调用需要处理。

**第二百六十四批进度**见 [AArch64 Guest 内存屏障与工作台内存占用](../validation/common-kernel-guest-arm-membarrier-20261215.md)。M6 单 vCPU 动态 Guest 接入 membarrier，原生 Linux 与六组 Guest 探针通过。工作台验收释放重复归档后，HVF 和嵌套 KVM 各三版在默认期限内完成同机编辑、终端、监听和冷启动校验。尚有套接字清理告警与五个 ENOSYS 调用号。

**第二百六十五批进度**见 [AArch64 Guest 与 Hosted 文件缓存提示](../validation/common-kernel-guest-arm-advice-20261215.md)。M6 统一 readahead 和 fadvise64 的 Linux 7.0 检查，原生与 Guest 共 35 组通过。工作台脚本允许 Linux 回收临时启动卷缓存，嵌套 KVM 从两次超时到三版均通过，终端延迟仍波动。六组应用不再容许 213 返回 ENOSYS。

**第二百六十六批进度**见 [AArch64 Guest 进程资源与 CPU 时间记账](../validation/common-kernel-guest-arm-accounting-20261215.md)。M6 接入 getrusage、times、CPU 时钟、进程回收和 procfs 统计。原生 ARM64 Linux 11 项、六组 Guest 各 13 项通过。工作台六组均通过，仍有 60、167、425 返回 ENOSYS。归并硬件计数后，getpid 相对上批仍增加约 10 ns。

**第二百六十七批进度**见 [AArch64 Guest 进程控制与匿名映射命名](../validation/common-kernel-guest-arm-prctl-20261215.md)。M6 处理 prctl 的线程与地址空间状态、孤儿进程接管、匿名映射名称和辅助向量。原生及六组 Guest 共 91 项通过。工作台剩余 ENOSYS 60、425，嵌套 KVM 首轮终端超时后按原期限重测通过。

**第二百六十八批进度**见 [AArch64 Guest 与 Hosted 文件系统配额接口](../validation/common-kernel-guest-arm-quotactl-20261215.md)。M6 对齐现有无按 ID 配额操作表挂载的 quotactl 和 quotactl_fd 语义。原生及六组 Guest 共 46 组通过。工作台只观测到 ENOSYS 425，嵌套 KVM 的 softfloat 两次信任提示超时后单独重测通过。

**第二百六十九批进度**见 [AArch64 Guest 共享匿名映射和跨进程唤醒](../validation/common-kernel-guest-arm-shmem-20261215.md)。M6 以按需分配的共享对象支持匿名映射、跨进程 futex 和内存计费，修正 MAP_NORESERVE 误触预取。2 TiB 分散访问、文件块读取审计和六组工作台验证通过。嵌套 KVM 的 SIMD 首次在工作区信任提示超时，按原期限复核通过。

**第二百七十批进度**见 [通用内核 io_uring 队列与请求生命周期](../validation/common-kernel-uring-queues-20261215.md)。M6 将队列布局、提交和完成、请求依赖及取消规则迁入无标准库公共层。原生 Linux 与 Hosted 在八种布局、整批 32,768 项提交和文件槽限额测试中一致。Guest 的 425、426、427 仍待整组接入。

**第二百七十一批进度**见 [通用内核 io_uring 固定资源与释放通知](../validation/common-kernel-uring-resources-20261215.md)。M6 合并固定文件和缓冲区表的两代接口，支持稀疏槽位、标签、按用户计费和跨缺页恢复。修复扩展缓冲区更新在 Hosted 反复进入原地址空间的问题。原生 Linux 与 Hosted 单核和四核的对照程序通过，Guest 入口仍待接入。

**第二百七十二批进度**见 [通用内核 io_uring 提供式缓冲区](../validation/common-kernel-uring-buffers-20261215.md)。M6 统一普通缓冲池、描述符环、增量消费和注销回收，去除跨组容量限制。原生 Linux、Hosted 与 HVF 对照通过，修复并行执行器提前复制私有描述符页的问题。Guest 入口仍待整组接入。

**第二百七十三批进度**见 [通用内核 io_uring 注册环与缓冲区克隆](../validation/common-kernel-uring-clone-20261215.md)。M6 统一每任务注册环和固定缓冲区克隆，修复 HVF 回退路径丢失真实任务编号的问题。原生 Linux、Hosted 和 HVF 对照通过。Guest 的 425、426、427 仍待整组接入。

**第二百七十四批进度**见 [通用内核 io_uring 直接描述符](../validation/common-kernel-uring-direct-20261215.md)。M6 接入固定槽分配范围、打开与接收、更新、导出、管道和关闭，修复链式提交提前查表。原生 Linux、Hosted 和 HVF 对照通过，双平台验证了百万项稀疏表最后两个槽。特殊管道模式及 Guest 整组入口仍待推进。

**第二百七十五批进度**见 [通用内核管道分包和页槽管理](../validation/common-kernel-pipe-packets-20261215.md)。M6 统一匿名管道、FIFO 和 io_uring 管道分包，Guest 空管道按需分配，移除 64 KiB 扩容限制。修复连续 smaps 统计引起的额外检查点。通知管道、按用户计费及 Guest io_uring 整组入口仍待推进。

**第二百七十六批进度**见 [通用内核管道页额度](../validation/common-kernel-pipe-quota-20261215.md)。M6 统一匿名管道和 FIFO 的按用户页额度、扩缩容、失败回滚与最后关闭回收，覆盖 Guest 和 Hosted。

**第二百七十七批进度**见 [通用内核密钥环额度与跨环移动](../validation/common-kernel-keyring-quota-20261215.md)。M6 移除 Guest 256 对象限制，统一按 UID 统计对象、描述、载荷和链接，支持 KEYCTL_MOVE。Guest 4097 个、Hosted 65536 个同环成员测试通过。

**第二百七十八批进度**见 [通用内核通知管道与密钥订阅](../validation/common-kernel-watch-queue-20261215.md)。M6 统一 Guest 和 Hosted 的密钥通知、过滤、溢出和按用户订阅计费。1 页队列持有 600 个订阅的测试在 HVF、KVM 和 Hosted 通过。Guest io_uring 整组入口仍待推进。

**第二百七十九批进度**见 [通用内核 io_uring 环文件与映射](../validation/common-kernel-uring-pages-20261215.md)。M6 在 Guest 接入共享环页和文件生命周期，统一两端的映射边界、写时复制、丢页和轮询。专用镜像预建的环文件在 HVF 和 KVM 通过。Guest 三个系统调用仍待整组开放。

**第二百八十批进度**见 [通用内核 io_uring 批量提交与完成队列溢出](../validation/common-kernel-uring-submission-20261215.md)。M6 将 SQ 提交、请求编号、链接和多次完成的容量判断收进共享层。Hosted 去掉未完成请求及导入元数据的估算上限，原生 Linux 和 Hosted 对照通过。Guest 专用镜像通过批次回绕与完成验证，用户态三个系统调用仍待整组开放。

**第二百八十一批进度**见 [通用内核 io_uring 注册与 Guest 固定页](../validation/common-kernel-uring-registration-20261215.md)。M6 统一环内资源注册、锁页计费、缓冲描述符和批量 eventfd 通知。Guest 在 HVF、KVM 验证固定页跨 fork、解除映射、组编号复用和部分失败回滚。真实任务的注册等待、跨环持有和执行仍待接入。

**第二百八十二批进度**见 [通用内核 io_uring 任务注册与跨环克隆](../validation/common-kernel-uring-task-registration-20261215.md)。M6 将环索引、跨页导入与回写、缓冲区克隆和计费检查移入通用层。Guest 接入注册等待和任务清理，HVF、KVM 已验证重叠克隆和分步固定。请求执行、取消、真实存储等待及整组用户入口仍待验证。

**第二百八十三批进度**见 [通用内核 io_uring 请求调度、等待与取消](../validation/common-kernel-uring-execution-20261215.md)。M6 合并两端的请求调度、超时和取消逻辑。Guest 环适配整体移入 guest/common，HVF 和 KVM 验证了轮询恢复、链接超时和跨环隔离。Guest 文件与套接字执行、后台进度及用户入口仍待接入。

**第二百八十四批进度**见 [通用内核 io_uring 标量、向量和固定缓冲区读写](../validation/common-kernel-uring-transfer-20261215.md)。M6 合并向量导入，Guest 文件传输移入 guest/common。六种读写通过 Linux、Hosted、HVF 和 KVM 对照，专用镜像从用户态验证跨进程唤醒、同步写和重启冷读。普通镜像继续整组关闭 425–427。

**第二百八十五批进度**见 [通用内核 io_uring 同步、空间分配和截断](../validation/common-kernel-uring-file-20261215.md)。M6 合并四类文件控制解码，Guest 元数据移入 guest/common，普通系统调用增加 sync_file_range。HVF 和 KVM 验证跨存储回包、配额失败取消和重启冷读。普通镜像仍整组关闭 425–427。

**第二百八十六批进度**见 [通用内核 Guest io_uring 直接描述符与管道回写](../validation/common-kernel-uring-guest-direct-20261215.md)。M6 合并直接描述符更新、回写与撤销，Guest 描述符表和管道移入 guest/common。专用镜像验证更新、导出、关闭、套接字和管道创建，以及跨冷页恢复。普通镜像仍整组关闭 425–427。

**第二百八十七批进度**见 [通用内核 openat2 与 Guest io_uring 路径操作](../validation/common-kernel-uring-paths-20261215.md)。M6 合并 open_how、路径遍历与属性编码，Guest 普通调用接入 openat2。专用镜像验证打开和 statx 跨页、跨存储与 FIFO 恢复。记录 Hosted 四核 FSYNC 间歇性 Deadlock。

**第二百八十八批进度**见 [通用内核 Hosted io_uring 文件完成与唤醒](../validation/common-kernel-uring-file-wake-20261215.md)。M6 修复磁盘回包已发布、唤醒尚未送达时的四核 Deadlock。相同同步压力程序由 200 轮中 14 轮失败降至零，另通过文件控制 1,200 轮及整套 SQE 400 轮。

**第二百八十九批进度**见 [通用内核 Guest io_uring 套接字与消息收发](../validation/common-kernel-uring-sockets-20261216.md)。M6 将 Guest 套接字移入通用层，接入七种连接与收发操作。对齐空数据报和缓冲区回收语义，修复 Hosted 原生 TCP 的 WAITALL。普通镜像仍整组关闭 425–427。

**第二百九十批进度**见 [通用内核 io_uring_enter 参数、计时与信号恢复](../validation/common-kernel-uring-enter-20261216.md)。M6 统一 Hosted 与 Guest 的等待参数导入。验证跨冷页恢复、注册环索引、两阶段超时和信号中断，修正直接返回时的信号投递。普通镜像仍整组关闭 425–427。

**第二百九十一批进度**见 [Hosted 内核全库依赖迁移与共用时钟](../validation/common-kernel-hosted-std-20261216.md)。按依赖类别横向改写 532 个文件。两种部署共用时间接口，锁和同步按对象另审。长期保留 Hosted 的 HVF、KVM、WHPX 硬件执行能力。P0、P1 继续进行。

**第二百九十二批进度**见 [全内核显式导入与资源等待迁移](../validation/common-kernel-hosted-io-20261216.md)。11 个库均关闭了隐式标准库预导入。资源错误、等待、进度与取消沿用同一套接口，五个库仍有显式的宿主依赖。

**第二百九十三批进度**见 [通用字节流、文件导入与共享文件计费](../validation/common-kernel-hosted-streams-20261216.md)。第 293 批按依赖类别迁移原 Hosted 调用。两个架构的裸链接探针可执行，四组 gVisor 用例与 Linux 逐项一致。五个主体库仍需去除宿主依赖。

**第二百九十四批进度**见 [默认内存策略与共享哈希容器](../validation/common-kernel-hosted-memory-defaults-20261216.md)。移除正常会话的默认进程与总内存配额。默认配置下 1 和 4 CPU 的 readv 全部 32 项通过。沿用 Hosted 流表，按依赖类别统一哈希容器。

**第二百九十五批进度**见 [映射计数、地址限制与增量发布](../validation/common-kernel-hosted-vma-20261216.md)。撤销不可访问预留区的独立 65,536 段限制。沿用 Hosted 的区间算法，统一 vm.max_map_count 与显式 RLIMIT_AS 检查，保留独立的后备页描述符问题。

**第二百九十六批进度**见 [文件和共享大映射的稀疏后备](../validation/common-kernel-hosted-backing-20261216.md)。删除 16 GiB 描述符限制，复用现有映射区间和后备页，增加不同执行器的冷页、跨进程共享和撤销验证。

**第二百九十七批进度**见 [默认运行预算与通用内核诊断](../validation/common-kernel-hosted-trace-20261216.md)。撤销命令行默认指令上限，保留显式诊断预算。原跟踪状态机已迁入通用内核，预算和输出在两种裸目标实跑。

**第二百九十八批进度**见 [稀疏 ELF 装载与 Guest 重复逻辑清理](../validation/common-kernel-hosted-elf-20261216.md)。移除执行输入的 256 MiB 限制，五端通过文件对象启动。删除 Guest 独有的 ELF 元数据重试循环与程序头地址算法，保留尚未接入通用内核的任务、文件对象和页表安装。

**第二百九十九批进度**见 [从 Session 依赖图检查内核移植范围](../validation/common-kernel-hosted-dependencies-20261216.md)。将执行后端接口、设备桥协议和图像资源纳入同一迁移检查。14 个通用库关闭隐式 std 预导入，另列 8 个适配库。完整 Session 裸目标仍会带入宿主特性。

**第三百批进度**见 [执行槽局部状态与跨核调度](../validation/common-kernel-hosted-locals-20261216.md)。原 Memory、VFS 和文件事务统一使用执行槽局部存储。AArch64 和 amd64 已用同一个当前任务入口，删除各自的任务编号存储。完整 Session 尚未通过裸目标编译。

**第三百零一批进度**见 [统一系统负载、运行时间与压力统计](../validation/common-kernel-hosted-load-20261216.md)。原 Session、VFS、Linux 调用层与 AArch64 Guest 共用定点采样和 proc 文本，原 Memory 的压力统计复用同一套衰减算法。删除统计层的固定 32 CPU 桶。调度器、亲和性和裸目标 Memory 尚未完成。

**第三百零二批进度**见 [复用原内核的用户内存访问与隔离宿主映射](../validation/common-kernel-hosted-memory-access-20261216.md)。ARM64 和 amd64 Guest 采用原 Memory 的并发字节访问与发布操作。按目标隔离宿主别名、Unix 信号修复和文件设备导入，裸目标 ELF 与 Memory 的依赖检查已通过，原 Memory 仍缺少同步与对象设施。

**第三百零三批进度**见 [共享就绪通知与 Guest 等待队列](../validation/common-kernel-hosted-readiness-20261216.md)。原 Memory 的 11 处就绪通知类型错误已消除。两种部署共用注册、重试和唤醒策略。多核抢占与队列回归通过，完整内存对象及调度器仍待接入。

**第三百零四批进度**见 [共享内存元数据发布与计数器时钟](../validation/common-kernel-hosted-publication-20261216.md)。原 Memory 的一次发布已覆盖零页、独占访问表、共享映射、硬件写入、内存报告和等待对象。两个 Guest 统一启动时钟。双架构裸目标的 Memory 诊断各剩 69 条。

**第三百零五批进度**见 [硬件页表使用者登记和失效确认](../validation/common-kernel-hosted-tlb-20261216.md)。HVF、KVM、WHPX 按本次登记确认和退出，去掉每个地址空间的 64 槽登记表。

**第三百零六批进度**见 [任务和地址空间共用对象准入](../validation/common-kernel-hosted-custody-20261216.md)。沿用原任务和 mm 的借用、订阅和唤醒逻辑，Guest 采用执行槽本地重入。

**第三百零七批进度**见 [内存请求共用可取消队列](../validation/common-kernel-hosted-requests-20261216.md)。smaps、原 mm 控制和进程间传输共用按登记撤销、分批领取的请求队列。

**第三百零八批进度**见 [共享页索引、可撤销的 proc 读租约和硬件等待](../validation/common-kernel-hosted-page-index-20261216.md)。共享页、文件映射和 proc 页登记使用同一套身份和回收规则。裸程序已执行索引和短状态交换。完整 Memory 的两个裸目标各剩 53 条诊断。

**第三百零九批进度**见 [原缺页请求、跨页复制、映射清理与物理页所有权](../validation/common-kernel-hosted-fault-ownership-20261216.md)。保留原内核缺页重试、映射清理和回写规则。单页物理分配直接交给原 Slot 管理，双架构裸程序已验证旧页保留和新页清零。完整 Memory 各剩 48 条诊断。

**第三百一十批进度**见 [原地址空间的区间、映射来源与版本发布](../validation/common-kernel-hosted-region-layout-20261216.md)。同一生产模块在 Hosted 和双架构裸程序执行完整映射数预检、文件偏移移动和 proc 映射观察。双架构完整 Memory 各剩 40 条诊断，尚未切换 Guest 地址空间。

**第三百一十一批进度**见 [跨地址空间的写入版本、驻留与回收](../validation/common-kernel-hosted-page-publication-20261216.md)。沿用原物理页、映射租约、回收与计费语义。两种裸目标都执行了同一份硬件写者登记代码，完整内存库仍待接通。

**第三百一十二批进度**见 [匿名页与硬件大块归属、缺页等待和取消](../validation/common-kernel-hosted-anonymous-faults-20261216.md)。复用原匿名页仓库和 userfaultfd，修复填页期间晚到请求可能漏唤醒的问题。HVF 与 KVM 针对性验证通过。

**第三百一十三批进度**见 [共享映射修改、并行匿名页与撤销等待](../validation/common-kernel-hosted-live-mapping-20261216.md)。原地址空间统一发表版本和回收旧页，解释器仅确认已清理的版本。双架构内存库各剩 10 条裸编译诊断。

**第三百一十四批进度**见 [共享内存压力统计和实际额度准入](../validation/common-kernel-hosted-pressure-20261216.md)。压力任务、监控和等待复用原有内存库。移除监控额外占用的水位，旧等待者释放不再干扰新一轮分配。

**第三百一十五批进度**见 [共享物理页计费、驻留与写时复制](../validation/common-kernel-hosted-page-charges-20261216.md)。原页归属统一处理额度、等待、撤销和退还。裸目标各剩 2 条页内区间争用诊断。

**第三百一十六批进度**见 [原内存库与 ELF 装载器双架构无标准库执行](../validation/common-kernel-hosted-memory-elf-20261216.md)。原有两个库在 ARM64 和 x86_64 裸目标完成链接并在 Linux 用户态执行。共享别名冲突可以从写入前返回等待对象。特权页表接入待验。

**第三百一十七批进度**见 [套接字生命周期与命名空间监听规则](../validation/common-kernel-hosted-socket-limits-20261216.md)。移除普通套接字的额外数量限制，复用原描述符预留和关闭规则。两端从同一份网络设置读取监听上限。

**第三百一十八批进度**见 [原 TCP/IP 协议栈的无标准库执行](../validation/common-kernel-hosted-packet-stack-20261216.md)。产品与无标准库测试共用 alloc 配置。双架构执行带过滤的 IPv4 UDP 和带收包时间戳的 IPv6 TCP。

**第三百一十九批进度**见 [共享网络对象初始化和 DNS 报文处理](../validation/common-kernel-hosted-network-state-20261216.md)。迁移原有 DNS 编解码和分帧，修复半关闭丢回复，分离宿主依赖。完整套接字对象和等待仍在迁移。

**第三百二十批进度**见 [通用内核直接依赖原有内存库](../validation/common-kernel-hosted-task-copies-20261216.md)。双架构裸目标接入原有任务内存访问。Hosted 继续使用原来的任务和 VFS，Guest 真实进程地址空间仍待切换。

**第三百二十一批进度**见 [共用 exec 参数导入和初始用户栈](../validation/common-kernel-hosted-exec-stack-20261216.md)。原 Hosted 初始栈进入通用内核，ARM 动态 Guest 的启动和 execve 已切换并删除独立栈构造。两种部署共用 Linux 参数预算。

**第三百二十二批进度**见 [通用内核共用地址空间索引与按需扩栈](../validation/common-kernel-hosted-stack-growth-20261216.md)。ARM 动态 Guest 高低地址区迁入 Hosted 的 RegionLayout，删除固定区间数组和逐页占用表，接通映射限额和运行中扩栈。

**第三百二十三批进度**见 [通用内核的进程资源策略与虚拟地址空间限额](../validation/common-kernel-hosted-vm-limits-20261216.md)。把原 VFS 的内存策略和 Hosted 的虚拟空间检查移进通用内核。ARM 动态 Guest 删除独立的限额初始化循环，支持跨 fork、vfork、exec 的 RLIMIT_AS。

**第三百二十四批进度**见 [两种部署共用 ELF 映射计划](../validation/common-kernel-hosted-elf-loads-20261216.md)。原 Hosted 装载器与 ARM 动态 Guest 使用同一份 PT_LOAD 映射计划，处理页覆盖、文件偏移、隐含读权限和 BSS。

**第三百二十五批进度**见 [网络协议等待与本地链路事件](../validation/common-kernel-hosted-net-events-20261216.md)。协议推进、订阅生命周期和定时器复用通用实现，目录发现和原生等待留在 Hosted 适配层。

**第三百二十六批进度**见 [DNS 请求、唤醒与套接字生命周期](../validation/common-kernel-hosted-net-dns-20261216.md)。原有网关和原生 DNS 共用可取消的请求队列，按连接分配 TCP 资源，协议执行器订阅解析结果和期限。

**第三百二十七批进度**见 [套接字创建与连接状态](../validation/common-kernel-hosted-net-admission-20261216.md)。沿用原有网络后端，统一创建检查与连接错误处理。

**第三百二十八批进度**见 [共用随机源与跨页随机数输出](../validation/common-kernel-hosted-entropy-20261216.md)。网络、ELF、VFS 和解释器统一使用部署随机源。移除 getrandom 的 1 MiB 截断。

**第三百二十九批进度**见 [命名空间分级计数和动态网络拓扑](../validation/common-kernel-hosted-namespace-accounting-20261216.md)。复用原有用户命名空间账户链，七类命名空间分别按创建者计数。删除 128 和 256 的额外命名空间限制。

**第三百三十批进度**见 [网络就绪订阅和 DNS 等待](../validation/common-kernel-hosted-net-observers-20261216.md)。直连 DNS 改用现有本地事件源，文件描述符观察器留在宿主适配层。

**第三百三十一批进度**见 [原生套接字传输适配](../validation/common-kernel-hosted-net-transport-20261216.md)。普通和直接 TCP 共用原端点的收发、错误消费和选项记录，宿主描述符操作集中在适配层。

**第三百三十二批进度**见 [动态网络拓扑与 Netlink 队列](../validation/common-kernel-hosted-net-topology-20261216.md)。移除地址、路由、策略表和规则的固定项数上限。Netlink 按字节记账，大型路由查询随消费继续交付。

**第三百三十三批进度**见 [本地套接字缓冲区与背压](../validation/common-kernel-hosted-unix-buffers-20261216.md)。Hosted 与 Guest 共用 AF_UNIX 缓冲区取值。三种套接字在原生 Linux、HVF 和嵌套 KVM 均通过边界验证。

**第三百三十四批进度**见 [协议执行器的竞争与唤醒](../validation/common-kernel-hosted-fabric-admission-20261216.md)。虚拟网络协议推进遇到竞争时订阅原对象，释放执行槽，重试时重新采样事件和期限。

**第三百三十五批进度**见 [TUN/TAP 设备队列与 Linux 接口](../validation/common-kernel-hosted-tun-queues-20261216.md)。TUN/TAP 发送队列采用通用发布和短临界区，Netlink 与 ioctl 共用动态队列长度，移除独立的字节上限。

**第三百三十六批进度**见 [DNS 和 UDP 错误队列](../validation/common-kernel-hosted-net-records-20261216.md)。直接 DNS 与双栈 UDP 错误队列复用常驻队列，解析器截止时间接入等待路径。

**第三百三十七批进度**见 [映射和 socket 读写协调、Linux 端口设置](../validation/common-kernel-hosted-socket-admission-20261216.md)。内存映射和 socket 共用读写协调，端口配置按网络命名空间原子更新，对齐 Linux 默认范围。

**第三百三十八批进度**见 [网桥、邻居队列与 IP 重组](../validation/common-kernel-hosted-ethernet-catalogs-20261216.md)。网桥转发表和永久邻居按需增长，ARP 与 NDP 按目的地址计费，网桥与虚拟端口共享分片重组和到期调度。

**第三百三十九批进度**见 [命名空间初始化与端口绑定](../validation/common-kernel-hosted-port-admission-20261216.md)。网络节点安装、虚拟端口绑定和混合 UDP 首发复用原有对象的同步机制，移除三处专用宿主互斥锁。

**第三百四十批进度**见 [网络事务与通用读写锁](../validation/common-kernel-hosted-network-locks-20261216.md)。Guest 在变更网络对象前登记等待，拓扑、规则、连接跟踪和抓包接收复用原有内核实现。两种裸目标的网络诊断各剩 7 条。

**第三百四十一批进度**见 [通用网络栈的裸目标构建与外部端点](../validation/common-kernel-hosted-network-egress-20261216.md)。原有 trames-net 已在 x86_64 和 AArch64 裸目标生成库，外部端点通过宿主回环验证，跨虚拟机联网仍待接入。

**第三百四十二批进度**见 [虚拟网关流表按需增长与端口回收](../validation/common-kernel-hosted-gateway-ports-20261216.md)。网关取消固定的 4096 流和每个发布端口 1024 个 UDP 对端上限，共用临时端口选择规则。

**第三百四十三批进度**见 [通用 VFS 显示与外部设备接口](../validation/common-kernel-hosted-vfs-devices-20261216.md)。VFS 共用显示连接、授权与设备接口，图形资源和宿主服务契约可脱离宿主编译，移除连接数硬上限。

**第三百四十四批进度**见 [VFS 与 Linux 兼容层共享初始化](../validation/common-kernel-hosted-vfs-publication-20261216.md)。VFS 和 Linux 兼容层共用对象初始化，保证竞争时只由生效对象解锁和提交回写。

**第三百四十五批进度**见 [文件事务、回写与逻辑长度同步](../validation/common-kernel-hosted-file-transaction-20261216.md)。文件事务和逻辑长度可直接在两个裸目标构建，写入挂起和回写沿用原有的所有权及唤醒协议。

**第三百四十六批进度**见 [通用时钟和 timerfd 到期与恢复语义](../validation/common-kernel-hosted-timerfd-clocks-20261216.md)。会话时钟和定时器共用到期计算，修正过去的绝对期限、恢复未读次数及回绕处理。

**第三百四十七批进度**见 [VFS 外部等待、同步文件和设备完成通知](../validation/common-kernel-hosted-vfs-device-waits-20261216.md)。通用 VFS 复用现有 socket 队列、eventfd 和同步点，分离宿主描述符与 Guest 本地订阅。两种裸目标的完整 VFS 仍未编译通过。

**第三百四十八批进度**见 [通用共享文件与驻留映射](../validation/common-kernel-hosted-shared-storage-20261216.md)。共享文件沿用 Hosted 事务、逻辑长度、稀疏配额和部分写入规则。驻留存储直接复用 CPU 物理页及等待对象，取消默认的 128 MiB 共享文件额度。

**第三百四十九批进度**见 [通用 epoll 监视项、拓扑和操作等待](../validation/common-kernel-hosted-epoll-admission-20261216.md)。epoll 和 Unix bind 共享可恢复的操作许可，嵌套修改按实际争用对象唤醒。监视项按创建者 UID 计费并在最后关闭时回收，移除每实例 1,024 项限制。

**第三百五十批进度**见 [通用任务身份与命名空间发布](../validation/common-kernel-hosted-task-publication-20261216.md)。生产凭据、进程映像、任务命名空间、UTS 名称和 Landlock 规则迁入共享状态设施。pidfd 捕获后再次核对进程版本，命名空间配额在目录重试之外计费。两个裸目标的完整 VFS 各剩 227 条编译错误。

**第三百五十一批进度**见 [通用映射页装入、写回与挂载写入许可](../validation/common-kernel-hosted-mapped-pages-20261216.md)。生产映射页在短锁外执行缺页读取并核对发布版本，首次装入和写回按页分别等待。回收与挂载写许可复用原始资源。两个裸目标的完整 VFS 各剩 195 条编译错误。

**第三百五十二批进度**见 [通用文件缓存和共享内存计费](../validation/common-kernel-hosted-file-cache-20261216.md)。文件缓存与共享内存计费目录移除宿主锁依赖，按原始文件和物理页核对填充、截断与回收。两种裸目标均执行生产缓存及计费代码，完整 VFS 各剩 193 条编译错误。

**第三百五十三批进度**见 [通用文件偏移与读写事务](../validation/common-kernel-hosted-file-position-20261216.md)。共享文件偏移与普通文件元数据移除宿主互斥锁依赖，显式写入跳过偏移事务。两种裸目标均执行生产偏移代码，完整 VFS 各剩 182 条编译错误。

**第三百五十四批进度**见 [普通文件字节访问与资源等待](../validation/common-kernel-hosted-file-bytes-20261216.md)。普通文件字节、映射接管、权限查询和磁盘句柄缓存接入通用读写与等待接口。无标准库程序在两种架构验证借用竞争和唤醒，完整 VFS 各剩 169 条编译错误。

**第三百五十五批进度**见 [通用命名空间与存储事务](../validation/common-kernel-hosted-namespace-storage-20261216.md)。命名空间和 inode 元数据复用通用等待接口，磁盘快照、最后关闭与回收统一事务顺序。两个无标准库程序验证竞争和清理，完整 VFS 各剩 158 条编译错误。

**第三百五十六批进度**见 [挂载表发布、传播和卸载回收](../validation/common-kernel-hosted-mount-lifetime-20261216.md)。挂载表与传播组复用通用同步，命名空间、挂载描述符和 FUSE 失效共用发布和回收规则。完整 VFS 两个裸目标各剩 137 条编译错误。

**第三百五十七批进度**见 [共享目录与切根并发](../validation/common-kernel-hosted-fs-context-20261216.md)。共享工作目录和根目录按版本一起发布，独立复制与切根并发时保留应继承的路径，退出时释放目录引用。

**第三百五十八批进度**见 [用户计费与终端编号生命周期](../validation/common-kernel-hosted-pty-accounts-20261216.md)。管道和 io_uring 共用原有 UID 计费逻辑，终端按全局策略和各挂载编号范围分配，最后一个端点释放时回收编号。

**第三百五十九批进度**见 [文件传输、路径恢复与 Overlay 复制](../validation/common-kernel-hosted-file-transfers-20261216.md)。文件传输进度随原请求移动，路径操作用短锁交接，Overlay 并发首次写共享同一份进度，提交只确认本轮已处理的变更。

**第三百六十批进度**见 [打开文件与异步通知](../validation/common-kernel-hosted-ofd-status-20261216.md)。打开文件的控制对象移除外层读写锁，F_SETFL 和 FIOASYNC 共用原文件上的订阅与状态更新。重复启用沿用首次登记的 fd，重新登记后旧回调不能选择新订阅。

**第三百六十一批进度**见 [inotify 监视登记、队列与用户配额](../validation/common-kernel-hosted-inotify-20261216.md)。监视登记与事件队列在同一个对象上更新，按实例创建者和用户命名空间计费。移除两处每实例 8192 项上限，ARM64 引导路径也改用共用的循环编号分配。

**第三百六十二批进度**见 [perf 时钟、继承和采样缓冲区](../validation/common-kernel-hosted-perf-clocks-20261216.md)。perf 按实际 CPU 编号共享采样预算，迁移时钟、继承及映射记账，并发记录按完成范围发布。两架构 VFS 裸目标诊断各从 108 条降到 88 条，计数器组的互斥仍待迁移。

**第三百六十三批进度**见 [FUSE 文件属性、权限缓存和读写等待](../validation/common-kernel-hosted-fuse-inode-20261216.md)。FUSE 共用 inode 读写准入、版本化属性和 ACL 缓存，修复晚到的属性回复和写回确认覆盖新状态的问题。两架构 VFS 裸目标诊断各从 88 条降到 81 条。

**第三百六十四批进度**见 [FUSE inode 身份表和并发发布](../validation/common-kernel-hosted-fuse-identity-20261216.md)。FUSE 文件和目录共用 inode 身份表。新代际提交时才标记旧对象失效，过期引用释放不会移除新对象。两架构 VFS 裸目标各剩 80 条诊断。

**第三百六十五批进度**见 [通用内核生产依赖检查与 tmpfs 配额](../validation/common-kernel-hosted-deployment-graph-20261216.md)。分开检查两个裸目标的引擎、VFS 与 Linux 组合及完整 Session。两端共用 tmpfs 默认配额、重挂载检查和内部共享内存统计。VFS 各剩 80 条编译诊断，完整 Session 仍有宿主依赖。

**第三百六十六批进度**见 [通用内核执行器交接与压力通知](../validation/common-kernel-hosted-driver-handover-20261216.md)。文件布局、进程信息读取和内存回收共用按注册代际选择执行器的逻辑。内存压力监控按原文件描述发布。两种裸目标的 VFS 各剩 76 条编译诊断。

**第三百六十七批进度**见 [通用内核请求交接与共享文件系统初始化](../validation/common-kernel-hosted-request-handover-20261216.md)。文件完成、AIO、FUSE 和进程映像重试共用对象级状态交接。fusectl、debugfs 与 mqueue 在并发建树时各自复用同一个设备编号。两个裸目标的 VFS 各剩 73 条编译诊断。

**第三百六十八批进度**见 [通用内核私有磁盘与事务恢复](../validation/common-kernel-hosted-private-store-20261216.md)。原 VFS 将宿主路径移入私有磁盘适配器，复用同一份清单、权限记录和日志恢复逻辑。两个裸目标的 VFS 各剩 69 条编译诊断。

**第三百六十九批进度**见 [通用内核层级 I/O 准入与资源快照](../validation/common-kernel-hosted-cgroup-admission-20261216.md)。移除 cgroup 的 128 组和 32 层额外上限。原 VFS 分层 I/O 控制器在两种裸目标执行，竞争时释放祖先并等待原对象。

**第三百七十批进度**见 [通用内核 Unix 地址登记与命名空间](../validation/common-kernel-hosted-unix-registry-20261216.md)。启动树与 VFS 共用 Unix 地址键、自动命名和弱引用索引。删除启动路径线性查找和 VFS 每次创建套接字时的全表清理。

**第三百七十一批进度**见 [通用内核监听队列与连接等待](../validation/common-kernel-hosted-listen-queue-20261216.md)。VFS 与启动树共用监听队列，删除 Unix 和本地 TCP 的重复容量判断。接收预检失败恢复原顺序，内部竞争按原对象等待。

**第三百七十二批进度**见 [通用内核 IPC 目录与对象提交](../validation/common-kernel-hosted-ipc-catalog-20261216.md)。System V 消息队列、共享内存和信号量共用 IPC 目录。连同 POSIX 消息队列迁移原 VFS 同步，两个裸目标各剩 61 条 VFS 诊断。

**第三百七十三批进度**见 [通用内核文件锁与描述符复用](../validation/common-kernel-hosted-advisory-locks-20261216.md)。POSIX 与 OFD 文件锁共用授锁规则，移除每个 inode 1024 个区间的限制。两个裸目标各剩 59 条 VFS 诊断。

**第三百七十四批进度**见 [原始 socket 与裸目标网络执行](../validation/common-kernel-hosted-live-tcp-20261216.md)。VFS 移除独立 TCP 缓存和互斥锁。生产网络栈在两个裸目标通过 TCP 和 UDP 回环，完整构建各剩 58 条 VFS 诊断。

**第三百七十五批进度**见 [生产 VFS、任务资源和 Linux 入口的裸目标验证](../validation/common-kernel-hosted-linux-tasks-20261216.md)。两个裸目标均通过完整 Linux 层检查并执行静态系统调用测试。完整 Session 仍有 18 个宿主依赖构建失败，特权入口和多 vCPU 竞争待接入。

**第三百七十六批进度**见 [通用音视频资源与稀疏图像](../validation/common-kernel-hosted-media-20261216.md)。原音视频库和图像存储已在两个裸目标构建，静态程序通过原 Session 设备入口及 VFS 验证。设备端使用测试实现，完整 Session 仍有 16 个失败依赖包，硬件桥和特权入口尚未接通。

**第三百七十七批进度**见 [通用原生调用校验与可选加速库](../validation/common-kernel-hosted-native-calls-20261216.md)。两端裸目标已链接并执行原调用校验、内存操作及旧库回退。amd64 指令定义已共用。完整 Session 还受 Vulkan、窗口系统和宿主锁影响，两端各有 9 个可见失败包。

**第三百七十八批进度**见 [Vulkan 公共调用路径与 Session 依赖检查](../validation/common-kernel-hosted-vulkan-20261216.md)。双架构静态程序通过 Vulkan 路由和任务生命周期检查，完整 Session 已能直接暴露自身的编译问题。

**第三百七十九批进度**见 [双架构原 Session 调度与进程生命周期](../validation/common-kernel-hosted-session-20261216.md)。原 Session 通过两个裸目标的独立编译、链接和单槽测试执行，保留 Hosted 执行器，特权路径和多核尚待接入。

**第三百八十批进度**见 [常驻执行器与跨 CPU 通知](../validation/common-kernel-resident-executor-20261216.md)。原 Session 的静态程序改用常驻执行器。按在线 CPU 配置队列，集中验证定向唤醒、设备完成、取消和排空。

**第三百八十一批进度**见 [原 Session 在 ARM64 EL1 执行静态 ELF](../validation/common-kernel-session-el1-20261216.md)。原 Session 首次在 ARM64 HVF 与嵌套 KVM 内执行真实 EL0 程序。解决高地址帧指针冲突，单 CPU 正常路径与七组权限测试通过。动态程序、多核与 amd64 特权入口待接入。

**第三百八十二批进度**见 [原 Session 启动 Alpine 和 Debian 动态程序](../validation/common-kernel-session-rootfs-20261216.md)。ARM64 HVF 与嵌套 KVM 通过 Alpine 和 Debian 动态程序、共享映射、抢占与定时等待。两种部署共用原发行版导入逻辑。测试仍为单 CPU 内存根文件系统。

**第三百八十三批进度**见 [原 Session 在 amd64 KVM 与 WHPX 运行 Alpine](../validation/common-kernel-session-amd64-20261216.md)。原 Session 在 amd64 KVM、WHPX 各通过 33 项，ARM64 HVF 与嵌套 KVM 各通过 46 项。两种架构共用执行层和页表生命周期，仍为单 vCPU 内存根目录。

**第三百八十四批进度**见 [原 Session 的内存容量、页表和根目录导入](../validation/common-kernel-session-memory-20261216.md)。原 Session 按启动授予的内存管理页框与内核堆，原 VFS 移除内存根目录固定容量限制。四个后端通过 178 项，跨核和运行时增减 RAM 待接入。

**第三百八十五批进度**见 [Guest 内核堆的跨 vCPU 分配、扩缩与回收](../validation/common-kernel-resident-allocator-20261216.md)。四个后端验证了双 vCPU 交叉分配与回收，原 Session 单核回归通过 178 次。原 Session 的多核调度和跨核页表失效尚未接入。

**第三百八十六批进度**见 [原 Session 的 ARM64 多核执行与跨核同步](../validation/common-kernel-session-smp-20261216.md)。原 Session 在 ARM64 HVF 与嵌套 KVM 进入双核和四核运行。amd64 仍为单核，映射变更仍需执行线程会合。

**第三百八十七批进度**见 [原 Session 的 amd64 多核与首轮 Guest gVisor](../validation/common-kernel-session-amd64-smp-20261217.md)。原 Session 已在 amd64 KVM、WHPX 使用 1、2、4 个 vCPU，两端各通过 95 个场景。ARM64 四核 HVF 复用原 gVisor 用例，400 项通过、8 项跳过。仍需扩大覆盖并接入运行时资源管理和外部设备。

**第三百八十八批进度**见 [原 Session 的多核回环网络与第二轮 Guest gVisor 对照](../validation/common-kernel-session-network-20261217.md)。原 Session 接入原有 TCP/IP 回环协议栈，四核 HVF、ARM64 嵌套 KVM、amd64 KVM 和 WHPX 各通过相同的 434 项测试。HVF 本批 2,099 项中通过 2,052 项，跳过 46 项，1 项无结果。两批累计覆盖 2,507 项。外部联网和桌面性能仍待验证。

**第三百八十九批进度**见 [原 Session 通过 virtio-net 与 Linux TAP 双向通信](../validation/common-kernel-session-virtio-net-20261217.md)。原协议栈通过虚拟网卡在 ARM64、amd64 KVM 的单核和四核完成跨 VM 双栈通信、DNS 解析、断连重连、双向文件校验和入站回连。验证使用独立测试网络。HVF 与 WHPX 的网卡后端、产品接入及公网验收仍待完成。

**第三百九十批进度**见 [原 Session 在 HVF 和 WHPX 上收发以太网帧](../validation/common-kernel-session-stream-net-20261217.md)。复用上批内核镜像，HVF 和 WHPX 验证监控器已接入共享网卡队列，单核与四核通过隔离双栈网络测试，两端 KVM 回归通过。WHPX 初次四核回连出现一次副核退出，后续压力测试未复现，根因待查。产品联网、公网与性能仍待验收。

**第三百九十一批进度**见 [原 Session 通过共用网关访问 Alpine 官方仓库](../validation/common-kernel-session-wan-20261217.md)。四核 HVF、ARM64 嵌套 KVM、amd64 KVM 和 WHPX 通过原网关访问 Alpine 官方仓库，完成 DNS、HTTPS、独立摘要比对与 apk 签名校验。修正共用 DNS 和 TCP、UDP 生命周期问题。验证使用宿主现有代理环境，产品接入、公网 IPv6 与性能仍待验收。

**第三百九十二批进度**见 [原 Session 的持久根目录与跨部署恢复](../validation/common-kernel-session-disk-20261217.md)。四核 HVF、ARM64 嵌套 KVM、amd64 KVM 和 WHPX 均完成 Alpine 安装和两次无归档重启，验证稀疏文件和日志恢复。HVF 联网写入、Hosted 读写、Guest 离线重开通过。新卷取消固定逻辑配额，显式配额继续生效。物理请求仍同步占用 vCPU，产品启动、旧终端和故障注入入口还要迁移。

**第三百九十三批进度**见 [原 Session 的交互终端与设备唤醒](../validation/common-kernel-session-tty-20261217.md)。HVF、ARM64 嵌套 KVM、amd64 KVM 和 WHPX 的单核与四核均通过 Alpine 交互、作业控制、原始字节和半关闭排空。修复设备就绪在嵌套等待中无法推进、PTY 竞争崩溃与单核空闲退出。HVF 另通过四进程并发输出和终端、持久卷、网关联合验证。旧 ARM 终端仍有 systemd、缓存故障注入和图形调用者，产品启动与桌面性能待验收。

**第三百九十四批进度**见 [原 Session 启动 Debian systemd 与系统总线](../validation/common-kernel-session-systemd-20261217.md)。四核 HVF、ARM64 嵌套 KVM、amd64 KVM 和 WHPX 通过 Debian 13 精简根目录的 PID 1 就绪、D-Bus 激活、服务管理、关机和持久卷重开，逐次核对 12 个任务。复用原发行版启动策略，修正按需缺页等待、映射与卷元数据竞争、启动挂载容量和控制台别名生命周期。完整默认服务、旧板剩余用例、产品接入和性能仍待验收。

**第三百九十五批进度**见 [原 Session 启动 Debian 默认目标](../validation/common-kernel-session-default-20261217.md)。原 Session 在四核 HVF、ARM64 嵌套 KVM、amd64 KVM 和 WHPX 上通过 Debian 13 精简根目录的两次默认目标启动、完整关机和两次冷盘检查。修复初始命名空间编号、共享挂载树移动和可恢复路径的虚拟挂载点选择。嵌套 KVM 首次捕获曾超时，单独复测 147.163 秒通过。旧板独立存储与故障注入、完整发行版、桌面和性能仍待验收。

**第三百九十六批进度**见 [首次安装发布与中断恢复](../validation/common-kernel-session-install-20261217.md)。原 Session 在归档同步、程序装载和终端准备完成后发布磁盘，随后才执行用户程序。两种部署都拒绝未发布的安装。四核 HVF、ARM64 嵌套 KVM、amd64 KVM 和 WHPX 通过发布前后进程中断、无效输入、非零退出和冷盘恢复。HVF 另通过 Debian 双启动和实时终端。新磁盘设备协议要求内核与监控器一同更新，已发布的磁盘格式不变。

**第三百九十七批进度**见 [原 Session 接管 io_uring](../validation/common-kernel-session-uring-20261217.md)。两种架构经原 Linux 调用层和 VFS 运行用户态环测试，删除旧 Guest 专用实现及映射、固定页分支。修复跨进程缓冲区组和匿名文件身份。HVF 和两种 KVM 各通过 12 项，WHPX 通过 11 项。Windows 稀疏文件的 KEEP_SIZE 仍不支持，链接取消和重提已验证。

**第三百九十八批进度**见 [稀疏文件实际预留及跨部署恢复](../validation/common-kernel-session-reservation-20261217.md)。修复 Windows 私有盘 KEEP_SIZE。原 VFS 与设备共享预留、增长、截断和配额恢复。四个后端各通过 16 次四核启动。Windows 快照在 macOS Hosted 和 HVF 接续成功，旧监控器在预留释放后恢复读取。升级与回退须保留完整卷及可选的 reservations-v1 目录。

**第三百九十九批进度**见 [通用内核运行完整 code-server](../validation/common-kernel-session-code-20261217.md)。原 Session 在 HVF、amd64 KVM 和 WHPX 上运行完整 code-server 4.141.0 发行包，通过服务、终端、SQLite 和重启读回。共用 io_uring 的 epoll 控制和 VFS 句柄复用。WHPX 最终安装及版本查询 10.531 秒，IPv4 服务全程 8.420 秒。ARM64 嵌套 KVM 性能异常，桌面交互与 Hosted 对照仍待验收。

**第四百批进度**见 [Guest 页表按范围撤销与共享 VFS 连续读取](../validation/common-kernel-session-mapping-delta-20261217.md)。两种架构的 Guest 根复用生产 Memory 的映射变更记录，VFS 合并连续冷页。WHPX 同盘交错测量中，code-server IPv4 全程中位数从 7.919 降到 5.932 秒。amd64 KVM 最终版通过，单独替换页表的中间版本有一次服务停顿待查。浏览器和 Hosted 性能仍待验证。

**第四百零一批进度**见 [Guest 定时续跑与同核唤醒](../validation/common-kernel-session-quantum-20261217.md)。两种架构复用原 Session 的让出条件，四个后端通过同核抢占和唤醒。WHPX 的 code-server 样本中 87.6% 的用户态定时中断可以续跑，进入虚拟处理器的次数和全程耗时变化很小。旧版一次超时，四核均在休眠，新版一次耗时 10.888 秒，仍需定位。

**第四百零二批进度**见 [协议唤醒与并发打开](../validation/common-kernel-session-wake-open-20261217.md)。原 Session 修复协议等待，原 VFS 将设备打开移到缓存锁外。HVF 同盘并发打开从 9/10 到 30/30，WHPX 和 KVM 各 3/3。WHPX 的 code-server 八次中位数 6.038 秒，监控器可见的运行调用与同步磁盘请求仅差四次首次进入。已加超时诊断，先前四核休眠仍未定因。

**第四百零三批进度**见 [桌面环境的 Guest 前台命令](../validation/common-kernel-session-product-20261217.md)。macOS 与 Windows Dev 的环境命令可显式选择 Guest 离线执行，已验证 Guest、Hosted、Guest 连续重开同一 Alpine 卷。沿用实例锁与原 Session，默认部署保持不变。下一步接入交互终端和后台生命周期，同步迁移旧调用者并扩大兼容性对照。

**第四百零四批进度**见 [桌面产品命令接入原 Session 交互终端](../validation/common-kernel-session-product-tty-20261217.md)。显式 Guest 前台命令支持 `--pty`，复用原 Session 的终端与作业控制。macOS HVF 通过宿主 PTY 与重定向测试，Windows Dev WHPX 通过重定向与同卷交接。Windows 原生窗口操作待验。下一步接入后台生命周期和实例内执行。

**第四百零五批进度**见 [常驻 Guest 与实例内命令](../validation/common-kernel-session-product-resident-20261217.md)。macOS HVF 和 Windows Dev WHPX 通过显式离线常驻启动、并发命令、带任务重启、停止和同卷 Hosted 读回。原命令服务复用于裸目标。命令连接和原生终端取消固定数量限制。下一步接入常驻系统服务和已有网络设备，继续按调用者清理旧板。默认部署仍为 Hosted。

**第四百零六批进度**见 [桌面常驻 Guest 的 systemd 生命周期](../validation/common-kernel-session-product-systemd-20261217.md)。macOS HVF 与 Windows Dev WHPX 通过精简 Debian 的常驻 systemd、系统总线、重载、重启、停机与 Hosted 同卷读回。原 Session 管理 PID 1 和登录命令。默认保持 Hosted。下一步接入已有网络设备并继续按调用者清理旧板。

**第四百零七批进度**见 [桌面 Guest 的出站网络与离线隔离](../validation/common-kernel-session-product-network-20261217.md)。HVF 和 Windows Dev WHPX 复用原网络栈与以太网网关，通过 DNS、HTTPS、APK 签名验证、并发路由查询和重启后的离线隔离。默认保持 Hosted。继续检查原 VFS 的 Unix 文件描述符传递和 Firefox 多进程启动，按实际接管情况清理旧板。

**第四百零八批进度**见 [多核 Unix 描述符传递和用户内存等待](../validation/common-kernel-session-rights-20261217.md)。原 VFS 的 Unix 套接字与 io_uring 共用所有权图，Guest 内存竞争复用原系统调用的挂起与恢复。四核 HVF、ARM64 KVM 和 WHPX 通过描述符传递、MSG_PEEK 与最后关闭。HVF 单字节往返样本出现约 10.5% 开销，Firefox 本地截图仍超时。后续继续核对多进程等待和无竞争时的复制开销。

**第四百零九批进度**见 [地址空间暂停期间的缺页唤醒](../validation/common-kernel-session-page-wake-20261217.md)。原 Session 调度队列保留任务在检查页面前被抢占时的唤醒。HVF、ARM64 KVM 和 WHPX 多核回归通过。四核 HVF 新卷上 Debian Firefox 首次和连续五次重启通过本地截图与主命令退出校验。反复强停的旧配置仍超时，部分子进程有 seccomp 告警。交互窗口、WHPX 浏览器表现和单字节开销仍待验证。

**第四百一十批进度**见 [Firefox 跨架构渲染与 WHPX 同机对照](../validation/common-kernel-session-firefox-20261217.md)。原 Session 在 x86-64 KVM 和 WHPX 的 Firefox 静态截图与 HVF 一致。四核 HVF、WHPX Guest 和 WHPX Hosted 跑通键盘、滚轮、两轮滚动与 216 张图片。WHPX Guest 的突发图片加载明显落后于 Hosted，主要差距在最后响应到解码完成之间。HVF 1 GiB 交互负载仍有分配失败导致整机停止。优先排查内存压力与任务等待，继续保留 Hosted 默认路径，实际窗口与 GPU 待验。

**第四百一十一批进度**见 [通用分配器的小对象布局与占页](../validation/common-kernel-session-slab-20261217.md)。Guest 共用分配器按页内容量和对齐确定小对象步长，四个后端通过跨核回收。四核 HVF 的 Firefox 交互两组分别少占约 214 和 328 MiB，x86-64 KVM 和 WHPX 的静态渲染堆峰值也下降。1 GiB 仍有整机分配失败。继续处理页回收、弹性授予和分配失败，WHPX 图片加载回退仍待定位。

**第四百一十二批进度**见 [页帧元数据、文件写入与硬件映射记录](../validation/common-kernel-session-metadata-20261217.md)。原 Memory 的帧表和 fork 暂存按物理堆分页，Hosted 保留直接索引。文件写入暂存失败返回 ENOMEM，硬件映射增量缓存扩容失败走原完整刷新协议。四核 HVF 2 GiB 通过 Firefox 交互，1 GiB 在执行视图申请 8 KiB 时仍整机退出。优先把物理内存压力接入原回收与任务等待路径，保留 WHPX 图片性能验收。

**第四百一十三批进度**见 [物理内存压力、映射写回与进程恢复](../validation/common-kernel-session-pressure-20261217.md)。常驻物理堆接入原内存回收、异步写回和任务等待，按订阅保留 PSI 明细。四核 HVF、KVM、WHPX 均通过 128 MiB 缺页耗尽后的父进程恢复。2 GiB 通过 HVF Firefox 交互及 x86 双后端截图。1 GiB HVF 仍在匿名映射变更整理时整机退出。后续集中处理映射批量变更与连续内核虚拟分配，保留 WHPX 交互性能和 Hosted 全量回归验收。

**第四百一十四批进度**见 [连续虚拟分配与跨核回收](../validation/common-kernel-session-scatter-20261217.md)。常驻内核多页分配在连续物理段不足时用离散页提供连续虚拟地址。四核 HVF、KVM、WHPX 共 11 轮强制碎片、跨核回收与同地址复用通过。2 GiB 通过 HVF Firefox 交互和 x86 双后端截图。1 GiB 最终仍因 fork 克隆页索引时分配失败整机退出。优先处理进程创建的资源与失败回滚、映射回收和快照重建成本，保留 WHPX 窗口和 Hosted 全量验收。

**第四百一十五批进度**见 [第 415 批同机执行与 Firefox 基线](../validation/common-kernel-session-execution-20261217.md)。五对 WHPX 测量中 Guest 的 getpid 更快，保留 4,096 个可写共享页时，无关匿名页的保护往返却约为 Hosted 的 26 倍。Firefox 收齐图片响应后仍有明显延迟，优先对照真实脏页登记。1 GiB HVF 的 fork 仍会因分配失败整机退出。

**第四百一十六批进度**见 [第 416 批共享页写入采集](../validation/common-kernel-session-writes-20261217.md)。生产 Guest 复用写入登记和提交，amd64 与 Hosted 共用脏位处理，AArch64 在会合后重新设置写保护。WHPX 五对只换内核的 Firefox 图片完成中位数由 3,849 降至 1,056 ms。另五对同期 Guest 与 Hosted 分别为 1,107 与 1,472 ms，Guest 启动仍慢，未排除 Hosted 回退。1 GiB HVF 在进程创建和并行视图重建时均可因分配失败退出。

**开发分支**为 `codex/common-kernel`，覆盖通用内核迁移和 Vulkan 接入。从 Runtime 最新 `main` 开始，涉及配套产品时在对应仓库沿用同名分支。每批验证通过后及时合回各自的 `main`，同步配套 Runtime 引用。后续批次从已合入的最新版本继续。

**把所有现有产品迁移到一套通用内核。** 先在现有运行方式下统一实现，再将同一内核编译为虚拟机内的特权映像。在有硬件虚拟化的桌面上，目标是让普通缺页、短系统调用和线程唤醒在 VM 内完成。移动端继续直接在宿主进程里运行同一套内核逻辑。Hosted 和 Guest 只描述内核部署位置。迁移过程中不并行维护两套 Linux 语义。

本文的开发范围到现有平台迁移验收为止。**迁移完成前不开发 Tramix**，包括启动原型、定制 Linux、PID 1、设备适配和系统镜像。末节只记录未来的部署约束，当前阶段无需为它编写接口或做验证。

[部署选择](#1-部署选择) · [现有证据](#2-现有证据) · [代码边界](#3-代码边界) · [迁移规则](#4-迁移规则) · [内存](#5-内存) · [任务与系统调用](#6-任务与系统调用) · [同步与互斥锁](#guest-内核同步与互斥锁) · [内核栈与寄存器](#内核栈与寄存器) · [SIMD 选型](#simd-选型) · [外部资源](#7-外部资源) · [Vulkan 实施](#vulkan-半虚拟化设备) · [开发顺序](#8-开发顺序) · [验收](#9-验收) · [SIMD 对照实验](#simd-对照实验) · [发布与回退](#10-发布与回退) · [未来的 Tramix](#11-未来的-tramix)

## 1 部署选择

做三个相互独立的选择。

1. **内核跑在哪里**。Hosted 模式把 Linux ABI、任务、虚拟内存和文件语义放在宿主进程中。Guest 模式把这些职责放在 VM 的特权级内，amd64 使用 Ring 0，AArch64 使用 EL1。两种模式都运行 Trames 自己实现的内核。
2. **应用指令怎么执行**。硬件后端在同指令集机器上直接执行用户代码。软件后端使用解释器、静态原生函数或条件允许时的 JIT。Hosted 持续支持 KVM、HVF 和 WHPX。新增 Guest 部署后，两种部署各自保留同架构的硬件执行能力。
3. **谁提供外部资源**。现有产品继续拥有窗口、持久化目录、网络出口和设备权限。两种模式可共用宿主资源实现，调用方式随部署位置改变。

```text
Hosted
宿主产品进程
  ├─ 通用内核 → 本地资源实现
  └─ 用户态执行
       ├─ 解释器 / JIT / 原生函数
       └─ 硬件 VM 中的用户程序和小型监控代码（长期支持）

Guest
宿主产品进程
  ├─ 资源实现、生命周期、内存额度
  └─ VM 管理、外部请求与完成通知
       ↕ 已授权内存及事件
      VM
       ├─ 通用内核、页表、调度
       └─ Linux ABI 用户程序
```

| 现有产品 | 迁移起点 | 新路径及准入条件 |
|---|---|---|
| iPhone / iPad | Hosted，解释器与静态原生函数 | 直接复用内核改进。无须虚拟化、可执行内存或模拟特权级 |
| Android | Hosted，解释器与原生函数 | AArch64 JIT v2 独立选择和验证。普通应用无须访问 KVM |
| Linux | Hosted + KVM | 建议先在 amd64 KVM 上验证 Guest，再用 AArch64 KVM 校验第二种架构 |
| Windows | Hosted + WHPX | amd64 Guest 的第一条产品验证线，尽早对照 Alpine 和 Debian |
| macOS | Hosted + HVF | AArch64 Guest 独立验证异常、页粒度、计时及睡眠恢复 |

选择 KVM 作为首个实验平台是为了尽快隔离内核启动、内存和中断问题。WHPX 从第一阶段开始测量，不能用 Linux 的性能代替 Windows 放行。移动端长期使用 Hosted。每个桌面硬件后端验收后只维护选定的生产路径。当前执行限制见[后端说明](../architecture/execution-backends.md)和[软件执行](../architecture/software-execution.md)。

## 2 现有证据

### 已经做到了什么

- WHPX 为需要通知的共享写映射保留登记。一个地址空间的硬件执行者全部退出后检查叶页表项的脏位，只有命中的页进入[提交流程](../../crates/trames-memory/src/parallel/commit.rs)。清除脏位后推进 TLB 版本，再进入前刷新。连续文件脏页可合并通知。**干净页仍有扫描成本**，不能把零通知当成零工作量。见[写入登记](../../crates/trames-memory/src/hardware_writes.rs)。
- [amd64 监控代码](../../crates/trames-x86_64/src/monitor.S)能在已授权且已有物理存储的私有匿名 RW/NX 区域内激活 4 KiB 叶项。向前顺序访问可额外预留至多 64 KiB。同一测试中 16 个预授权页的首次读取没有增加宿主缺页次数。有硬额度约束时仍可全部回宿主。此结果只涵盖该类缺页。
- Apple Silicon 上的 Release 合成对照使用 11,468 个可写共享页，连续 100 轮无写交接。文件通知从 1,146,800 次降到 0，单次 commit 中位数从 137.79 µs 降到 6.00 µs。测试使用模拟页表和计数后端，未计入 WHPX 或真实磁盘。

### 用户能感受到多少

同机 Windows Dev，Alpine Firefox 142，未登录的哔哩哔哩首页，1280 × 888 CSS 像素，DPR 2。导航约 30 秒后按 320 CSS 像素/秒滚动两轮，每轮目标 12 秒，第二轮重走同一段。[原版与补丁对照](https://github.com/project-trames/trames-windows/blob/c374f2871ca8f7ed4c483ff9a16b11cc72042bcb/docs/validation/windows-guest-paging-20261213.md)之外，末列补记同日安装后的现场复测。

| 指标 | 原 Dev | 内存相关补丁 | 安装版 `c374f28` |
|---|---:|---:|---:|
| load 事件结束（秒） | 15.49 | 9.06 | 7.87 |
| 第一轮 / 第二轮 rAF（Hz） | 1.10 / 0.44 | 2.95 / 23.25 | 2.77 / 24.35 |
| 第一轮 / 第二轮最长间隔（毫秒） | 2283 / 6823 | 2952 / 633 | 3386 / 649 |
| 首轮新增封面（张/秒） | 0.62 | 2.05 | 2.13 |

封面按卡片第一张已完成且自然宽度至少 150 像素的图片净增量除以实际耗时计算。每列只有一次独立导航，滚动距离、内容与缓存有差异。rAF 是页面回调，不能替代最终呈现帧率。安装版首轮最长停顿反而增加，仍超过 3 秒。

**保留 WHPX，继续定位首次加载的长停顿。** 现有数据能支持继续优化共享页和缺页路径，无法证明把整个内核搬进 VM 的收益。下一步需要把停顿区间与宿主交接、图片解码、软件渲染、外部 I/O 和呈现等待分别对齐。

## 3 代码边界

**一套通用内核，一份状态，两种构建方式。** Hosted 将通用内核链接到宿主进程。Guest 将同一份源码与架构入口、内核分配器和虚拟设备驱动链接为独立内核映像。一个环境只实例化其中一种。移动端不必执行这份特权映像，桌面 VM 外也不运行第二个 Linux ABI 实现。

```text
产品入口
  ├─ Hosted 构建 → 通用内核 + 本地执行与资源适配
  └─ Guest 构建  → VM 宿主 + [通用内核 + 特权入口与外部资源客户端]

通用内核内部的依赖方向
  ABI 入口、ELF 装载
       ↓
  进程与线程、地址空间、文件描述符、VFS、套接字
       ↓
  共享对象、页与字节访问、等待与时间、资源操作契约
       ↑
  针对具体构建链接的实现
```

### 从现有仓库逐步抽取

| 当前代码 | 收入通用内核 | 留在边界外或按架构提供 |
|---|---|---|
| `trames-kernel`、`trames-execution` | 复用已有任务、信号、异常策略和架构状态契约 | 寄存器装卸、特权返回、具体执行器 |
| `trames-kernel-files` | 稀疏 FD 表、槽位生命周期、偏移和状态、文件锁、打开与路径约束、访问权限、ACL、属主授权及特权位撤销 | 表的锁实现、文件对象内容、挂载 ID 换算及最终关闭回调 |
| `trames-kernel-net` | 网络错误、IPv4 和 IPv6 地址、关闭及超时选项、消息进度与辅助数据、网络参数、命名空间套接字配额 | 平台句柄、具体后端限额及外部网络事件 |
| `trames-session` | 任务图、可运行条件、等待和唤醒、调度决策 | 产品生命周期、宿主 worker、运行预算来源 |
| `trames-linux`、`trames-elf` | Linux ABI 分派、权限、错误、阻塞与重启语义、程序装载 | 平台调用、宿主句柄与等待设施 |
| `trames-memory` | VMA、页身份、权限、COW、共享写和回收决策 | 页来源、实际页表指令、软件 TLB 和执行器失效通知 |
| `trames-vfs`、`trames-net` | 文件对象、偏移、锁、映射一致性、套接字状态及已有协议逻辑 | 持久化介质、外部网络出口、宿主资源的就绪通知 |
| `trames-native`、解释器和 JIT | 通过同一访存入口访问同一批页 | 原生替换、译码与代码缓存留在执行器 |
| `trames-kvm`、WHPX、HVF 及架构代码 | 共用启动参数、任务状态与异常结果的定义 | VM 创建、物理内存映射、运行与中断注入、特权汇编 |
| `trames-bridge`、图形与音视频相关模块 | 仅保留应用可观察的设备语义和对象生命周期 | 平台 API、窗口、硬件编解码、提交与呈现 |

`trames-kernel` 当前仍依赖 Memory、VFS 等模块。先从无宿主依赖的叶子拆起，沿实际依赖关系移动代码。每次抽取都让现有调用方立即改用新实现。只在解除依赖环、隔离目标平台或独立测试需要时拆 crate。

### 编译时检查

1. 从任务标识、状态转换、等待结果和页身份开始使用 `core` 与 `alloc`。在宿主上运行原有测试，同时为无宿主标准库的目标编译同一模块。单独写 `#![no_std]` 不能证明传递依赖已经切断。
2. 平台接口按具体操作拆分。时钟提供单调读数和定时唤醒，执行器提供让出与恢复，页提供方分配和交还区间，资源后端提交和取消请求。内核决定何时超时、唤醒谁、是否允许访问以及返回哪个 errno。
3. 普通访存和短调用使用静态分派。禁止将任意宿主闭包、裸指针、平台 FD 或宿主锁守卫作为可挂起的内核状态。保留零拷贝的作用域借用，跨等待只保存稳定身份和必要引用。
4. 明确启动栈、每 CPU 栈、分配失败、递归缺页和 panic 路径。预留处理缺页和回收所需的元数据。可恢复的额度失败走现有 Linux 语义，内核不变量破坏时停止当前环境并留下诊断，禁止带损坏状态继续执行。
5. 扩展[依赖检查](../../scripts/check-execution-boundaries.py)，阻止通用部分反向依赖宿主 SDK、解释器或虚拟化 API。按现有[任务状态](../architecture/task-state.md)和[并发边界](../architecture/coordination-boundaries.md)测试行为。

## 4 迁移规则

**不维护两套可互换的内核，不做逐系统调用的兼容桥。** 分两步降低风险。

- **先换实现，保持部署位置**。从整个 Hosted 内核横向移植标准库和宿主依赖，保留原有业务逻辑。新模块接管全部调用方，同一批变更删除旧策略和重复状态。移动端自此直接使用新模块。可暂留无状态的参数转换，须写明删除条件。
- **再换部署位置，保持实现**。实验映像从静态测试程序启动，逐渐扩大可运行负载。Guest 实验缺失的能力在测试报告里显式列出。对未实现的调用按 ABI 返回正确结果，必需能力缺失时拒绝启动相应负载。禁止偷偷转发整个 syscall 给宿主，也禁止返回伪造的成功。

| 状态 | 唯一决策方 | 其他组件能持有什么 |
|---|---|---|
| PID、凭据、信号、线程、futex | 通用内核的任务与等待对象 | worker 或 vCPU 的运行令牌、可撤销的观测快照 |
| VMA、页引用、权限、COW、脏页 | 通用内核的地址空间与共享对象 | 可失效的翻译缓存、宿主提供的物理区间和额度 |
| 文件偏移、锁、描述符、挂载与访问检查 | 通用内核的文件对象 | 外部资源句柄及实际完成进度 |
| 设备访问授权、宿主资源上限、VM 生死 | 宿主产品 | 内核持有带代际的授权和已协商的能力 |

实验版和已发布版只在独立运行中比较。单次启动固定一种部署方式，禁止把运行中的地址空间、FD 表或待完成 I/O 跨模式移交。需要旧行为做对照时使用已记录的发布版本和独立测试数据。切换默认部署只影响新实例的选择。长期保留 Hosted 硬件执行器和监控入口，分别回归 AArch64 HVF/KVM 与 amd64 KVM/WHPX。只删除重复的内核策略、状态和过渡代码。

## 5 内存

目标是让**已获额度内的普通缺页只动内核自己的页表和页对象**。跨越 VM 边界的原因应当是取得额外物理资源、外部 I/O 或宿主主动回收。宿主抢占、中断和二阶段映射异常仍可能造成退出，分别统计。

### 统一页身份

- 通用内核从进程虚拟地址查 VMA，得到匿名页或“共享对象、页偏移、代际”。权限和 COW 只决策一次。同一 memfd 在不同进程的不同地址映射到同一份数据，私有写才分离。管理元数据与字节存储分开，避免给每个执行器复制 RAM。
- Hosted 由[区域访存](../architecture/region-memory.md)及现有快速翻译缓存提供实际字节。解释器、JIT 和[原生函数](../architecture/native-allocator.md)共享权限、失效和并发规则。普通读写不增加全局锁或额外内存屏障。
- Guest 内核管理 GVA → GPA，宿主管理 GPA 对应的宿主存储和二阶段访问权限。VM 外部只接受授权区间，不长期保存某进程的用户虚拟地址。宿主连续分配粒度、用户 ABI 页大小和硬件页表粒度分别描述，不能把更大的宿主页当作授予相邻页访问权的依据。

### 从当前窗口到内核自管

| 事件 | 内核内动作 | 何时需要宿主 |
|---|---|---|
| 首次匿名访问 | 检查 VMA、额度、栈增长和 userfault 条件，从本地池取清零页并安装叶项 | 本地池不足且无法通过回收满足 |
| fork 后写 | 检查私有映射与引用，必要时复制，更新映射并完成失效 | 缺少物理存储 |
| 文件或共享内存缺页 | 查同一页缓存、有效文件长度和截断代际。命中直接映射，未命中合并在途读取 | 数据来自外部介质 |
| 保护异常、未映射、越过文件末尾 | 依地址空间规则决定信号或用户态缺页处理 | 一般无需宿主判定 Linux 信号 |
| munmap、mprotect、truncate | 撤销访问、保留必要脏信息、完成翻译失效，检查在途引用 | 交还整段存储、外部写回或撤销设备授权 |

同一页并发缺页允许竞争分配，安装前复查映射身份、权限和代际，失败方归还候选页。等待 I/O 时释放执行槽，完成后重新验证。禁止把原 WHPX 预授权窗口直接扩展为任意地址写页表的接口。

**扩容**由宿主在启动时授予初始区间和上限。内核从区间按页分配，低水位合并发出补充请求。宿主先建立对应的物理映射，再公布可用区间。额度内存、常驻内存和已承诺的逻辑页分别记账。补充被拒时先回收可释放页，再按现有分配和缺页语义处理，不能无限重试。

**缩容**由宿主发出目标和期限，内核选择空闲区间，先停止新分配，再撤映射、收集脏位、完成跨 CPU 失效，等待设备和宿主借用归还。只有确认没有引用的区间才可交还。宿主撤销二阶段映射后确认，旧代际不可复用。无法及时归还时报告被固定的字节及原因，禁止宿主强拆仍可访问的页。首版可以只回收整段空闲区间，量化碎片后再决定是否搬页。

**脏页**的收集点从宿主交接逐步移到内核需要观察写入的时刻，包括写回、撤映射、截断和版本检查。先证明所有观察方的可见性，再减少扫描。不同别名的脏位归并到同一对象，硬件写、软件写和外部设备写都要进入同一记账路径。写回过程中再次变脏不得被旧完成消息清掉。干净页不发写通知，连续脏范围可以合并，逐页状态仍保留。

**失效**沿用[共享硬件页表](../architecture/shared-hardware-tables.md)已有的撤销约束。跟踪可能缓存旧翻译的 CPU，包括已离开当前地址空间的 CPU。清脏、降权、换页和标识符复用按各架构要求完成失效与确认。分别验证 amd64 的地址空间标签和 AArch64 的 ASID、页表更新顺序及必要的 break-before-make。软件缓存按同一撤销事件失效。不得把全体 CPU 暂停放进普通缺页路径。

## 6 任务与系统调用

### 一次调用如何完成

1. Hosted 从执行器取得架构状态，Guest 从特权入口取得陷阱帧。归一化 syscall 编号、参数、返回地址和线程身份。两者进入相同的 ABI 分派与权限、过滤、跟踪逻辑。保留[现有监控代码](../architecture/x86-monitor.md)的完整寄存器交接测试，完整内核使用独立映像。
2. 以 `gettid` 验证往返，再覆盖时钟、信号屏蔽字和已在内存中的文件描述符操作。可在当前执行线程完成的调用直接返回。时钟使用共同的单调时间基准，校验 [vDSO](../architecture/vdso.md)、超时和暂停恢复的一致性。
3. 可能阻塞的调用先登记等待条件并复查，再让出执行槽。对象就绪、信号、取消、超时只能有一个完成者取得该次等待的结果。唤醒后复查用户地址和对象寿命，按 Linux 规则处理部分成功、EINTR 和重启。
4. 只有依赖外部对象时才提交资源操作。例如 `read` 的 FD 查找、文件偏移、管道就绪和用户复制由内核完成。宿主只负责必要的介质读取。已经产生外部副作用的请求不能因信号或 VM 中断被自动重放。

### 调度与并发

通用内核决定哪个线程可运行，Hosted 将其交给现有 worker，Guest 在各 vCPU 的就绪队列之间调度。宿主控制实际 CPU 时间和暂停预算，不复制 guest 线程调度器。空闲 vCPU 使用可唤醒的等待，启动时先验证单 CPU，再引入定时抢占、跨 CPU 唤醒和负载均衡。

以私有和共享 futex 验证等待协议。比较值、入队与唤醒按实际等待对象同步，共享键按底层对象和偏移构造。覆盖入队前后唤醒、重排队、线程退出、robust list、信号与超时竞争。沿用算法已有的原子和锁，不引入全局协调线程或轮询总线。

迁移单位应覆盖完整生命周期。一起验证 `clone/exec/exit/wait`、进程组、TLS、信号帧、备用栈和父子可见性。只有完整保存架构状态后任务才能换 CPU。支持暂停和恢复时区分“暂停 VM”和“Linux 线程收到停止信号”，前者不能制造一次用户可见的系统调用返回。

### Guest 内核同步与互斥锁

**Guest 内部对象的同步由 Guest 自己完成。** 锁状态、等待队列、任务进度和可运行队列驻留在内核内存中。持锁者与等待者都在运行中的 vCPU 上时，获取、释放、停放和普通唤醒不依赖宿主互斥量、宿主线程等待或逐次 VM 退出。调度器优先在本地或已有可运行的 vCPU 上投递。只有唤醒已休眠的 vCPU、缺少硬件支持的跨核通知或实际访问外部设备、介质和资源时才需要平台协助。宿主管理自己的设备、授权和硬件对象，不能持有 Guest 的内核锁替其调度。

| 同步手段 | 使用范围 | 持有期间的约束 |
|---|---|---|
| 原子操作 | 引用计数、独立状态位、额度、无竞争的获取和释放 | 只在发布或观察受保护数据时采用相应的内存次序。普通内存读写不增加屏障 |
| 短临界区与自旋锁 | 已驻留的页表项、就绪队列和等待链的有界修改 | Guest 在尝试取得锁前禁止本地抢占，嵌套时最后一层释放后才恢复。若中断处理会取同一把锁，先屏蔽相应本地中断或改成延后处理。禁止分配、析构最后一个资源引用、缺页、阻塞、外部调用和执行任意回调 |
| 可睡眠互斥锁 | 文件系统、进程管理等复杂对象的排他操作 | 无竞争走原子快路径。竞争者登记等待、归还执行槽，恢复时取得本轮授权。任何持有者遇到 I/O 或其他可挂起步骤，都要先记录进度、释放锁，恢复后复核对象身份与版本 |

**等待与恢复。** 每次等待由原任务和本次操作的身份标识。内核只保存稳定引用、已提交的副作用和下一步进度，禁止跨调度点保存锁守卫、临时借用、栈上指针或待继续执行的 Rust 调用栈。短锁只保护登记与交接，不覆盖临界区的业务操作。两类对象分别处理就绪通知与独占授权。

1. 已有资源发出就绪提示时，先尝试获取，失败才订阅并再次尝试。成功立即撤销临时订阅，失败保留可锁存的通知。恢复必须重新检查条件。Hosted 的任务和地址空间准入沿用原执行器与宿主同步设施。
2. 独占锁在短锁外准备节点，持队列锁复查空闲状态或按先后顺序排队。释放时给队首保留一次授权。若先释放后停放，调度器看到已授权就直接恢复。若先停放后释放，解锁后仅唤醒选中的任务。早到或过期的回调不能使同一执行槽同时运行两份任务。
3. 未获选的任务取消时摘除自己的节点。已获选但尚未恢复的任务取消时将授权交给下一位，无人等待才转为空闲。释放、取消和调度器投递互不嵌套执行回调。被信号中断时使用原调用的中断策略，禁止自动重做已提交的操作。
4. 调度器在原任务保护下完成停放交接。必须先保存完整现场、退回每 vCPU 的调度入口，再发布供其他 vCPU 执行的任务。将待处理唤醒与空闲标志一起复查后才能休眠，避免刚有任务入队却睡过通知。

**控制持锁者被抢占的代价。** Guest 禁止本地抢占无法阻止宿主暂停整个 vCPU。优先按对象、地址空间和队列分片，使用每 vCPU 局部缓存。准备页、回收、TLB 确认等待及复杂的 futex 比较与重排队必须与短锁内的修改分开。对超出自旋预算的竞争，退出可重试的短操作、交给调度器或改用可睡眠等待，禁止带着其他短锁睡眠。不能直接把现有的 Hosted 锁批量替换成自旋锁。

**实施与验收。** M3 统一静态同步接口、登记复查、取消、恢复和交接规则，Hosted 继续使用对象原有的同步与执行器。M4 接入 Guest 抢占计数、短锁、原生可睡眠锁和调度器，在单 vCPU 验证阻塞者释放执行槽及早到唤醒。M5 进行多 vCPU 竞争和持锁者被宿主暂停的注入，检查锁顺序、任务退出、超时、取消、死锁、饥饿与唤醒丢失。记录无竞争开销、最长不可抢占区间、自旋耗时、等待队列深度、唤醒到运行的 p50/p95/p99、跨核通知和宿主请求次数。对照 Hosted 的吞吐和尾延迟，单列硬件唤醒与资源 I/O，避免把减少宿主调用直接视为性能收益。

### 内核栈与寄存器

**进入内核、切换任务、退出 VM 分开处理。** 例如线程调用 `gettid` 后直接返回，只经历一次特权级往返。线程等待 futex 时可以在同一 vCPU 运行另一线程。宿主抢占 vCPU 时，Guest 可能正执行到保存寄存器的中途，这时不能把它当作可迁移的用户任务。

Guest 首版每个 vCPU 配一份常驻的 64 KiB 内核主栈，两侧设不可访问的保护页，另设中断栈和紧急异常栈。具体容量按最深调用链、嵌套中断和实测栈高水位调整。记录启动栈的交接和回收，限制异常嵌套深度。栈溢出或递归故障走独立入口，诊断路径不得依赖已损坏的栈或临时分配。20 个 vCPU 的主栈合计 1.25 MiB，中断栈、紧急栈和任务状态另计。Hosted 沿用现有 worker 栈。

1. **进入**。amd64 的 `SYSCALL` 入口先将用户 RSP 暂存在仅内核可写的每 CPU 区，切到内核栈，保存 RCX/R11 中的返回位置和标志、原调用号及必要通用寄存器。异常入口单独处理硬件压栈和错误码。AArch64 从 EL0 进入 EL1 后使用内核栈，在允许嵌套前保存 ELR_EL1、SPSR_EL1、SP_EL0 和所需的异常信息。汇编入口负责栈对齐与调用约定，Rust 直接借用架构陷阱帧。
2. **同线程返回**。按用户 ABI 保留可观察的寄存器，在原帧写入结果。可就地修复的缺页保留故障指令和被打断的寄存器，修复后重试。未改变的 TLS 和页表根保持原值，只执行映射变化要求的失效操作。SIMD 按下节的实验策略处理。
3. **阻塞或切换**。复用 [WaitState](../../crates/trames-session/src/run_queue.rs) 和 [GPU Pending](../../crates/trames-session/src/gpu.rs) 的思路。先登记并复查等待条件，保存调用进度、已发生的副作用和完整用户现场，正常退出 Rust 调用栈，最后才发布任务供其他 vCPU 接管。期间到达的唤醒必须保留。等待记录不得保留指向 vCPU 内核栈的指针、锁守卫或用户页借用。恢复时从明确的等待结果继续，禁止重放已生效的操作。
4. **抢占与恢复**。中断只提出重调度请求，内核在可让出的安全点切换。长循环分段并记录最长不可抢占时间。宿主可在任意指令暂停 vCPU，恢复时继续原现场。用保存中、已完整、恢复中三个阶段区分有效状态，部分保存不能发布，部分恢复不能覆盖已确认的任务记录。返回用户态前校验目标 PC、栈、特权标志和扩展状态。

切换同地址空间的线程也要换 TLS。不同地址空间还需选择正确的页表根和翻译代际。信号投递、`rt_sigreturn`、fork、ptrace 和检查点按各自 ABI 取得或更新所需现场，即使没有切换线程也可能要保存 SIMD。详见[已有任务与信号契约](../architecture/task-state.md)。

### SIMD 选型

当前 WHPX 路径下，虚拟化平台隔离宿主执行上下文与 vCPU 上下文，宿主 Rust 可以正常使用 SIMD。[现有 amd64 监控代码](../architecture/x86-monitor.md)在普通 syscall 出口已保存 FP/TLS，未变化的扩展状态可跳过恢复，内部缺页另有快路径。迁入 Guest 后，用户态与特权态共用同一组向量寄存器。内核可以使用 SIMD，但必须在第一次可能改写前保护用户现场。

**先测两个构建，暂不指定生产默认值。** B 版只为内核主体开启目标 CPU 支持的向量化，保留相同的入口 ABI 和栈约束。两者共用任务模型、系统调用和设备实现，保持用户可用指令集一致。Hosted 继续允许宿主编译器使用 SIMD。解释器、JIT、用户程序和宿主 Vulkan 后端不继承 Guest 内核的编译限制。

| Guest 构建 | 同线程普通调用和可恢复缺页 | 真正切换任务 | 主要风险 |
|---|---|---|---|
| A 整数内核 | 普通内核代码禁用浮点和 SIMD，用户扩展状态留在硬件，直接返回时零保存、零恢复 | 保存旧任务并恢复新任务的完整扩展状态 | 大块复制、清零、校验和及哈希吞吐下降 |
| B 允许内核 SIMD | 每次从用户态进入可能执行向量代码的路径前保存用户扩展状态，装入已知的内核浮点环境，返回前恢复目标用户状态 | 沿用入口已保存的用户镜像，避免把内核临时值当作用户状态再次保存 | 短调用和缺页多付一次保存与恢复，增加缓存占用 |

- **架构状态**。amd64 根据实际启用的扩展选择 XSAVE/XRSTOR 或适用的 FXSAVE/FXRSTOR，覆盖 x87、MXCSR、XMM 和已启用的 YMM 上半部。按能力决定保存区长度、对齐和掩码。AArch64 首版覆盖 Q0–Q31、FPCR 和 FPSR。未实现保存、恢复和信号语义的扩展不对用户开放。任务切换时立即交还正确的扩展状态，不采用跨任务延迟恢复。
- **编译约束**。A 从 [x86_64-unknown-none](https://doc.rust-lang.org/rustc/platform-support/x86_64-unknown-none.html) 和 [aarch64-unknown-none-softfloat](https://doc.rust-lang.org/rustc/platform-support/aarch64-unknown-none.html) 起步。两版在保护用户现场之前、恢复之后以及中断和紧急处理期间都只使用整数代码，嵌套异常不能覆盖外层用户镜像或内核临时向量。核对汇编与 Rust 的 ABI，检查最终链接产物，包括 LTO、编译器内建函数和隐式内存复制。仅凭 soft-float ABI 或源码没有浮点类型不足以证明安全。参见 [Linux 内核浮点使用说明](https://docs.kernel.org/core-api/floating-point.html)。
- **可选方案 C**。仅当 A 的批量处理退化且 B 的短调用开销过高时，再试隔离的 SIMD 函数。首次使用前保护用户状态，同一次内核调用内复用保存结果。明确嵌套、异常退出和抢占规则，禁止跨阻塞点持有临时向量状态。先与整数复制方案对照，再决定是否值得增加这条路径。

## 7 外部资源

把资源边界放在内核语义结束的地方。Hosted 就地调用，只有 Guest 需要跨 VM 的传输协议。不要为了统一接口让 iPad 的一次本地读取也经过打包、排队和通知。

### 最小外部协议

- **启动**。宿主加载匹配的内核映像，提供只读启动参数、可用与保留物理区间、CPU 拓扑、时钟、初始根文件系统句柄、请求区和事件入口。双方核对协议版本、必需特性和长度。内核完成分配器、异常入口、时间和第一个任务初始化后确认就绪。禁止以返回一次 VM exit 作为启动成功标准。
- **提交**。固定布局的描述符携带环境代际、请求号、操作、资源句柄及代际、授权区间、偏移、长度和访问方向。宿主在使用前复制并验证描述符，检查整数溢出、权限、生命周期和额度。禁止把 guest 指针或宿主原始句柄直接当作授权。用户页不能改写内核控制区。
- **通知**。首版先用有界请求区和明确的完成通知测量成本。只对外部 I/O 批量提交，空转非空时通知，消费者睡眠前重新检查。所有权发布与获取在必要边界配对。队列满时让出执行槽并施加背压，保留取消、回收和关闭所需的进度。使用现有执行和事件设施。
- **结束**。每个请求只结算一次。取消先确认操作是否已生效。迟到的旧代际完成不能触及新环境。设备失联或 VM 崩溃后先停止提交并排空引用，再回收授权。不能确定结果的非幂等写入进入恢复流程。把“请求已接收”“数据已写入”“已持久化”分别记录。

### 按负载接入

| 顺序 | 通用内核处理 | 宿主提供 | 首个端到端验证 |
|---|---|---|---|
| 1 控制台与时间 | TTY 状态、等待、定时器 | 输入字节、输出、时钟和唤醒 | 静态程序读写与睡眠、空闲无忙等 |
| 2 根文件系统 | 路径解析、权限、文件对象、页缓存、映射、同步语义 | 既有持久化后端的对象读写、同步和错误 | Alpine 启动、写文件、重启校验，覆盖 ENOSPC 与截断 |
| 3 网络与 IPC | 管道、Unix socket、epoll、套接字及现有协议栈逻辑 | 宿主网络出口或获准的外部连接 | Debian code-server 登录、终端、文件监视、断线重连 |
| 4 窗口与输入 | 共享缓冲区、帧提交、就绪和释放 | 窗口事件、键鼠、最终呈现时间 | 软件缓冲区显示、缩放、输入、关闭重开 |
| 5 图形和音视频 | 资源身份、提交顺序、同步和回收 | 现有 GPU、音频、编解码后端 | Firefox 滚动、播放、暂停恢复和设备丢失 |

优先复用[环境导入](../architecture/environment-boot.md)、[持久化](../architecture/private-storage-sync.md)、[网络](../architecture/packet-networking.md)和[显示生命周期](../architecture/display-lifecycle.md)。保持现有数据格式和单写者约束。宿主不再建立一份拥有 Linux 语义的可写页缓存。先测拷贝、队列等待和宿主处理的独立成本，只对确有收益的缓冲区增加共享授权。GPU 完成信号和用户释放均满足后才能重用存储。

### Vulkan 半虚拟化设备

**把 Vulkan 接到通用内核的外部资源接口上。** 应用继续使用 Vulkan ICD，Firefox 可经 Mesa/Zink 进入同一路径。Windows、Linux 和 macOS 的 Guest 构建共用命令格式、资源身份、等待和完成语义，宿主分别实现驱动调用、图像共享和窗口呈现。iPad、Android 等 Hosted 构建直接调用本地后端，不承担跨 VM 排队成本。

```text
应用 → ICD 录制命令 → Guest 内核提交授权批次
                          ↓ 共享内存请求区
                    宿主校验并提交原生 Vulkan → GPU → 窗口合成
                          ↓ 完成记录与事件
                     Guest 内核唤醒等待线程
```

**当前起点**。[ICD 批处理](https://github.com/project-trames/trames-ipad/blob/a22208d9/accelerator/vulkan/command-batch.inc)已支持 64 KiB Command Tape。支持的命令可以合并，在结束录制、容量用尽或遇到必须立即执行的操作时提交。一次批量提交可能只覆盖一帧的一部分。资源创建、查询、队列提交、获取交换链图像和呈现仍需单独统计。[录制实测](../validation/vulkan-recording-20261203.md)涵盖 HVF 和 KVM 的指定负载，WHPX 仍需独立测量。

Windows 当前在[呈现时](../../crates/trames-vulkan/src/backend/wayland.rs)为每帧建立[独立 GPU 快照](../../crates/trames-vulkan/src/backend/wayland/windows.rs)，涉及图像分配、命令池和命令缓冲区创建、GPU 复制、完成 fence、Win32 句柄导出和呈现进程导入。正常 GPU 呈现无须把整帧读回 CPU。以 2560 × 1776、每像素 4 字节为例，一次完整复制的图像载荷约 17.34 MiB，60 FPS 约 1.02 GiB/s。实际读写流量、资源创建耗时和等待时间需分开测量。内核迁入 VM 后，这些工作仍在。

#### 实施顺序

| 阶段 | 交付内容 | 验证重点 |
|---|---|---|
| M0 基线 | 用同一帧号串联 ICD、WHPX、宿主驱动、GPU 和呈现进程，区分命令数、批次数、实际退出次数和串行往返次数 | 空往返、固定批次、离屏渲染、窗口呈现逐层对照。分别记录冷启动和预热后的结果 |
| M3 资源模型 | 复用已有对象图与[录制依赖](../architecture/vulkan-deferred-recording.md)。图像、缓冲区和管线驻留宿主，Guest 使用带代际的资源 ID。满足映射约束的 CPU 可见内存直接共享，其余按需传输 | 同一静态资源只上传一次。验证别名、非一致性内存刷新与失效、销毁后在途引用及显存预算 |
| M5–M6 提交与等待 | 通用等待机制就绪后接入有界共享请求区和完成区。首先跑通计算、离屏读回，再做窗口接入 | 验证命令顺序、同步结果、取消、队列满、设备丢失、超时和完成事件竞争 |
| M6 Windows 呈现 | 先复用命令池和同步对象，再验证预分配共享图像、一次导入和跨进程复用。最后评估直接共享渲染目标以消除快照复制 | 分步对比各项成本。检查缩放、重建、混合 SHM 子窗口、慢消费者、断连和旧图像回收 |
| M7 放行 | 每个平台按实际支持的共享和同步能力选择呈现实现 | 核对像素、帧序、内存峰值、输入延迟和最终呈现。缺少可靠所有权交还时保留快照方式 |

**提交与等待**。ICD 在各自的命令缓冲区录制，沿用不同命令池并行的边界。允许多个已就绪批次共用一次宿主通知。宿主先取得稳定的命令快照，校验授权、长度和依赖，再提交驱动。必须同步返回结果或错误的调用保留完成点。每个队列遵守原提交顺序，跨队列依赖由实际同步对象表达。分别记录宿主接收、驱动提交、GPU 完成三个时刻，禁止把入队当作 GPU 完成。

等待 fence、timeline semaphore 或空闲图像时，Guest 登记等待并复查状态，阻塞线程交回执行槽。宿主通过现有事件设施发布完成记录，合并唤醒通知。超时为零的查询立即返回。对当前 [Present 重试](https://github.com/project-trames/trames-ipad/blob/a22208d9/accelerator/vulkan/wsi.inc)单列 `VK_NOT_READY` 次数及等待时间，优先用资源就绪通知取代定时重试。不能增加轮询总线或专用协调线程。

**持久化共享图像**。在同一适配器上按交换链代际建立有限数量的图像槽，首次导入后复用。生产者完成写入并交出所有权，消费者等待对应信号后合成，读取完成并归还所有权后才允许再次写入。GPU 完成和帧租约归还都要确认。慢消费者触发背压，不能覆盖在读图像。重建时停止分配旧槽，待旧代际排空后回收。保留句柄验证和预算限制，跨设备或同步能力不足时不启用直接共享。

## 8 开发顺序

按依赖推进，各阶段都有可在现有产品或测试运行器上复现的结果。以下顺序只涉及 Trames。每行的退出条件用于判定该阶段完成。2026-12-14 调整开发顺序，当前优先推进 M4，M3 尚未完成。

**M4 先行范围**。先用单 vCPU、固定内存、静态用户 ELF 验证 amd64 KVM 的特权入口、内核栈、寄存器恢复和通用内核短调用，再接预授权缺页、锁与调度、SIMD 对照和 WHPX。只提前补齐会阻止这条路径启动或影响隔离与正确性的依赖。

**保留验收项**。Guest 跑通后，随真实负载接入逐步完成信号递送、子任务等待中的资源查询、FD、VFS 和网络等剩余迁移。复用同一份通用内核策略，保留 Hosted 行为回归。M0 的归因、M2 的并发撤销、M3 的行为和策略统一仍须在产品切换前验收。

| 阶段 | 工作与交付物 | 退出条件与清理 |
|---|---|---|
| M0 基线 | 固定版本、负载和采样协议。给 WHPX 交接、寄存器保存与恢复、缺页、共享写、就绪等待和呈现加可关的计数与时间关联 | 同一台机器可重复冷暖对照。能解释主要停顿的时间去向并列出未归因部分 |
| M1 内核边界 | 建立无宿主依赖的构建检查。迁移任务身份、时间、等待和一个短调用，接回现有产品 | 同一份实现通过 Hosted 行为测试和无标准库编译。删除旧调用方的重复判断 |
| M2 统一内存 | 统一页身份、权限、故障结果、COW、共享写、撤销与回收。保留各执行器的翻译机制 | 解释器、原生函数、JIT 与硬件路径通过同一组并发和撤销用例。删掉重复准入与记账 |
| M3 通用内核闭环 | 统一同步接口与可恢复等待协议，迁移调度、进程生命周期、信号、futex、FD、VFS 和网络语义，外部资源改用本地适配 | 现有产品通过第 9 节行为验收。通用内核可独立链接，宿主 session 不再拥有第二套策略 |
| M4 内核入 VM | 在 amd64 KVM 接入内核原生锁与调度器，完成每 vCPU 栈、陷阱帧和 SIMD A/B 构建，先单 vCPU、固定内存、静态 ELF，再接入 WHPX 跑同一测试 | 两版通过寄存器与嵌套异常测试，普通热调用和已备页的匿名缺页均无必要的宿主请求 |
| M5 多核和弹性内存 | 加入跨 CPU 唤醒与失效、扩缩容、并发回收、暂停恢复。接入 AArch64 KVM 和 HVF，复测两版 | 验证多核锁竞争、死锁与唤醒延迟、迁移、保存中断、栈高水位及持锁者被宿主抢占。无旧映射、丢唤醒或泄漏。验证外部请求随区间数量增长 |
| M6 实际应用 | 按第 7 节接入现有产品资源。从静态 init、Alpine shell 到 Debian systemd、code-server、Firefox | 按第 9 节完成应用级 SIMD 对照并记录选型依据。在目标产品上验证生命周期和性能，列出未支持项 |
| M7 产品切换 | 每个桌面后端单独决策。确认安装、数据兼容、升级和回退后切换。移动端继续使用通用内核本地构建 | 清除重复内核策略和仅供迁移的适配。Hosted 和 Guest 分别完成硬件执行验收。发布版本、源码、配套版本引用和验证报告一致 |

### 第一批可独立合入的工作

1. **测量**。在现有 Windows Dev 上建立固定图片页和滚动回放，输出每次操作的宿主交接次数、原因、停留时间、页扫描量、图片完成数与最终呈现记录。先量化开关测量本身的成本。
2. **依赖检查**。从 `trames-kernel` 中选取不依赖 VFS 或具体 CPU 的任务身份与状态转换，建立可独立编译的最小单元和宿主测试。记录仍引入 `std` 的依赖边，逐项消除。
3. **第一条完整调用**。让两种用户 ABI 的 `gettid` 走同一任务身份来源。覆盖多线程、fork、exec 和线程退出，验证既有过滤与跟踪顺序，删除旧分派中重复读取或维护身份的代码。用同一方法处理第一个可阻塞调用。

M0 如果发现主要时间在解码或呈现，优先处理对应产品瓶颈。M1–M3 的代码统一仍有独立价值。M4 之后以实际减少的跨界成本和应用改善决定投入，不把任何单一后端的进展作为其他平台发版的前提。

## 9 验收

下面的性能数字是建议的首轮评估标准，尚未实测达成。先在 M0 测出本机噪声，再固定阈值和测试版本。调整阈值必须给出原因并重跑对照，不能用降低门槛代替修复。

### 正确性优先

| 范围 | 必测情形 | 停止切换的信号 |
|---|---|---|
| Linux ABI | 同 ISA 原生 Linux 参考、[gVisor 回归](../../tests/gvisor)、Alpine 与 Debian，覆盖两种架构 | 新增可复现的错误、挂死、过滤或权限语义偏差 |
| 内存 | 无写共享页、多地址空间别名、反复清脏再写、fork/COW、文件截断、额度耗尽、并发撤销和页复用 | 读到旧数据、越权、漏写、脏通知丢失、资源持续增长 |
| 调度 | 单核和多核、抢占、信号与超时竞争、睡眠唤醒、空闲、暂停与恢复 | 丢唤醒、重复完成、阻塞占满执行槽、持续空转 |
| 外部资源 | 队列满、错误长度、旧句柄、取消、宿主断开、磁盘满、写回中止、设备丢失 | 重放有副作用的操作、越界、崩溃后损坏已确认持久化的数据 |
| 移动端 | iPad 与 Android 真机，冷启动、终端、安装包、浏览器、前后台和内存压力。Android 分开测解释器与可用的 JIT | 需要新增平台特权、启动失败、热路径退化或系统更频繁回收应用 |

按改动范围先跑受影响模块，涉及共享平台路径同时检查 Apple 与 Linux 构建。切换前按[现有验收规则](../architecture/acceptance.md)跑完整产品回归，记录跳过项、旧失败和新增失败。交叉编译只证明构建。硬件异常、中断、图形和电源状态需要目标机器的结果。

### 性能对照

第 414 批后按[逐项性能判定规则](common-kernel-execution-20261217.md#验收与切换)执行。Guest 在系统调用、缺页及进程通信等主要目标负载上应快于同版本 Hosted 硬件后端，其他负载不得稳定回退。当前 Hosted 同时对照迁移前版本。以下首轮体验指标不能抵消任何已确认的退化。

- **固定样本**。同机、同 CPU 数、内存上限、分辨率、后端配置和应用版本。用本地固定图片列表、固定脚本与输入轨迹测冷启动、首次滚动、反向及重复滚动。另测线上首页，单列网络、内容和滚动距离。每组至少五次独立启动，交错版本顺序，报告每次原始值、中位数及最差值。帧和请求按足够长的事件序列计算 p95 / p99。
- **分清贡献**。用固定旧版对比 M3 Hosted，衡量通用化开销。再用同一源码对应的 Hosted 基准与 Guest 实验构建对比部署位置。按阶段保存结果，无须在生产环境维持一组兼容开关。记录 guest 实际执行、VM 退出处理、等待可运行、外部请求排队、资源处理和全体暂停。并发区间不能简单相加。
- **内存**。每千次缺页分别记录本地解决、外部取页、扩容与回收次数。预热后对已授权且有可用页的连续匿名访问，目标为零次因该类缺页请求宿主。对无写共享页测量页数增长时的扫描时间，要求零伪写通知。另报常驻峰值、固定页、碎片、回收时间及宿主 CPU。
- **Firefox**。分别采请求完成、解码完成、有效封面新增速率、rAF、合成提交、最终呈现和输入到画面变化。固定负载建议先争取首次滚动和重复滚动均达到平均每秒 30 个不同的呈现帧，帧间隔 p95 ≤ 100 ms，无反复超过 500 ms 的停顿。无最终呈现数据的平台标记缺测。图像吞吐按相同内容和滚动距离比较，缓存命中另列。
- **Vulkan 边界**。在宿主原生可稳定达到 60 FPS 的固定负载上，建议以预热后每帧虚拟化新增的关键路径耗时 p95 ≤ 1 ms 为目标。60 FPS 的整帧预算约 16.67 ms。另报 p99、最长帧和未呈现帧。120 Hz 留作后续评估。这个预算与 Firefox 首轮每秒 30 帧的体验目标分别判定。
- **Debian code-server**。拆开服务启动到监听、HTTP 就绪、登录到编辑器可输入、打开终端、输入回显、保存、文件监视和重连。记录超时比例及最长无进展区间。只通过健康检查不能放行。
- **移动端**。与迁移前同设备版本比较，建议启动和固定工作量耗时中位数退化不超过 5%，常驻内存峰值增长不超过 10%。另报空闲 CPU、过热降频、后台恢复和系统终止。超过噪声范围的回退先定位到具体抽取步骤。

### SIMD 对照实验

**先确定迁移本身的成本，再比较 SIMD 策略。** M0 重测当前产品，M3 留下同一通用内核的 Hosted 对照。M4 起用同一提交分别构建 Guest A、B，除内核 SIMD 编译与保存策略外，固定工具链、优化级别、用户 ELF、可见 CPU 特性、vCPU 数、内存和设备配置。沿用上面的交错采样方法，按架构和后端分别报告。历史 [WHPX v2 测量](https://github.com/project-trames/trames-windows/blob/c374f2871ca8f7ed4c483ff9a16b11cc72042bcb/docs/validation/windows-whpx-v2-20261209.md)中纯 OUT 往返约 3.7 µs，仅作量级参考。

#### 先验证现场完整

1. 两个任务分别写入不同的整数、TLS、浮点控制字、状态位和向量位型。穿插短调用、缺页、信号嵌套、修改后返回、fork、ptrace、阻塞、同核切换和跨核迁移。按 ABI 逐位核对，覆盖 amd64 的 YMM 高半部和 AArch64 的全部 Q 寄存器。B 版另用测试函数主动改写内核向量与浮点控制状态，确认用户状态恢复且任务间不串值。
2. 在保存、切栈、恢复和返回前注入宿主暂停与取消，测试嵌套中断、保护页、故障恢复和非法返回现场。检查任务没有提前发布、系统调用没有重放。故意漏恢复一个向量寄存器的负对照必须失败。
3. 对照单 vCPU、多 vCPU 和宿主 CPU 竞争。让持锁 vCPU 暂停，记录其他 vCPU 的自旋时间、唤醒延迟、不可抢占区间和最大栈占用。出现寄存器污染、栈越界、丢唤醒或进度停滞立即停止放行。

#### 再比较成本

| 测项 | 测量方法 | 建议目标 |
|---|---|---|
| 入口与短调用 | 固定测试入口测空往返，另用原始 `gettid` 走完整分派。批量计时扣除空循环，单列尾延迟 | 预热后每次耗时中位数分别低于 500 ns 和 1 µs |
| 寄存器与翻译 | 分别计数保存、恢复、TLS 装载、TLB 刷新和按原因划分的 VM 退出 | 同线程无映射变化时零额外 TLB 刷新。A 的普通调用零 SIMD 保存与恢复。B 的单次普通入口各一次 |
| 缺页与调度 | 已备匿名页首次读写、同进程 futex 往返、跨进程唤醒和迁移分组测量 | 前两项无需为缺页修复或本地调度退出 VM。宿主抢占、中断及外部资源请求单列 |
| 用户计算 | 相同用户 ELF 的整数及 SIMD 循环，分别测持续运行和穿插短调用 | 持续运行耗时相对迁移前各退化 ≤ 2% |
| 数据处理 | 分别测小块、4 KiB、1 MiB 和超过末级缓存的复制、清零、校验和及哈希，核对输出。A 版另测 amd64 的 REP MOVSB/STOSB、AArch64 的 LDP/STP 和允许使用时的 DC ZVA。另测文件复制和网络吞吐 | 大块复制吞吐相对迁移前下降 ≤ 10%。分开报告内核处理和外部 I/O |
| 产品体验 | 同规模编译、Geekbench 子项、Firefox 冷暖滚动与输入延迟、code-server 终端回显。移动端独立复测 Hosted | 满足对应应用门槛。iPad 固定解释器工作量耗时退化 ≤ 3%，其余移动端指标沿用第 9 节的通用标准 |

**选型**。先排除正确性失败的构建。若 A、B 都满足目标且端到端差异落在噪声内，优先选择 A，减少热入口的状态操作。若 B 在真实负载上有可重复的净收益且短调用和尾延迟达标，可直接采用 B。若两版都退化，先检查双重调度、锁竞争、内存和外部 I/O，只有证据指向 SIMD 取舍才评估 C。M7 记录每个目标的选择与未达项，移除仅为对照引入的生产分支，保留可复现的基准与构建记录。

### Vulkan 成本归因

用同一适配器、驱动、着色器、输入与帧序列，对照宿主本地重放、Guest 离屏重放、Guest 窗口呈现。前两组使用同一宿主后端。校准跨时钟时间戳，按帧关联请求和完成。对照相同操作的本地耗时，逐帧估计额外的封包、校验、通知、跨界排队和唤醒延迟，剔除相互重叠或被 GPU 工作隐藏的时间，再取分位数。不能直接相减两组 p95。驱动、GPU 执行、快照与跨进程导入、合成及垂直同步分别报告。无法区分的时间标为未归因，不能据此宣布满足预算。

例如，假设一次纯往返为 20 µs，20 次完全串行往返占 0.4 ms，100 次占 2 ms。该示例只解释批处理的意义，实际预算以 WHPX 测量为准。最后用 Firefox 固定图片页和真实首页检查输入到显示的完整链路，确认没有通过加深队列换取吞吐。

**决策规则**。正确性问题直接阻断。只有在目标后端的可重复瓶颈上看到超出噪声的改善、满足产品体验目标且其他负载无明显退化，才切换到 Guest。若退出次数下降而用户等待未变，停止扩大迁移范围，回到时间线定位原因。若成本集中在图形或外部资源，不继续用搬迁更多内核代码来解决。桌面最终也可以选择通用内核的 Hosted 构建。

## 10 发布与回退

发布清单绑定产品、Runtime、内核映像、资源协议、目标架构、构建选项和数据格式。启动前校验配套关系与能力。未通过则拒绝加载并保留可读诊断。Guest 崩溃时保存有限的异常原因、最后操作和计数，避免默认收集用户内存或文件内容。

1. 先在开发版本验证。每份持久化数据只允许一个环境实例写入。用可恢复的数据副本验证安装、升级、中断恢复及重新打开。
2. 尽量将数据格式升级与执行路径切换分开发版。必须升级时先完成可验证的备份和恢复演练。禁止让旧版本直接打开不兼容的新格式。
3. 回退时结束失败实例，撤销外部授权和在途请求，恢复匹配的一整套已验证版本及兼容数据，再冷启动。无运行中切换或隐式重试。记录可能丢失的未保存会话和恢复点之后的修改。
4. 对每个产品记录最终选择、测量结果、剩余问题和已删除代码。仍有产品在用的共享模块保留。只为实验保留的旧内核、重复状态和临时转换接口全部移除。

**迁移完成的定义**是所有现有产品均使用通用内核，原有 Linux 语义只剩一份实现，移动端通过真机验收，每个桌面后端有已验证且明确选定的生产部署方式，升级回退演练通过，旧路径清理完毕。仅成功启动一个 VM 或完成一个平台的切换都不算完成。

## 11 未来的 Tramix

**迁移完成之后再单独立项评估。** 本节只保留产品设想，当前没有 Tramix 开发里程碑、兼容接口、分支或验收任务。

设想中的机器从定制 Linux 启动，Linux 负责物理内存、硬件调度、中断和设备驱动。Trames 宿主作为 Linux PID 1 负责机器生命周期与资源管理。日常用户程序和系统服务全部在 Trames 的 Linux ABI 环境中运行。该环境有自己的 PID 1，例如发行版的 init。两者的进程号属于不同的进程空间。

未来优先评估复用已通过桌面验收的通用内核和硬件后端。若选择 Guest，宿主 PID 1 管理 VM 和资源，VM 内核管理用户进程。若硬件不具备对应虚拟化能力，Hosted 加同一种硬件后端也无法解决问题，需届时单独确定机器支持范围和恢复方式。

届时再研究[从 initramfs 启动](https://docs.kernel.org/filesystems/ramfs-rootfs-initramfs.html)、[KVM 能力](https://docs.kernel.org/virt/kvm/api.html)、固件与必要宿主辅助程序、显示与输入设备所有权、[图形缓冲区共享](https://docs.kernel.org/driver-api/dma-buf.html)、断电恢复及系统更新。现有产品运行发行版 init 的结果无法证明这些机器级能力。是否启动该项目由迁移后的实测结果和产品需求决定。
