# 第 415 批 · 同机执行成本与 Firefox 交互基线

2026-12-17 · [执行架构计划 E0](../roadmap/common-kernel-execution-20261217.md) · Runtime `0ab66f4f` 的内核与第 414 批 `9a7d24e8` 相同。本批增加对照工具和诊断，不改变 Linux 或执行器语义。

## 核心发现

在四核 WHPX 上，Guest 的普通 getpid 耗时约为 Hosted 的四分之一。让 4,096 个 memfd 共享页保持可写，随后只修改另一匿名页的保护，Guest 的一对 mprotect 耗时却达到 Hosted 的约 26 倍。两个结论在五组交错运行中方向一致。这个退化可以脱离 Firefox、网络和图形单独复现。

同机 Firefox 收齐 HTTP 响应的时间相近，Guest 等到 112 张图全部完成则多用 1.77–2.02 秒。另一次采样中，收齐后有 660 / 2,752 个样本命中三个共享页写入登记函数。优先处理真实脏页跟踪，并对照原负载复测。1 GiB HVF 仍能在 fork 中导致整机退出。**E0 部分完成，保持 Hosted 默认。**

## Windows Dev 上的 Firefox

第 414 批内核，四核 WHPX，Firefox 153.9.0。相同归档导入两个独立卷。每轮从停止状态启动，使用新浏览器配置。第 1、3、5 对 Guest 先跑，其余 Hosted 先跑。每次都校验按键序列、十次滚轮、两轮滚动、截图像素、216 个请求和浏览器退出。十次均通过，原观察连接均存活并正常停止，直接扫描与回收计数增量均为零。

两端名义配置 2 GiB。Guest 额度含内核和页表，Hosted 额度范围不同。Guest 离线，Hosted 使用无外网的独立内部桥，以允许本机监听。浏览器只访问环境内的回环服务。窗口关闭，测试页面为 1280 × 888。下表每列分别取五轮中位数，[每轮数据](common-kernel-session-execution-20261217/whpx-browser.csv)与[逐图时间](common-kernel-session-execution-20261217/whpx-images.csv)另存。

| 指标 | Guest | Hosted |
|---|---:|---:|
| 启动 Node 至 WebDriver 就绪，秒 | 9.810 | 7.780 |
| 七个字符按键命令，ms | 66.0 | 57.5 |
| 每轮滚轮命令中位数，ms | 32.3 | 27.4 |
| 首次滚动页面回调，Hz | 57.36 | 59.67 |
| 首次回调间隔 p95 / p99 / 最长，ms | 26 / 44 / 61 | 19 / 22 / 50 |
| 重复滚动页面回调，Hz | 59.83 | 59.99 |
| 重复回调间隔 p95 / p99 / 最长，ms | 20 / 22 / 50 | 19 / 20 / 38 |
| 全部 112 张图响应结束，ms | 428 | 405 |
| 收齐时 / 第 1 秒已完成，张 | 8 / 35 | 32 / 112 |
| 全部完成，ms | 2,694 | 824 |
| 最后一个响应至全部完成，ms | 2,296 | 412 |
| 单图响应结束至完成回调 p95，ms | 2,256 | 401 |
| 相邻完成回调最长间隙，ms | 145 | 18 |

图片计时从页面发起突发请求开始。每轮共 310,576 字节。五对收齐响应的差值分别为 +36、−14、+51、−62、−2 ms，全部完成的差值分别为 +1,825、+1,771、+2,023、+1,815、+1,986 ms。收齐后的等待包括解码、排队、IPC、内存操作和主线程调度。不能把这段时间全计作解码。按键和滚轮包含命令往返。首次滚动回调间隔 p99 每对均增加 20–26 ms，单轮最长停顿跨两轮滚动最差为 128 与 73 ms。真实窗口的输入至显示和呈现帧率仍缺测。

### 独立 WHPX 采样

使用[诊断监视器](../../tests/abi/guest/session_sample.h)单独跑 Guest，通过间隔约 2.1–3.9 ms 的定时器请求取消各核执行，读取指令位置后立即恢复。仅保留内核指令位置，低地址归入用户或启动。CPU 各自缓冲，结束后才写文件。突发阶段结束后用五次浏览器时钟查询中往返最短的一次对齐，取 6.120 ms 区间的中点。边界有时钟和采样误差。该轮 HTTP 收齐 426 ms，全部完成 2,699 ms。首次试采时校准覆盖了按键耗时字段，修正后单独重跑，表中仅使用重跑的[符号统计](common-kernel-session-execution-20261217/whpx-sample.json)。以上两次均排除在正式计时之外。

| 采样位置 | 开始至响应收齐 | 收齐至全部完成 |
|---|---:|---:|
| 四核合计 | 520 | 2,752 |
| main::time::sleep | 38 | 1,215 |
| View::arm_hardware_write | 90 | 415 |
| DirtyPages::arm | 25 | 154 |
| HardwareWrites::publish | 23 | 91 |
| 未记录的用户或启动位置 | 102 | 96 |
| Arena 分配入口 | 34 | 94 |
| 磁盘 exchange | 16 | 22 |

每核在该阶段共 818 个样本。表中只列部分符号。采样命中的是瞬间指令位置，包含[停核等待](../../guest/amd64/session/time.rs)。取消会干扰调度，未计入宿主服务期间错过的采样，不能从命中率推算独占 CPU 时间、调用栈或优化上限。应继续分辨休眠时有多少可运行任务。

## 同一个 Linux 程序

[探针](../../tests/abi/guest/session_execution.c)直接调用 Linux ABI。在相同 Alpine 卷上交错运行 Guest 和 Hosted，各五次。每次启动一个新进程，单线程工作，环境配置四核、2 GiB。计时用进程看到的 CLOCK_MONOTONIC，两次时钟读取的固定成本保留。各阶段在内存中连续记录，计时区间内没有打印。下表为各次总时间除以操作数后的中位数。原始读数见 [WHPX](common-kernel-session-execution-20261217/whpx-probe.csv) 和 [HVF](common-kernel-session-execution-20261217/hvf-probe.csv)。

| 操作 | WHPX Guest | WHPX Hosted | HVF Guest | HVF Hosted |
|---|---:|---:|---:|---:|
| 标量依赖链，ns/步 | 0.41 | 0.41 | 0.63 | 0.64 |
| 匿名页 4,096 页后 getpid，µs/次 | 1.57 | 6.84 | 0.53 | 2.19 |
| 匿名页首次写入，µs/页 | 10.91 | 15.75 | 1.77 | 3.87 |
| memfd 首次写入，µs/页 | 22.89 | 30.28 | 5.95 | 19.04 |
| 匿名页 4,096 页，µs/保护往返 | 44.58 | 41.11 | 19.16 | 40.19 |
| memfd 16 页，µs/保护往返 | 44.34 | 40.33 | 21.28 | 40.46 |
| memfd 512 页，µs/保护往返 | 162.42 | 39.94 | 95.87 | 42.52 |
| memfd 4,096 页，µs/保护往返 | 1057.36 | 40.65 | 665.23 | 44.49 |
| memfd 4,096 页，每轮另写一字节，µs/保护往返 | 1071.03 | 39.73 | 667.86 | 43.16 |

- 先给每个 4 KiB 页写一个字节，逐页读回，连续调用 2,048 次 getpid。另一个匿名页执行读写→只读→读写。第一次保护往返单列在原始数据中，随后八轮不再写工作集，再八轮只改第一个字节。最后从文件描述符读回该字节，检查返回值、权限和释放。首次写入计时包含内核建立映射等全部成本，每页平均值不能当作单次硬件异常时间。
- 4,096 页的无写组，WHPX 每对 Guest / Hosted 为 25.21–26.31 倍。在同规模匿名映射上差距小得多。增加可写共享页对 getpid 的影响也小得多。下一步针对映射会合与写入发布，分别测候选页、硬件写过的页、实际通知、失效和会合时间。时间随页数增长本身不能证明每个页均触发错误写回。
- WHPX 两边都报告 AVX 和 AVX2 硬件位。五次 Hosted 均有 OSXSAVE 且 XCR0 为 7，五次 Guest 均无 OSXSAVE，因此探针未在 Guest 执行 XGETBV。标量链结果相近并不能证明向量工作量一致。尚未采到 Firefox 实际选用的解码函数。
- Windows Dev 为 i7-12700K，Windows 仓库 `e975aab6`，启动器和 session_disk 均为 Release，监视器用 /O2。macOS 复用本地开发启动器与第 414 批内核，未确认该启动器内置的 Hosted 版本与当前源码一致，HVF 数据只用作机制交叉检查。两台机器之间不比较绝对速度。

## 低内存与原会话

四核 HVF 在原离线卷中运行 Debian Firefox 153.5.1esr。观察进程在负载开始之前打开独立 exec 流。用同一进程、同一未断开的流回复结束时产生的随机口令，记录 PID 与退出状态。通过该流读取 vmstat、内存 PSI 和 meminfo。浏览器成功、原连接存活和环境正常停止分开记录。失败后不重新 exec 读取统计。

| 授予 | WebDriver 就绪 | 输入页载入 | 浏览器 | 原连接 |
|---|---:|---:|---|---|
| 2 GiB | 5.292 s | 5.889 s | 通过，112 张图片 1,319 ms | PID 2 正常回应，直接扫描及回收增量均为 0 |
| 1 GiB | 5.999 s | 7.395 s | 按键命令未完成，内核终止 | PID 2 连接断开，观察进程退出 1 |

1 GiB 失败前约 90 秒采样内，原物理堆累计约 4.47 亿次分配调用，最后采样时离散映射和释放为 11,276 与 11,268 页。采样没有覆盖故障瞬间。异常报告为 4,080 字节分配失败，最近的内核返回地址指向 [Table::push](../../crates/trames-memory/src/slots.rs) 与 [Memory::try_fork_for](../../crates/trames-memory/src/lib.rs)。上批为同一流程克隆页索引时的 192 字节失败。原连接丢失后，停止操作第一次遇到环境忙，后续已停止。没有把后续启动计为恢复。

**E2 审计范围。** [进程创建](../../crates/trames-session/src/process_birth.rs)先取得任务槽和 ID，非共享地址空间再调用 try_fork_for。内部先复制帧、准备子进程计费和父进程 COW 记录，再建立页索引、匿名范围、稀疏页和附件。已有代码延迟提交父进程 COW 状态，应保留。帧表增长、索引克隆和各类临时容器仍可能不可恢复地分配。可返回的 MemoryError 也被统一映射到 errno 11。后续一起覆盖预留、失败释放、COW、命名空间创建失败、任务发布和错误传播。另核对[回收时丢弃执行快照](../../crates/trames-memory/src/cgroup_memory/reclaim.rs)是否产生无效重建。整机存活问题未修复。

## 复现与证据边界

从 Runtime 根目录运行。准备与 ISA 一致的 Alpine minirootfs 和含 Node 的[交互镜像](../../tests/abi/guest/session_product_firefox.py)。`fixture` 需要 clang 与 rust-lld，可在构建机交叉生成。AArch64 省去 `--amd64`。下例中 `cli` 表示已配置该后端的桌面可执行文件，探针环境由 `execution.tar.gz` 单独导入。两个浏览器环境从同一个交互镜像导入，预先配置四核、2 GiB、工作目录 /tmp 和上文的网络。使用已停止的专用卷和新的输出目录。

```sh
python3 tests/abi/guest/session_execution.py fixture alpine.tar.gz execution.tar.gz --amd64
python3 tests/abi/guest/session_execution.py compare cli execution probe-results
python3 tests/abi/guest/session_firefox_compare.py cli results --guest ff-guest --hosted ff-hosted
python3 tests/abi/guest/session_firefox_report.py results > report.json
python3 tests/abi/guest/test_session_measurements.py
```

- [测量程序](../../tests/abi/guest/session_firefox_compare.py)支持只传一个环境和 `--rounds 1`。低内存组另传 `--memory-mib 1024`。失败即停。[报告工具](../../tests/abi/guest/session_firefox_report.py)按每对记录差值，重查请求、内容长度、截图、进程退出和原连接结果。顺序错误、缺轮或失败均拒绝聚合。压力计数缺失时不补零。
- 诊断轮单独给 WHPX 监视器增加 `/DSESSION_SAMPLE`，启动前将 `TRAMES_WHPX_SAMPLE_FILE` 指向新 CSV 的绝对路径。只跑一轮 Guest。报告工具再传 `--kernel kernel --trace sample.csv`，使用匹配的保留符号 ELF 和支持 `-n -S -C` 的 nm。正式计时移除环境变量并还原普通监视器。
- 发布数据去除设备与环境身份。首轮测量记录的模式顺序可从第一对恢复，启动器摘要另存于下表。后续脚本直接写入运行清单。原始探针 CSV 的末列是整段 ns，操作数为零的行表示寄存器值。

| 输入或产物 | SHA-256 |
|---|---|
| amd64 内核 ELF | `a95f545f247ea6ed56ccbfba1a13616bc956e77eda7882f17555e24d2f877239` |
| AArch64 内核 ELF | `8f9af3fb5ed81ea1e162a9e5646c5488723b55496ef1ba070bdf2285470ad641` |
| amd64 探针 | `01b1099ea435cb77877f6beba1649620fd73a3dc75d624ef74a83aa0883e2230` |
| AArch64 探针 | `cea8c8ce521d3a14c8b93d6b558ec233bde5b4b725bbf88a1c8ea7d27b8af432` |
| Windows CLI | `87284115b0efaf9fcbd012c6b0298a6ec75854e6480308ad12243e0bea9f5d9d` |
| 普通 WHPX 监视器 | `964091c00e7bc426ba935025e3ade070a34e4a9c1bf4df72e0aa9606331e1e26` |
| WHPX 四核 RAM | `6de1e6fcdb5430ee7a67e6cb5d688f930ce655a02f207d1972d00603ed1aa0a8` |
| Windows Firefox 归档 | `1274182f122c0de1dce9b1f6aa34e8338dd91be4f720090906519df9dd557901` |

## 接下来的验证

1. [Guest 页表](../../guest/common/cpu.rs)为每核创建默认 HardwareWrites。[发布](../../crates/trames-memory/src/hardware_writes.rs)在未跟踪实际脏位时可以重放位图，也可能重新验证整组绑定。[提交](../../crates/trames-memory/src/parallel/commit.rs)对已经登记的页按整页处理。不能假定每个 syscall 都触发一次全表扫描。让 Guest 在同一提交协议下提供真实写入，复用 [Hosted 的登记与采集边界](../../crates/trames-x86_64/src/shared_paging/writes.rs)。预期无写组不再反复发布整组，稀疏写只通知真实变化。分别核对首写、别名、并发撤销、TLB、写回失败重试和跨进程可见性。单列采集扫描本身的开销，再回到五对 Firefox。
2. 独立对照相同指令集的 PNG 解码、用户 SIMD 状态、唤醒至执行和锁等待。采样不能分辨调用者、任务是否可运行、是否错过唤醒或内核实际工作量。若共享页探针改善但应用没有相应收益，按新时间线重排工作。
3. 同步处理 1 GiB 的进程创建失败。仍需补迁移前 Hosted、同 ISA 原生 Linux、单核与多核、等工作集内存与 CPU 成本、真实窗口和线上页面。没有删除生产语义或旧板入口。本批只改动测量与复现工具。
