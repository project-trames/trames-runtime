# 从现有 Hosted 内核迁移到同一份 no_std 内核

2026-12-16 · 实施计划 · 代码基线 `19226a82` · 分支 `codex/common-kernel`

**2026-12-20 起按[通用内核重构计划](common-kernel-native-execution-20261220.md)执行。** 先核对当前阶段和验证记录。下文的历史批次顺序和分支名仅供追溯，继续执行单一内核、Guest 内部自治、Hosted 全后端兼容及产品验收要求。

**2026-12-18 阶段记录**见[第 440 批提前自省](../validation/common-kernel-review-440-20261218.md)和[第 441–460 批实施计划](common-kernel-guest-devices-20261218.md)。Guest 在内核内完成线程交接，按地址空间管理硬件页表。宿主提供硬件、物理资源授权与外部设备。GPU 共用设备协议，按资源选择独显或统一内存路径。第 436 批的窗口验收和第 437–439 批的未完成项继续追踪。

本计划落实[通用内核总方案第 4 节](trames-kernel-tramix-20261213.md#4-迁移规则)。从第 290 批之后调整开发顺序。保留 M0–M7 的产品目标、性能要求、硬件验收和发布规则。P0 与 P1 已开始，见[第 291 批记录](../validation/common-kernel-hosted-std-20261216.md)和[第 292 批记录](../validation/common-kernel-hosted-io-20261216.md)。以下阶段描述验收条件。

## 1. 最终交付

把生产 Hosted 中已经验证的 Linux 内核原地移植。先让现有产品通过改造后的同一份代码运行，再把它链接到 Guest。iPad、Android 等无硬件虚拟化环境继续走 Hosted。内核部署与 CPU 后端独立选择。AArch64 的 HVF/KVM 和 amd64 的 KVM/WHPX 均长期保留 Hosted 硬件执行能力。Guest 是同一内核的新增部署选项。选择 Guest 作为产品默认值也须保留 Hosted 的硬件入口、构建和回归。Tramix 延后到迁移完成。

一次启动有自己的内核实例。两种部署共享源码、类型定义、状态转换和 Linux 可观察行为。物理页、外部资源句柄、执行槽及唤醒手段由部署提供。禁止按 syscall 回到另一套内核，也不在同一次运行中维护两套可写状态。

立即暂停在 Guest 独立补 Linux 功能，包括继续扩展专用 io_uring 镜像。保留第 290 批产物作为对照。影响移植的缺陷依旧修复，先用原生 Linux 和旧 Hosted 确认，再修权威实现，回归用例随代码迁入。按依赖类别整批迁移，按完整子系统验收 Linux 语义。每批保持生产调用链可用。

### 第 414 批后的执行顺序

从 `9a7d24e8` 起按[通用内核执行架构与性能计划](common-kernel-execution-20261217.md)推进。先在 Windows Dev 重建同版本 Hosted 与 Guest 的性能对照，同时追踪低内存时原会话的存活。集中处理共享页表、脏写、常驻执行、用户态 CPU 能力、内存生命周期、调度与外部设备。每项回到实际产品负载验证，同批清理已接管的重复实现。继续执行下文 P0–P7 的退出条件，保留 Hosted 默认部署。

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

### 第 402–414 批的执行依据

第 381–402 批已在四种虚拟化环境启动原 Session。以下是第 402 批自省时确定的任务。未完成的旧板清理、兼容性和产品验收继续纳入后续批次。

1. 先由 Windows Dev、macOS 的正式环境入口启动同一原生产 Session。复用注册表、实例所有权、授权、磁盘、登录和配置。先验证同卷部署交接和退出，再覆盖交互终端、前后台启动、停止、重启、取消、实例内执行、系统服务与设备回收。网络继续使用现有协议栈。
2. 迁移旧板剩余测试和故障注入。按调用者列出仍在使用独立文件、挂载、进程、调度、等待和图形状态的路径，接管后同批删除，无调用者的重复实现不再保留。
3. 以已有清单和执行器扩大兼容性对照。第 387–388 批在 ARM64 HVF 去重覆盖 2,507/14,543 项。补齐尚未运行的用例，按子系统处理差异，同时建立当前 Hosted、Guest 与原生 Linux 的同输入结果。不得将跨版本累计覆盖当作最终回归。
4. 在正常环境中验收完整 Debian、Alpine、Docker、code-server 编辑链路、Firefox、窗口呈现和 Vulkan。对照 Hosted 硬件、解释器和 JIT，复核移动端生命周期及性能。
5. 性能工作随产品数据安排。第 402 批磁盘计数保留作诊断，先确认耗时贡献再决定批处理。持续追踪副核异常退出、四核休眠、动态内存与资源上限，正确性问题优先处理。

## 2. 目前的复用边界

- [trames-execution](../../crates/trames-execution/src/lib.rs)、[trames-kernel-files](../../crates/trames-kernel-files/src/lib.rs)、[trames-kernel-net](../../crates/trames-kernel-net/src/lib.rs) 已支持裸目标。[trames-kernel](../../crates/trames-kernel/Cargo.toml) 的默认 hosted 特性仍需单独审查。保留已共享的队列、协议、权限及 ABI 逻辑。
- [trames-linux](../../crates/trames-linux/Cargo.toml) 直接依赖 shared、memory、elf、net、vfs 等。[trames-vfs](../../crates/trames-vfs/Cargo.toml) 又引入 platform、graphics、wayland、bridge 和 Unix libc。仅改顶层导入无法切断这些依赖。session 内的进程创建、退出、信号及执行器协作也在迁移范围内。
- [Hosted Vfs](../../crates/trames-vfs/src/lib.rs) 与 [Guest Files](../../guest/aarch64/files.rs) 仍分别持有对象。移入 guest/common 只说明代码可供不同 Guest 架构使用。统计共享时要求两端生产调用点均指向同一份语义代码。
- [第 290 批](../validation/common-kernel-uring-enter-20261216.md)证明可以共用等待参数和计时。两端仍各自推进请求，普通 Guest 的 425–427 仍关闭。单 vCPU 应用验证不能代替多核和 WHPX 验收。

### 依赖初筛

在基线逐文件扫描各 crate 的 src/**/*.rs，含测试和条件编译分支。后三列是含对应词的文件数，可重叠。锁列匹配 Mutex、RwLock、Condvar 或 OnceLock。此表只安排审计顺序，不推算完成率或重写工作量。

| crate 后缀 | 文件 | std:: | libc:: | 锁或一次初始化 |
|---|---:|---:|---:|---:|
| shared | 16 | 15 | 7 | 10 |
| memory | 95 | 82 | 12 | 43 |
| elf | 3 | 3 | 0 | 0 |
| net | 75 | 64 | 16 | 24 |
| vfs | 286 | 221 | 16 | 130 |
| linux | 152 | 97 | 0 | 39 |
| session | 96 | 68 | 0 | 33 |

第 292 批已在 11 个库关闭隐式 std 预导入。按 Linux x86_64 构建逐项复核，2,441 处显式引用中有 763 处位于普通库文件且未识别为测试项目，其中 561 处涉及同步。该数字包含文件内的条件编译分支。memory、net、vfs、linux、session 仍显式引入 std。资源错误和原有等待协议可在无 Hosted 特性时使用，原生流、外部资源、执行器与锁仍需继续迁移。

[第 293 批](../validation/common-kernel-hosted-streams-20261216.md)按类别迁移字节流，并让原 VFS 导入进度、短写和稀疏文件计费可在裸目标复用。显式 std 引用降为 2,360 处，普通库文件候选降为 740 处，其中同步仍为 561 处。五个主体库仍显式引入 std，外部句柄和执行器还需拆分。

[第 294 批](../validation/common-kernel-hosted-memory-defaults-20261216.md)横向迁移哈希容器并复用原流表，普通库文件候选剩 734 处。撤销默认进程和会话内存配额，常规验收先使用默认配置。发现额外限制时要修正实际入口并对照 Linux，显式放宽配额的结果不能代替默认验收。

[第 295 批](../validation/common-kernel-hosted-vma-20261216.md)抽取原地址空间和策略区间索引到 no_std 共享库。取消预留区独立段数上限，统一执行快照增量发布和可调映射计数。普通库 std 候选仍为 734 处。当时文件和共享映射仍受单独上限约束。

[第 296 批](../validation/common-kernel-hosted-backing-20261216.md)删除 16 GiB 映射描述符上限。共享匿名对象和收包环复用 no_std 稀疏页索引。文件映射沿用原有 VFS 和执行快照，首次访问的并行开销仍需测量。后续还要校正直接装载字节时的相对可执行文件路径。

[第 297 批](../validation/common-kernel-hosted-trace-20261216.md)已取消默认指令预算，保留显式精确预算，迁移原系统调用跟踪和诊断输出。普通库 std 候选剩 722 处，含同步 561 处。已确认 ELF 文件大小限制会误拒绝稀疏可执行文件，需要沿原有可恢复输入和映射路径改造。

[第 298 批](../validation/common-kernel-hosted-elf-20261216.md)移除执行输入的 256 MiB 门槛，五端启动与原 Session 使用文件范围读取。Guest 已删除重复的 ELF 元数据恢复循环和程序头地址算法，页表安装、任务与文件对象仍待合并。普通库 std 候选 722 处，含同步 561 处。

[第 299 批](../validation/common-kernel-hosted-dependencies-20261216.md)改为逐目标解析 Session 的实际依赖，将 engine、bridge、graphics 纳入统一迁移。14 个通用库和 8 个适配库单列，原 11 库的引用数只作为历史基线。裸目标依然会引入宿主特性，需要沿实际依赖边解除。

[第 300 批](../validation/common-kernel-hosted-locals-20261216.md)已统一执行槽局部状态，原冷缺页计数可在裸目标复用。两种 Guest 均从共享队列取得当前任务身份，删除了各自的存储。完整 Memory 和 Session 裸编译仍受宿主平台、同步和外部设备依赖阻塞。

[第 301 批](../validation/common-kernel-hosted-load-20261216.md)统一系统负载、运行时间和压力统计的整数计算。Guest 删除重复格式化，原 Session 和 VFS 按拓扑配置统计槽。调度器、CPU 亲和性以及原 Memory 对宿主同步和映射的依赖仍需处理。

[第 302 批](../validation/common-kernel-hosted-memory-access-20261216.md)将原 Memory 的原始字节操作接入两个 Guest，删除各自的用户复制实现。ELF 和 Memory 裸目标不再拉入宿主库。原 Memory 的同步、就绪通知、对象访问与剩余类型问题仍需解决。

[第 303 批](../validation/common-kernel-hosted-readiness-20261216.md)统一就绪通知与订阅生命周期。Guest 复用原互斥和完成队列的凭证，消除裸 Memory 的 11 条就绪类型错误。对象准入、一次初始化和其他锁仍需按各自保护的数据迁移。

[第 304 批](../validation/common-kernel-hosted-publication-20261216.md)迁移 Memory 的一次发布，区分可并发准备的元数据和需要独占的副作用。两个 Guest 共用启动时钟和计数换算。双架构裸目标仍有对象准入、宿主锁、线程让出等 69 条诊断。

[第 305 批](../validation/common-kernel-hosted-tlb-20261216.md)将硬件页表使用者登记、跨 CPU 失效选择和确认移入 no_std，去掉登记表的 64 槽限制。HVF、KVM 和 WHPX 的 Hosted 入口保留。完整 Memory 还有 67 条裸目标诊断，主要来自对象准入、锁与让出执行槽。

[第 306 批](../validation/common-kernel-hosted-custody-20261216.md)让原任务和地址空间准入、重入借用与唤醒同时服务两种部署。Guest 竞争返回原对象的订阅。完整 Memory 裸目标还有 64 条诊断，仍需分类处理对象锁和等待。

[第 307 批](../validation/common-kernel-hosted-requests-20261216.md)把 smaps、跨进程复制和 mm 控制的提交、撤销、批量摘取迁到同一 FIFO。Guest 只在短临界区移动状态和队列链接。完整 Memory 尚有 60 条裸目标诊断。

[第 308 批](../validation/common-kernel-hosted-page-index-20261216.md)统一共享页、映射别名与 proc 页登记。原地址空间继续决定权限、固定和撤销。双架构裸程序已执行新索引和短状态交换。完整 Memory 各剩 53 条诊断，长时间访问的区间树、物理页分配和回收仍需迁移。

[第 309 批](../validation/common-kernel-hosted-fault-ownership-20261216.md)迁移原缺页合并、用户复制片段、映射清理与写回登记。裸目标已执行原物理页持有与释放路径。完整 Memory 各剩 48 条诊断，仍需迁移共享区间、驻留记账、撤销及等待。

[第 310 批](../validation/common-kernel-hosted-region-layout-20261216.md)把原 mm 的区间、来源、映射数预检、proc 映射与用量统计集中到同一份生产模块，双架构裸程序已直接执行。Hosted 保留原读写锁，Guest 发布可共享的树根。完整 Memory 裸目标各剩 40 条诊断，硬件写入状态、驻留计费与映射撤销仍在迁移范围内。

[第 311 批](../validation/common-kernel-hosted-page-publication-20261216.md)将原物理页的写者、映射租约、回收和预留计费接到通用发布接口。两种裸目标执行了原写者模块，完整内存库各剩 19 条诊断。下一步集中处理匿名页、缺页与压力等待，以及不可重复的物理页准入。

[第 312 批](../validation/common-kernel-hosted-anonymous-faults-20261216.md)迁移匿名页仓库和 userfaultfd 等待生命周期。普通页和硬件大块在同一分片内决定归属，填页完成与等待名单同时发布。双架构裸目标各剩 15 条内存库诊断，下一步处理并行视图和映射撤销等待。

[第 313 批](../validation/common-kernel-hosted-live-mapping-20261216.md)迁移并行匿名页视图、映射准入和撤销完成等待。双架构各剩 10 条内存库诊断，继续处理压力、驻留计费和页访问等待。

[第 314 批](../validation/common-kernel-hosted-pressure-20261216.md)迁移 PSI 任务和等待。监控不占用额外配额，取消按分配轮次清理。双架构各剩 8 条内存库诊断。

[第 315 批](../validation/common-kernel-hosted-page-charges-20261216.md)统一物理页、缓存、驻留和写时复制计费。原内存库在双架构裸目标各剩 2 条宿主线程让出诊断，下一步审查页内字节锁和等待。

[第 316 批](../validation/common-kernel-hosted-memory-elf-20261216.md)让原有内存库和 ELF 装载器通过两种裸目标构建、链接与用户态执行。真实 Guest 页表和 exec 切换仍待验证。

[第 317 批](../validation/common-kernel-hosted-socket-limits-20261216.md)移除普通套接字重复额度，共用命名空间监听规则。网络栈的宿主依赖、完整 VFS 和 Guest 命名空间仍在迁移。

[第 318 批](../validation/common-kernel-hosted-packet-stack-20261216.md)让原有 TCP/IP 栈以 alloc 配置在双架构执行。下一步隔离 trames-net 的宿主资源、外部链路和等待。

[第 319 批](../validation/common-kernel-hosted-network-state-20261216.md)统一网络对象发布、DNS 报文与分帧。完整网络库仍待迁移外部 I/O、通知和复杂锁。

[第 320 批](../validation/common-kernel-hosted-task-copies-20261216.md)让内核两种部署直接依赖原内存库，共用任务参数、用户拷贝及缺页恢复。真实 Guest 地址空间与 VFS 仍待切换。

[第 321 批](../validation/common-kernel-hosted-exec-stack-20261216.md)ARM 动态 Guest 和 Hosted 共用 exec 参数导入、预算和初始栈。旧 Guest 的独立栈构造已删除。ELF 映射、VFS 和运行中栈增长仍需继续迁移。

[第 322 批](../validation/common-kernel-hosted-stack-growth-20261216.md)ARM 动态 Guest 高低地址区使用 Hosted 的 RegionLayout。删除 65,536 项数组和低地址区逐页占用表，统一初始栈、缺页扩栈、保护间距和映射计数检查。下一步继续把原内核的资源限额与 ELF 映射接到同一份地址空间，保留 Hosted 硬件执行。

[第 323 批](../validation/common-kernel-hosted-vm-limits-20261216.md)由通用内核构造初始资源限额。Hosted 和 ARM 动态 Guest 共用 MemoryPolicy 和 RegionLayout 的虚拟空间计费，去掉 Guest 的独立限额表初始化和基于地址窗口的默认上限。继续拆分原内核的宿主依赖和 ELF 映射实现。

[第 324 批](../validation/common-kernel-hosted-elf-loads-20261216.md)两种部署共用 ELF 映射计划，按程序头顺序处理页覆盖和 BSS。网络继续移植现有 Native、Virtual 和 Hybrid 后端及网络命名空间、路由和过滤功能。网络栈 v2 留待后续迭代。

[第 325 批](../validation/common-kernel-hosted-net-events-20261216.md)网络协议等待支持本地队列与原生描述符，完整网络栈还需迁移原生 I/O、DNS 和同步设施。

[第 326 批](../validation/common-kernel-hosted-net-dns-20261216.md)DNS 共用可取消的请求和事件，虚拟网关按连接分配 TCP 资源。后续继续移植原生 socket 和同步，完成外部设备接线。

[第 327 批](../validation/common-kernel-hosted-net-admission-20261216.md)统一 socket 创建规则、网络策略、连接和错误状态。仍需迁移原生 I/O、同步及外部设备接线。

[第 328 批](../validation/common-kernel-hosted-entropy-20261216.md)统一随机源、UUID 和 getrandom 跨页进度，取消 Hosted 的固定 1 MiB 上限。

[第 329 批](../validation/common-kernel-hosted-namespace-accounting-20261216.md)七类命名空间按资源和祖先创建者计数，移除 VFS 与网络拓扑的重复固定额度。

[第 330 批](../validation/common-kernel-hosted-net-observers-20261216.md)网络和 DNS 复用内核本地就绪队列，独立宿主等待按需创建观察器。

[第 331 批](../validation/common-kernel-hosted-net-transport-20261216.md)原生套接字分离宿主传输操作，普通与直接路径共用选项记录，移除重复的 128 项上限。

[第 332 批](../validation/common-kernel-hosted-net-topology-20261216.md)网络拓扑按需增长，Netlink 移除固定条数，按接收窗口交付大型路由查询。

[第 333 批](../validation/common-kernel-hosted-unix-buffers-20261216.md)本地套接字共用 Linux 缓冲区设置，补齐跨接收方和原生桥背压验证。

[第 334 批](../validation/common-kernel-hosted-fabric-admission-20261216.md)虚拟网络协议推进遇到竞争时订阅原对象，释放执行槽，重试时重新采样事件和期限。

[第 335 批](../validation/common-kernel-hosted-tun-queues-20261216.md)TUN/TAP 发送队列采用通用发布和短临界区，Netlink 与 ioctl 共用动态队列长度，移除独立的字节上限。

[第 336 批](../validation/common-kernel-hosted-net-records-20261216.md)直接 DNS 与双栈 UDP 错误队列复用常驻队列，解析器截止时间接入等待路径。

[第 337 批](../validation/common-kernel-hosted-socket-admission-20261216.md)内存映射和 socket 共用读写协调，端口配置按网络命名空间原子更新，对齐 Linux 默认范围。

[第 338 批](../validation/common-kernel-hosted-ethernet-catalogs-20261216.md)网桥转发表和永久邻居按需增长，ARP 与 NDP 按目的地址计费，网桥与虚拟端口共享分片重组和到期调度。

[第 339 批](../validation/common-kernel-hosted-port-admission-20261216.md)网络节点安装、虚拟端口绑定和混合 UDP 首发复用原有对象的同步机制，移除三处专用宿主互斥锁。

[第 340 批](../validation/common-kernel-hosted-network-locks-20261216.md)Guest 在变更网络对象前登记等待，拓扑、规则、连接跟踪和抓包接收复用原有内核实现。两种裸目标的网络诊断各剩 7 条。

[第 341 批](../validation/common-kernel-hosted-network-egress-20261216.md)原有 trames-net 已在 x86_64 和 AArch64 裸目标生成库，外部端点通过宿主回环验证，跨虚拟机联网仍待接入。

[第 342 批](../validation/common-kernel-hosted-gateway-ports-20261216.md)网关取消固定的 4096 流和每个发布端口 1024 个 UDP 对端上限，共用临时端口选择规则。

[第 343 批](../validation/common-kernel-hosted-vfs-devices-20261216.md)VFS 共用显示连接、授权与设备接口，图形资源和宿主服务契约可脱离宿主编译，移除连接数硬上限。

[第 344 批](../validation/common-kernel-hosted-vfs-publication-20261216.md)VFS 和 Linux 兼容层共用对象初始化，保证竞争时只由生效对象解锁和提交回写。

[第 345 批](../validation/common-kernel-hosted-file-transaction-20261216.md)文件事务和逻辑长度可直接在两个裸目标构建，写入挂起和回写沿用原有的所有权及唤醒协议。

[第 346 批](../validation/common-kernel-hosted-timerfd-clocks-20261216.md)会话时钟和定时器共用到期计算，修正过去的绝对期限、恢复未读次数及回绕处理。

[第 347 批](../validation/common-kernel-hosted-vfs-device-waits-20261216.md)通用 VFS 复用现有 socket 队列、eventfd 和同步点，分离宿主描述符与 Guest 本地订阅。两种裸目标的完整 VFS 仍未编译通过。

[第 348 批](../validation/common-kernel-hosted-shared-storage-20261216.md)共享文件沿用 Hosted 事务、逻辑长度、稀疏配额和部分写入规则。驻留存储直接复用 CPU 物理页及等待对象，取消默认的 128 MiB 共享文件额度。

[第 349 批](../validation/common-kernel-hosted-epoll-admission-20261216.md)epoll 和 Unix bind 共享可恢复的操作许可，嵌套修改按实际争用对象唤醒。监视项按创建者 UID 计费并在最后关闭时回收，移除每实例 1,024 项限制。

[第 350 批](../validation/common-kernel-hosted-task-publication-20261216.md)生产凭据、进程映像、任务命名空间、UTS 名称和 Landlock 规则迁入共享状态设施。pidfd 捕获后再次核对进程版本，命名空间配额在目录重试之外计费。两个裸目标的完整 VFS 各剩 227 条编译错误。

[第 351 批](../validation/common-kernel-hosted-mapped-pages-20261216.md)生产映射页在短锁外执行缺页读取并核对发布版本，首次装入和写回按页分别等待。回收与挂载写许可复用原始资源。两个裸目标的完整 VFS 各剩 195 条编译错误。

[第 352 批](../validation/common-kernel-hosted-file-cache-20261216.md)文件缓存与共享内存计费目录移除宿主锁依赖，按原始文件和物理页核对填充、截断与回收。两种裸目标均执行生产缓存及计费代码，完整 VFS 各剩 193 条编译错误。

[第 353 批](../validation/common-kernel-hosted-file-position-20261216.md)共享文件偏移与普通文件元数据移除宿主互斥锁依赖，显式写入跳过偏移事务。两种裸目标均执行生产偏移代码，完整 VFS 各剩 182 条编译错误。

[第 354 批](../validation/common-kernel-hosted-file-bytes-20261216.md)普通文件字节、映射接管、权限查询和磁盘句柄缓存接入通用读写与等待接口。无标准库程序在两种架构验证借用竞争和唤醒，完整 VFS 各剩 169 条编译错误。

[第 355 批](../validation/common-kernel-hosted-namespace-storage-20261216.md)命名空间和 inode 元数据复用通用等待接口，磁盘快照、最后关闭与回收统一事务顺序。两个无标准库程序验证竞争和清理，完整 VFS 各剩 158 条编译错误。

[第 356 批](../validation/common-kernel-hosted-mount-lifetime-20261216.md)挂载表与传播组复用通用同步，命名空间、挂载描述符和 FUSE 失效共用发布和回收规则。完整 VFS 两个裸目标各剩 137 条编译错误。

[第 357 批](../validation/common-kernel-hosted-fs-context-20261216.md)共享工作目录和根目录按版本一起发布，独立复制与切根并发时保留应继承的路径，退出时释放目录引用。

[第 358 批](../validation/common-kernel-hosted-pty-accounts-20261216.md)管道和 io_uring 共用原有 UID 计费逻辑，终端按全局策略和各挂载编号范围分配，最后一个端点释放时回收编号。

[第 359 批](../validation/common-kernel-hosted-file-transfers-20261216.md)文件传输进度随原请求移动，路径操作用短锁交接，Overlay 并发首次写共享同一份进度，提交只确认本轮已处理的变更。

[第 360 批](../validation/common-kernel-hosted-ofd-status-20261216.md)打开文件的控制对象移除外层读写锁，F_SETFL 和 FIOASYNC 共用原文件上的订阅与状态更新。重复启用沿用首次登记的 fd，重新登记后旧回调不能选择新订阅。

[第 361 批](../validation/common-kernel-hosted-inotify-20261216.md)监视登记与事件队列在同一个对象上更新，按实例创建者和用户命名空间计费。移除两处每实例 8192 项上限，ARM64 引导路径也改用共用的循环编号分配。

[第 362 批](../validation/common-kernel-hosted-perf-clocks-20261216.md)perf 按实际 CPU 编号共享采样预算，迁移时钟、继承及映射记账，并发记录按完成范围发布。两架构 VFS 裸目标诊断各从 108 条降到 88 条，计数器组的互斥仍待迁移。

[第 363 批](../validation/common-kernel-hosted-fuse-inode-20261216.md)FUSE 共用 inode 读写准入、版本化属性和 ACL 缓存，修复晚到的属性回复和写回确认覆盖新状态的问题。两架构 VFS 裸目标诊断各从 88 条降到 81 条。

[第 364 批](../validation/common-kernel-hosted-fuse-identity-20261216.md)FUSE 文件和目录共用 inode 身份表。新代际提交时才标记旧对象失效，过期引用释放不会移除新对象。两架构 VFS 裸目标各剩 80 条诊断。

[第 365 批](../validation/common-kernel-hosted-deployment-graph-20261216.md)分开检查两个裸目标的引擎、VFS 与 Linux 组合及完整 Session。两端共用 tmpfs 默认配额、重挂载检查和内部共享内存统计。VFS 各剩 80 条编译诊断，完整 Session 仍有宿主依赖。

[第 366 批](../validation/common-kernel-hosted-driver-handover-20261216.md)文件布局、进程信息读取和内存回收共用按注册代际选择执行器的逻辑。内存压力监控按原文件描述发布。两种裸目标的 VFS 各剩 76 条编译诊断。

[第 367 批](../validation/common-kernel-hosted-request-handover-20261216.md)文件完成、AIO、FUSE 和进程映像重试共用对象级状态交接。fusectl、debugfs 与 mqueue 在并发建树时各自复用同一个设备编号。两个裸目标的 VFS 各剩 73 条编译诊断。

[第 368 批](../validation/common-kernel-hosted-private-store-20261216.md)原 VFS 将宿主路径移入私有磁盘适配器，复用同一份清单、权限记录和日志恢复逻辑。两个裸目标的 VFS 各剩 69 条编译诊断。

[第 369 批](../validation/common-kernel-hosted-cgroup-admission-20261216.md)移除 cgroup 的 128 组和 32 层额外上限。原 VFS 分层 I/O 控制器在两种裸目标执行，竞争时释放祖先并等待原对象。

[第 370 批](../validation/common-kernel-hosted-unix-registry-20261216.md)启动树与 VFS 共用 Unix 地址键、自动命名和弱引用索引。删除启动路径线性查找和 VFS 每次创建套接字时的全表清理。

[第 371 批](../validation/common-kernel-hosted-listen-queue-20261216.md)VFS 与启动树共用监听队列，删除 Unix 和本地 TCP 的重复容量判断。接收预检失败恢复原顺序，内部竞争按原对象等待。

[第 372 批](../validation/common-kernel-hosted-ipc-catalog-20261216.md)System V 消息队列、共享内存和信号量共用 IPC 目录。连同 POSIX 消息队列迁移原 VFS 同步，两个裸目标各剩 61 条 VFS 诊断。

[第 373 批](../validation/common-kernel-hosted-advisory-locks-20261216.md)POSIX 与 OFD 文件锁共用授锁规则，移除每个 inode 1024 个区间的限制。两个裸目标各剩 59 条 VFS 诊断。

[第 374 批](../validation/common-kernel-hosted-live-tcp-20261216.md)VFS 移除独立 TCP 缓存和互斥锁。生产网络栈在两个裸目标通过 TCP 和 UDP 回环，完整构建各剩 58 条 VFS 诊断。

[第 375 批](../validation/common-kernel-hosted-linux-tasks-20261216.md)两个裸目标均通过完整 Linux 层检查并执行静态系统调用测试。完整 Session 仍有 18 个宿主依赖构建失败，特权入口和多 vCPU 竞争待接入。

[第 376 批](../validation/common-kernel-hosted-media-20261216.md)原音视频库和图像存储已在两个裸目标构建，静态程序通过原 Session 设备入口及 VFS 验证。设备端使用测试实现，完整 Session 仍有 16 个失败依赖包，硬件桥和特权入口尚未接通。

[第 377 批](../validation/common-kernel-hosted-native-calls-20261216.md)两端裸目标已链接并执行原调用校验、内存操作及旧库回退。amd64 指令定义已共用。完整 Session 还受 Vulkan、窗口系统和宿主锁影响，两端各有 9 个可见失败包。

[第 378 批](../validation/common-kernel-hosted-vulkan-20261216.md)双架构静态程序通过 Vulkan 路由和任务生命周期检查，完整 Session 已能直接暴露自身的编译问题。

[第 379 批](../validation/common-kernel-hosted-session-20261216.md)原 Session 通过两个裸目标的独立编译、链接和单槽测试执行，保留 Hosted 执行器，特权路径和多核尚待接入。

[第 380 批](../validation/common-kernel-resident-executor-20261216.md)原 Session 的静态程序改用常驻执行器。按在线 CPU 配置队列，集中验证定向唤醒、设备完成、取消和排空。

[第 381 批](../validation/common-kernel-session-el1-20261216.md)原 Session 首次在 ARM64 HVF 与嵌套 KVM 内执行真实 EL0 程序。解决高地址帧指针冲突，单 CPU 正常路径与七组权限测试通过。动态程序、多核与 amd64 特权入口待接入。

[第 382 批](../validation/common-kernel-session-rootfs-20261216.md)ARM64 HVF 与嵌套 KVM 通过 Alpine 和 Debian 动态程序、共享映射、抢占与定时等待。两种部署共用原发行版导入逻辑。测试仍为单 CPU 内存根文件系统。

[第 383 批](../validation/common-kernel-session-amd64-20261216.md)原 Session 在 amd64 KVM、WHPX 各通过 33 项，ARM64 HVF 与嵌套 KVM 各通过 46 项。两种架构共用执行层和页表生命周期，仍为单 vCPU 内存根目录。

[第 384 批](../validation/common-kernel-session-memory-20261216.md)原 Session 按启动授予的内存管理页框与内核堆，原 VFS 移除内存根目录固定容量限制。四个后端通过 178 项，跨核和运行时增减 RAM 待接入。

[第 385 批](../validation/common-kernel-resident-allocator-20261216.md)四个后端验证了双 vCPU 交叉分配与回收，原 Session 单核回归通过 178 次。原 Session 的多核调度和跨核页表失效尚未接入。

[第 386 批](../validation/common-kernel-session-smp-20261216.md)原 Session 在 ARM64 HVF 与嵌套 KVM 进入双核和四核运行。amd64 仍为单核，映射变更仍需执行线程会合。

[第 387 批](../validation/common-kernel-session-amd64-smp-20261217.md)原 Session 已在 amd64 KVM、WHPX 使用 1、2、4 个 vCPU，两端各通过 95 个场景。ARM64 四核 HVF 复用原 gVisor 用例，400 项通过、8 项跳过。仍需扩大覆盖并接入运行时资源管理和外部设备。

[第 388 批](../validation/common-kernel-session-network-20261217.md)原 Session 接入原有 TCP/IP 回环协议栈，四核 HVF、ARM64 嵌套 KVM、amd64 KVM 和 WHPX 各通过相同的 434 项测试。HVF 本批 2,099 项中通过 2,052 项，跳过 46 项，1 项无结果。两批累计覆盖 2,507 项。外部联网和桌面性能仍待验证。

[第 389 批](../validation/common-kernel-session-virtio-net-20261217.md)原协议栈通过虚拟网卡在 ARM64、amd64 KVM 的单核和四核完成跨 VM 双栈通信、DNS 解析、断连重连、双向文件校验和入站回连。验证使用独立测试网络。HVF 与 WHPX 的网卡后端、产品接入及公网验收仍待完成。

[第 390 批](../validation/common-kernel-session-stream-net-20261217.md)。复用上批内核镜像，HVF 和 WHPX 验证监控器已接入共享网卡队列，单核与四核通过隔离双栈网络测试，两端 KVM 回归通过。WHPX 初次四核回连出现一次副核退出，后续压力测试未复现，根因待查。产品联网、公网与性能仍待验收。

[第 391 批](../validation/common-kernel-session-wan-20261217.md)。四核 HVF、ARM64 嵌套 KVM、amd64 KVM 和 WHPX 通过原网关访问 Alpine 官方仓库，完成 DNS、HTTPS、独立摘要比对与 apk 签名校验。修正共用 DNS 和 TCP、UDP 生命周期问题。验证使用宿主现有代理环境，产品接入、公网 IPv6 与性能仍待验收。

[第 392 批](../validation/common-kernel-session-disk-20261217.md)。四核 HVF、ARM64 嵌套 KVM、amd64 KVM 和 WHPX 均完成 Alpine 安装和两次无归档重启，验证稀疏文件和日志恢复。HVF 联网写入、Hosted 读写、Guest 离线重开通过。新卷取消固定逻辑配额，显式配额继续生效。物理请求仍同步占用 vCPU，产品启动、旧终端和故障注入入口还要迁移。

[第 393 批](../validation/common-kernel-session-tty-20261217.md)。HVF、ARM64 嵌套 KVM、amd64 KVM 和 WHPX 的单核与四核均通过 Alpine 交互、作业控制、原始字节和半关闭排空。修复设备就绪在嵌套等待中无法推进、PTY 竞争崩溃与单核空闲退出。HVF 另通过四进程并发输出和终端、持久卷、网关联合验证。旧 ARM 终端仍有 systemd、缓存故障注入和图形调用者，产品启动与桌面性能待验收。

[第 394 批](../validation/common-kernel-session-systemd-20261217.md)。四核 HVF、ARM64 嵌套 KVM、amd64 KVM 和 WHPX 通过 Debian 13 精简根目录的 PID 1 就绪、D-Bus 激活、服务管理、关机和持久卷重开，逐次核对 12 个任务。复用原发行版启动策略，修正按需缺页等待、映射与卷元数据竞争、启动挂载容量和控制台别名生命周期。完整默认服务、旧板剩余用例、产品接入和性能仍待验收。

[第 395 批](../validation/common-kernel-session-default-20261217.md)。原 Session 在四核 HVF、ARM64 嵌套 KVM、amd64 KVM 和 WHPX 上通过 Debian 13 精简根目录的两次默认目标启动、完整关机和两次冷盘检查。修复初始命名空间编号、共享挂载树移动和可恢复路径的虚拟挂载点选择。嵌套 KVM 首次捕获曾超时，单独复测 147.163 秒通过。旧板独立存储与故障注入、完整发行版、桌面和性能仍待验收。

[第 396 批](../validation/common-kernel-session-install-20261217.md)。原 Session 在归档同步、程序装载和终端准备完成后发布磁盘，随后才执行用户程序。两种部署都拒绝未发布的安装。四核 HVF、ARM64 嵌套 KVM、amd64 KVM 和 WHPX 通过发布前后进程中断、无效输入、非零退出和冷盘恢复。HVF 另通过 Debian 双启动和实时终端。新磁盘设备协议要求内核与监控器一同更新，已发布的磁盘格式不变。

[第 397 批](../validation/common-kernel-session-uring-20261217.md)。两种架构经原 Linux 调用层和 VFS 运行用户态环测试，删除旧 Guest 专用实现及映射、固定页分支。修复跨进程缓冲区组和匿名文件身份。HVF 和两种 KVM 各通过 12 项，WHPX 通过 11 项。Windows 稀疏文件的 KEEP_SIZE 仍不支持，链接取消和重提已验证。

[第 398 批](../validation/common-kernel-session-reservation-20261217.md)。修复 Windows 私有盘 KEEP_SIZE。原 VFS 与设备共享预留、增长、截断和配额恢复。四个后端各通过 16 次四核启动。Windows 快照在 macOS Hosted 和 HVF 接续成功，旧监控器在预留释放后恢复读取。升级与回退须保留完整卷及可选的 reservations-v1 目录。

[第 399 批](../validation/common-kernel-session-code-20261217.md)。原 Session 在 HVF、amd64 KVM 和 WHPX 上运行完整 code-server 4.141.0 发行包，通过服务、终端、SQLite 和重启读回。共用 io_uring 的 epoll 控制和 VFS 句柄复用。WHPX 最终安装及版本查询 10.531 秒，IPv4 服务全程 8.420 秒。ARM64 嵌套 KVM 性能异常，桌面交互与 Hosted 对照仍待验收。

[第 400 批](../validation/common-kernel-session-mapping-delta-20261217.md)。两种架构的 Guest 根复用生产 Memory 的映射变更记录，VFS 合并连续冷页。WHPX 同盘交错测量中，code-server IPv4 全程中位数从 7.919 降到 5.932 秒。amd64 KVM 最终版通过，单独替换页表的中间版本有一次服务停顿待查。浏览器和 Hosted 性能仍待验证。

[第 401 批](../validation/common-kernel-session-quantum-20261217.md)。两种架构复用原 Session 的让出条件，四个后端通过同核抢占和唤醒。WHPX 的 code-server 样本中 87.6% 的用户态定时中断可以续跑，进入虚拟处理器的次数和全程耗时变化很小。旧版一次超时，四核均在休眠，新版一次耗时 10.888 秒，仍需定位。

[第 402 批](../validation/common-kernel-session-wake-open-20261217.md)。原 Session 修复协议等待，原 VFS 将设备打开移到缓存锁外。HVF 同盘并发打开从 9/10 到 30/30，WHPX 和 KVM 各 3/3。WHPX 的 code-server 八次中位数 6.038 秒，监控器可见的运行调用与同步磁盘请求仅差四次首次进入。已加超时诊断，先前四核休眠仍未定因。

[第 403 批](../validation/common-kernel-session-product-20261217.md)。macOS 与 Windows Dev 的环境命令可显式选择 Guest 离线执行，已验证 Guest、Hosted、Guest 连续重开同一 Alpine 卷。沿用实例锁与原 Session，默认部署保持不变。下一步接入交互终端和后台生命周期，同步迁移旧调用者并扩大兼容性对照。

[第 404 批](../validation/common-kernel-session-product-tty-20261217.md)。显式 Guest 前台命令支持 `--pty`，复用原 Session 的终端与作业控制。macOS HVF 通过宿主 PTY 与重定向测试，Windows Dev WHPX 通过重定向与同卷交接。Windows 原生窗口操作待验。下一步接入后台生命周期和实例内执行。

[第 405 批](../validation/common-kernel-session-product-resident-20261217.md)。macOS HVF 和 Windows Dev WHPX 通过显式离线常驻启动、并发命令、带任务重启、停止和同卷 Hosted 读回。原命令服务复用于裸目标。命令连接和原生终端取消固定数量限制。下一步接入常驻系统服务和已有网络设备，继续按调用者清理旧板。默认部署仍为 Hosted。

[第 406 批](../validation/common-kernel-session-product-systemd-20261217.md)。macOS HVF 与 Windows Dev WHPX 通过精简 Debian 的常驻 systemd、系统总线、重载、重启、停机与 Hosted 同卷读回。原 Session 管理 PID 1 和登录命令。默认保持 Hosted。下一步接入已有网络设备并继续按调用者清理旧板。

[第 407 批](../validation/common-kernel-session-product-network-20261217.md)。HVF 和 Windows Dev WHPX 复用原网络栈与以太网网关，通过 DNS、HTTPS、APK 签名验证、并发路由查询和重启后的离线隔离。默认保持 Hosted。继续检查原 VFS 的 Unix 文件描述符传递和 Firefox 多进程启动，按实际接管情况清理旧板。

[第 408 批](../validation/common-kernel-session-rights-20261217.md)。原 VFS 的 Unix 套接字与 io_uring 共用所有权图，Guest 内存竞争复用原系统调用的挂起与恢复。四核 HVF、ARM64 KVM 和 WHPX 通过描述符传递、MSG_PEEK 与最后关闭。HVF 单字节往返样本出现约 10.5% 开销，Firefox 本地截图仍超时。后续继续核对多进程等待和无竞争时的复制开销。

[第 409 批](../validation/common-kernel-session-page-wake-20261217.md)。原 Session 调度队列保留任务在检查页面前被抢占时的唤醒。HVF、ARM64 KVM 和 WHPX 多核回归通过。四核 HVF 新卷上 Debian Firefox 首次和连续五次重启通过本地截图与主命令退出校验。反复强停的旧配置仍超时，部分子进程有 seccomp 告警。交互窗口、WHPX 浏览器表现和单字节开销仍待验证。

[第 410 批](../validation/common-kernel-session-firefox-20261217.md)。原 Session 在 x86-64 KVM 和 WHPX 的 Firefox 静态截图与 HVF 一致。四核 HVF、WHPX Guest 和 WHPX Hosted 跑通键盘、滚轮、两轮滚动与 216 张图片。WHPX Guest 的突发图片加载明显落后于 Hosted，主要差距在最后响应到解码完成之间。HVF 1 GiB 交互负载仍有分配失败导致整机停止。优先排查内存压力与任务等待，继续保留 Hosted 默认路径，实际窗口与 GPU 待验。

[第 411 批](../validation/common-kernel-session-slab-20261217.md)。Guest 共用分配器按页内容量和对齐确定小对象步长，四个后端通过跨核回收。四核 HVF 的 Firefox 交互两组分别少占约 214 和 328 MiB，x86-64 KVM 和 WHPX 的静态渲染堆峰值也下降。1 GiB 仍有整机分配失败。继续处理页回收、弹性授予和分配失败，WHPX 图片加载回退仍待定位。

[第 412 批](../validation/common-kernel-session-metadata-20261217.md)。原 Memory 的帧表和 fork 暂存按物理堆分页，Hosted 保留直接索引。文件写入暂存失败返回 ENOMEM，硬件映射增量缓存扩容失败走原完整刷新协议。四核 HVF 2 GiB 通过 Firefox 交互，1 GiB 在执行视图申请 8 KiB 时仍整机退出。优先把物理内存压力接入原回收与任务等待路径，保留 WHPX 图片性能验收。

[第 413 批](../validation/common-kernel-session-pressure-20261217.md)。常驻物理堆接入原内存回收、异步写回和任务等待，按订阅保留 PSI 明细。四核 HVF、KVM、WHPX 均通过 128 MiB 缺页耗尽后的父进程恢复。2 GiB 通过 HVF Firefox 交互及 x86 双后端截图。1 GiB HVF 仍在匿名映射变更整理时整机退出。后续集中处理映射批量变更与连续内核虚拟分配，保留 WHPX 交互性能和 Hosted 全量回归验收。

[第 414 批](../validation/common-kernel-session-scatter-20261217.md)。常驻内核多页分配在连续物理段不足时用离散页提供连续虚拟地址。四核 HVF、KVM、WHPX 共 11 轮强制碎片、跨核回收与同地址复用通过。2 GiB 通过 HVF Firefox 交互和 x86 双后端截图。1 GiB 最终仍因 fork 克隆页索引时分配失败整机退出。优先处理进程创建的资源与失败回滚、映射回收和快照重建成本，保留 WHPX 窗口和 Hosted 全量验收。

[第 415 批同机执行与 Firefox 基线](../validation/common-kernel-session-execution-20261217.md)。五对 WHPX 测量中 Guest 的 getpid 更快，保留 4,096 个可写共享页时，无关匿名页的保护往返却约为 Hosted 的 26 倍。Firefox 收齐图片响应后仍有明显延迟，优先对照真实脏页登记。1 GiB HVF 的 fork 仍会因分配失败整机退出。

[第 416 批共享页写入采集](../validation/common-kernel-session-writes-20261217.md)。生产 Guest 复用写入登记和提交，amd64 与 Hosted 共用脏位处理，AArch64 在会合后重新设置写保护。WHPX 五对只换内核的 Firefox 图片完成中位数由 3,849 降至 1,056 ms。另五对同期 Guest 与 Hosted 分别为 1,107 与 1,472 ms，Guest 启动仍慢，未排除 Hosted 回退。1 GiB HVF 在进程创建和并行视图重建时均可因分配失败退出。

[第 417 批文件页与执行视图回收](../validation/common-kernel-session-reclaim-20261217.md)。空回收保留原快照，按淘汰代次撤销旧别名，最后一个物理引用释放时计数。三后端单核与四核共 18 次探针通过。2 GiB HVF 完成交互，1 GiB 仍出现套接字准入断言和并行视图复制时物理堆耗尽。E2 部分完成。

[第 418 批 fork 与首次写入](../validation/common-kernel-session-cow-20261217.md)。私有页在首次写入时分离，独占地址空间的硬件缺页在当前 CPU 完成。修复退出清零等待自身会合的问题。四核 WHPX 上 2,048 页稀疏写与全写的四阶段合计中位数分别由 47.3 / 46.8 降至 14.3 / 33.4 ms，全写中的首次写阶段由 2.1 增至 20.8 ms。最终版 Mac 同配五对中，Guest 的两种合计比 Hosted 低 47% 和 40%。2 GiB HVF 五对 Guest 新旧对照均通过 Firefox 交互与关机，但新版五对就绪都慢，中位数 5.20 → 6.56 s，未通过性能目标。1 GiB 子进程收到信号 9，应用失败。E1、E2 仍部分完成。

[第 419 批多任务首次写入](../validation/common-kernel-session-cow-actors-20261218.md)复用通用页存储转换和原任务准入，保留有竞争换页的撤销边界。

[第 420 批低内存创建进程](../validation/common-kernel-session-fork-admission-20261218.md)。原 Session 在创建私有地址空间时按实际继承页和待建执行视图核算内存，失败可回滚并返回 ENOMEM。HVF、amd64 KVM、WHPX 单核与四核共 24 次探针通过。四核 HVF 下 1 GiB Firefox 两次均收到 SIGKILL，原连接均能响应且正常停机。2 GiB 全流程单轮通过。E2 的应用完成、回收开销和各分配点失败恢复仍待验证。

[第 420 批自省与 421–440 批目标](../validation/common-kernel-review-420-20261218.md)。相同 245 项 ARM64 gVisor 用例中，当前 Hosted 通过 238 项，Guest 通过 237 项，均跳过 7 项。Guest 另有 1 项多核退出等待超时。先修退出停顿，再推进低内存回收、多线程换页和旧板清理。

[第 421 批退出期间的内存请求](../validation/common-kernel-session-mm-retirement-20261218.md)。通用 Session 按仍在使用的地址空间交接请求。原超时用例在四核 HVF、KVM、WHPX 共通过 16 次，Hosted 通过一次，另有 197 项 ARM64 Guest 回归通过。

[第 422 批进程与线程生命周期](../validation/common-kernel-session-lifecycle-20261218.md)。生产 Session 接管进程、pidfd、等待和调度探针，HVF 通过 50 项，KVM 与 WHPX 各通过 48 项。原 gVisor 的 5 个线程用例在两种部署下显式启用后均通过，默认运行仍跳过。旧板独占 Rust 文件剩 112 个。

[第 423 批低内存追踪](../validation/common-kernel-session-pressure-trace-20261218.md)。四核 HVF 的 1 GiB Firefox 两次均因物理准入失败进入同步内存故障，第二轮与浏览器 PID 对应。每撤销一个映射别名检查约 30 和 48 个索引项，另有反复的干净缓存遍历。低内存应用仍未完成。

[第 424 批按失效地址回收](../validation/common-kernel-session-targeted-reclaim-20261218.md)。通用内核在原地址空间定向检查失效映射，分块登记并发撤销。2,049 个驻留页中一次撤销只查一个地址。四核 HVF 的 2 GiB 浏览器完成，1 GiB 仍因 SIGKILL 失败。

[第 431 批寄存器与 SIMD 交接](../validation/common-kernel-session-registers-20261218.md)。AArch64 移除 528B 临时 FP 复制与通用寄存器二次复制；amd64 接入内核魔数 `TRAMAVX1`、KVM/WHPX AVX 能力协商、纯 AVX1 YMM0–15 交接及每核 TLS MSR 缓存，修复 `fork` 后 `ptrace` 写入 COW 页误报 `EFAULT`，清理旧板 `lose_q31`/`clobber_q`/`lose_xmm14`。四核 HVF、非 AVX KVM、AVX/非 AVX WHPX 及原生 Linux 全部通过（含 YMM14/XMM14/Q31 三边界故障注入），HVF `getpid`/`gettid` 快 8.3%–9.4%，WHPX 开启 AVX 后 `getpid`/`gettid` 仍快 9.6%–10.2%。

[第 430 批同任务返回](../validation/common-kernel-session-returns-20261218.md)。统一分派继续处理系统调用，同任务在映射许可有效时复用已安装的用户页表。HVF、KVM 和 WHPX 四核各八对，getpid、gettid 和 eventfd 写读均加快。修复并发调试和读取 /proc 时任务退出引发的两处内核崩溃。Firefox 扩展关闭超时与跨部署性能仍待验证。

[第 429 批多任务写时复制](../validation/common-kernel-session-cow-readers-20261218.md)。已休眠的同地址空间任务无需逐页会合。覆盖并发读者、休眠重入、分配失败、独立进程隔离和恢复写权。

[第 428 批跨核撤销与文件缺页](../validation/common-kernel-session-withdrawal-20261218.md)。HVF、KVM、WHPX 通过跨核撤销和共享内存耗尽恢复。低内存时在排队前检查文件缺页，停止预取。Firefox 仍有进程终止和退出超时，保留 Hosted 默认。

[第 427 批迁核页表复用](../validation/common-kernel-session-migrating-tables-20261218.md)。同一地址空间可接手已脱离的页表及写入记录。HVF 十组迁核对照缺页中位数从 2,131 降到 567。并发活跃根与跨核撤销仍待完成，Firefox 性能门槛保留。

[第 426 批文件驻留与 Firefox](../validation/common-kernel-session-file-residency-20261218.md)。通用 ELF 装入复用私有文件映射。HVF 四核 1 GiB 连续五次完成，2 GiB 完成但启动和解码耗时回退。三种硬件后端通过文件启动、映射和压力用例。保留 Hosted 默认部署。

[第 425 批任务准入与回收](../validation/common-kernel-session-task-recovery-20261218.md)。修复内存耗尽后关闭会话时的集中分配崩溃和父进程写栈失败。HVF、KVM、WHPX 的两项回归均通过。512 MiB 首轮回收后的可用内存差额从约 41 MiB 降到 312 KiB。连续两轮创建数量仍差一个，1 GiB Firefox 仍被杀。

P0 还要查重导出、宏、别名、build.rs、目标依赖、默认特性合并、裸指针回调和间接宿主调用。按实际编译图分离测试、工具和生产代码。

## 3. 代码迁移规则

1. 以原生 Linux 行为为准，以已验证的 Hosted 源码为移植起点。保留其对象、错误顺序、部分成功、取消、动态配额和并发语义。差异需独立复现并在唯一实现上修正。实验 Guest 尚未完成的规则不参与迁移决策。
2. 在整个 Hosted 内核扫描显式路径、分组导入、宏、隐式 prelude、外部库和构建依赖。用[迁移工具](../../tests/abi/kernel-std/README.md)按依赖类别成批替换。可直接使用 core、alloc 的类型保持原类型。需要环境能力时统一走项目接口，Hosted 接原标准库或平台实现，Guest 接内核设施。不得通过重命名 std、占位成功或排除生产模块来获得编译通过。
3. 分开审查锁与同步。逐个记录保护对象、锁顺序、抢占、缺页、外调、阻塞和取消时的资源归属。原子操作保持原内存序。禁止批量把 Mutex、OnceLock、Condvar 或通道映射为自旋锁。
4. P2–P5 是全内核迁移后的检查范围。普通调用、direct、worker、异步、兼容 ABI、复制和退出需共同验收。切换时删除实验 Guest 的重复状态和策略，保留特权入口、页表和硬件适配。禁止按单个 syscall 或应用缺口补另一套实现。

### 按模块删除重复实现

每次移植都要列出原 Hosted 调用者、Guest 调用者和两边的可写状态。通用实现一旦在实际 Guest 入口跑通，同一批把所有对应入口切过去并删除 Guest 专用的语义、状态和旁路。复查失败、恢复、取消、回收和测试入口，防止旧实现继续承接部分请求。模块级切换无需等待整个内核移植结束。保留旧行为的对照使用历史提交和测试数据。

部署层只保留仍需它提供的能力，例如页表安装、特权指令、设备交互和启动资源。若仍有场景需要原 Guest 实现，明确记录尚未迁入的对象和阻碍，继续移植缺口。禁止把两份实现同时列为完成，也禁止仅通过停用入口、隐藏特性或移动目录来声称删除。

## 4. 标准库与平台边界

优先使用现有 crate。拟议的 trames-kstd 仅在多个模块确实需要相同设施时建立，依赖方向从内核指向基础设施接口，具体实现由启动层注入。禁止通过全局可变宿主服务表或整体模拟 std 隐藏依赖。

| 原有依赖 | 迁移处理 | 核对项 |
|---|---|---|
| 基本类型、原子、切片、格式、Duration | 直接用 core | 内存序、溢出、布局 |
| Arc、Weak、Box、Vec、字符串、BTreeMap | 直接用 alloc | 引用环、析构位置、可失败预留、额度 |
| HashMap、随机种子、TLS、Once | 保留可用的 no_std 容器，注入熵源，区分任务、执行槽和实例局部状态 | 哈希抗碰撞、可见迭代顺序、任务迁移、初始化重入 |
| Instant、SystemTime、睡眠 | 统一单调、墙钟和计时器接口 | 绝对时间、时钟调整、暂停、重试不延时 |
| std::io、路径、错误 | 内核保留字节路径和 Linux errno，宿主适配层转换实际 I/O 结果 | 非 UTF-8、短读写、EINTR、EAGAIN、部分完成 |
| 线程、锁、条件变量、通道 | 对象级同步与显式等待协议 | 唤醒竞争、超时、退出、递归、锁中毒、取消 |
| libc、文件、网络、图形、设备 | 只暴露分配、提交、完成、撤销、通知等资源操作 | 句柄代际、权限、背压、断连、关闭后回包 |

Hosted 保留原线程和执行器设施。Guest 使用自身分配器、时钟、同步、调度、页表和中断。平台接口按资源划分，普通热路径优先静态绑定，不给每次访存或 fd 查找叠加分派、锁或消息往返。宿主仅处理物理资源、外部 I/O、休眠 vCPU 唤醒及产品生命周期。Linux 权限判定和错误转换顺序归内核，宿主仍校验资源授权边界。

### 不能机械替换的两类操作

**同步与阻塞。** 简单字段保留原子。极短临界区使用禁止本地抢占的自旋锁，禁止阻塞、缺页和外调。可睡眠锁无竞争时直接获取，竞争时登记任务并交还执行槽。按对象记录锁序，禁止全局串行化。[每任务内核栈](common-kernel-task-execution-20261222.md#栈现场与后端边界)可保留已结束 CPU 借用的睡眠帧。优先复用 Hosted 已有 pending、checkpoint、进度游标和完成凭据，仅改造确实跨等待的函数边界。

等待操作依次检查条件、登记等待者、复查条件或代际、释放守卫、停放、被唤醒后按原对象恢复。完成、信号、超时、退出只允许一次终结。保留已提交字节、原始文件引用、信号掩码和绝对截止时间。禁止跨调度点保存锁守卫、临时借用或栈地址。验证持锁 vCPU 被抢占、唤醒先于停放、fd 复用、任务迁移和多 CPU 竞争。

**用户内存与缺页。** 保留原有 VMA、权限、共享、COW、脏页和撤销规则。Hosted 使用现有内存接口，Guest 实现页表操作、物理页供应和 TLB 失效。解释器、原生函数及硬件执行遵守同一访存与竞态模型。缺页需要外部存储时保留已完成片段，供页完成后由原地址空间继续。不得回放创建、截断、出队或已经提交的写入。已备页的匿名缺页在 Guest 内解决。

## 5. 分阶段执行与退出条件

| 步骤 | 实施范围 | 进入下一步所需证据 |
|---|---|---|
| P0 冻结基线 | 保存第 290 批及各产品引用、编译配置、可用测试资产和应用快照。完成依赖表及两端调用图 | 每个生产模块有归属和删除条件。缺少的历史证据列明，受影响用例先在旧版补跑 |
| P1 打通构建 | 遍历 shared、execution、kernel 系列、memory、elf、net、vfs、linux、session。横向迁移 core/alloc、时钟、错误和 I/O、线程执行、外部资源等依赖。单独审查同步与特性隔离 | 同一源码通过 Hosted 默认构建和两个裸目标的独立构建。最终链接审计不含意外 std、libc、宿主符号或测试替身 |
| P2 任务与等待 | 从 session 的 process、futex、clock、signal、exec 调用链剥离任务身份、凭据、信号、等待与退出状态。保留实际 CPU 执行器和启动器在外侧 | 同一状态机完成阻塞、唤醒、取消、重启。多线程压力、抢占及信号返回对照通过，无守卫跨等待 |
| P3 内存与装载 | 改造 memory、elf 及相关地址空间接口。先迁移映射、保护、文件后备和页引用，再接 fork、exec、共享页和地址空间撤销 | 相同 ELF、栈、辅助向量、缺页结果、共享别名、并发截断与回收用例通过。已备页缺页无外调 |
| P4 文件与网络 | 先统一打开文件描述、fd 表、命名空间、挂载、权限和文件锁。再迁移管道、事件、通知、poll、Unix 域、IP、Netlink 与设备文件。将实际存储、网络和显示服务移出 vfs 的裸依赖图 | 普通与异步调用引用同一对象。dup、fork、SCM_RIGHTS、关闭复用、资源耗尽、挂载传播与取消通过。Guest 删除相应独立对象 |
| P5 Linux 调用层 | 迁移 trames-linux 及 session 中余下的调用策略。按 ABI 和系统调用族收口 direct、普通、异步入口。io_uring 在此完成原有执行路径接入 | 两种 ABI 可到达同一实现。每个调用族都有正常、失败、等待、回滚和退出覆盖。不完整的 Guest 调用族继续整体关闭 |
| P6 集成与多核 | 使用同一内核启动 Hosted 与 Guest。复用既有特权入口、任务栈与 CPU 调度栈、页表、向量保存、IRQ、外部资源通道。验证多核和弹性内存 | AArch64 HVF/KVM、amd64 KVM/WHPX 对每种部署分别启动和验证，保留 Hosted 硬件回归。完成跨核失效、竞争、暂停恢复、回收、保存和 SIMD 对照。Guest 无宿主代办普通 syscall |
| P7 产品验收 | 依次验证 Alpine、Debian systemd、code-server、Firefox、Vulkan 与桌面呈现，同时回归移动端 Hosted | 总方案第 9、10 节要求全部具备证据，兼容性差异逐项解释，产品切换和版本回退演练通过 |

P2–P5 之间有依赖环时先提取最小的类型和资源契约，例如文件映射依赖的后备对象、进程退出依赖的文件释放接口。跨阶段功能以完整生命周期验收，不能为提前通过构建删掉主体代码。每个子系统完成时立即双端接入验证，不等到 P6 才首次链接。

### 横向迁移后的端到端验收

按相同输入检查 eventfd 创建、读写、dup、fork、poll/epoll、异步通知、关闭和退出，覆盖非阻塞、信号、超时、冷页、取消、并发关闭及 fd 复用。这些案例用于检验通用内核接线，不能把某项 Guest 失败变成下一次迁移的开发顺序。

io_uring 作为跨子系统验收。两种部署共用[执行引擎](../../crates/trames-kernel-files/src/uring/execution.rs)、[调用方](../../crates/trames-linux/src/direct/uring.rs)和[文件状态](../../crates/trames-vfs/src/uring.rs)。第 397 批删除旧 Guest 专用实现，用[生产 Session 测试](../../tests/abi/guest/arm_ring_pages.py)验证队列继承、缺页和冷盘恢复。继续按原始引用、跨环生命周期、后台推进、取消和唤醒核对覆盖。注册环索引与注册等待内存区分开验证。原先两端都缺的功能单列，禁止借移植宣称完整支持。

## 6. 验证与量化

**兼容性基线。** 按 [gVisor 测试说明](../../tests/gvisor/README.md)和[历史完整性审计](../validation/gvisor-integrity-20261204.md)建立逐项清单。历史一万四千余项是测试规模，具体通过数依运行和 ABI 记录。历史 ARM64 清单不能当作 amd64 结果。固定上游版本、构建目标、ELF 摘要、用例 ID、Linux 参考内核、rootfs、挂载、权限、CPU 数、超时和执行后端。原始产物缺失时保留历史报告并建立可复现实测基线，不推算通过数。

对同一输入分别记录原生 Linux、旧 Hosted、迁移后 Hosted、Guest。使用现有 batch.py 与 compare.py，缺少 Guest 驱动时只增加启动和结果采集适配。先检查清单与产物完整性，再对齐每个用例。分别列出通过、失败、跳过、无结果、超时、ABI 不适用和未执行。原来通过的用例消失、转跳过或超时均须调查，新增通过不能抵消退化。原生与旧版矛盾时固定环境复核，Linux 语义修正单独提交。偶发项保留首次结果和同条件重复分布。

**构建与行为。** 每批检查受影响的 Apple 和 Linux Hosted 路径、相关裸目标和定向测试。裸目标分别使用 aarch64-unknown-none-softfloat 与 x86_64-unknown-none，并核对 AArch64 SIMD 变体。用 cargo tree 的特性图、实际链接映射和指令检查共同证明依赖隔离。测试构建允许 std，生产裸构建独立执行。合入或放行节点跑对应完整矩阵，代码未变复用已有证据。

**性能与应用。** 同一设备、镜像、负载和输入脚本对比旧 Hosted、新 Hosted 和 Guest。记录 syscall、缺页、上下文切换、锁竞争、宿主交接与 VM exit、驻留峰值和回收，分开统计资源服务和等待时间。比较标量与安全保存向量状态的版本。Windows Dev 复测 Debian 和 Alpine，覆盖 code-server 冷启动、编辑、终端及持久化，Firefox 本地固定页与哔哩哔哩首页分开测首图、解码吞吐、滚动帧间隔、输入到实际呈现及长停顿。另验 Vulkan 命令批量、资源复用、同步、设备丢失和窗口生命周期。保留原始样本和分位数，不能用 rAF 或截图成功代替窗口帧率。iPad、Android 检查 Hosted 性能、内存与生命周期。无设备证据的目标保持未验收。

## 7. 交付记录与回退

每批附一张迁移表，逐项填写源文件和调用点、迁移后唯一实现、两端适配、删除路径、保留的行为、独立修复、测试差异、性能变化及遗留项。按已双端共用且旧策略已删除的子系统、仍有两份状态的对象、裸目标可链接的生产模块、逐例退化数和产品验收统计进度。批次数、目录名、代码行数和编译通过都不能单独证明迁移完成。

每批在固定分支验证后快进 main，同步五端引用。发现行为或性能退化时先用独立实例复现，按提交回退受影响的完整单元并同步引用，不在运行中切换内核。保持数据格式可回读；涉及格式升级时另做快照、恢复和兼容验证。完成 P7 之前不将实验 Guest 设为默认，不启动 Tramix 开发。
