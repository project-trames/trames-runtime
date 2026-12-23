# R2az · 并发映射编辑期间的文件锁和 Firefox 退出

2026-12-22 · `feat/kernelv2` · 从 [R2ay](common-kernel-r2ay-20261222.md#4-firefox-退出失败与最小反例) 的 Runtime `67a736ee` 继续。R3 目标 9–10，关联 R2 的并发安装、R4 的等待与 R7 的应用验证。[当前进度](common-kernel-native-progress.md) · [总计划](../roadmap/common-kernel-native-execution-20261220.md) · [常驻 mm 计划](../roadmap/common-kernel-mm-lifetime-20261221.md)

## 1. 锁、复制和等待的边界

普通用户指针上的记录锁在无关线程反复修改另一处 VMA 时，会把有效地址报为 EFAULT。R2ay 记录了 Firefox 退出时 SQLite 线程持续读锁、fstat、解锁与让出，也记录了退出成功时仍可出现的 fcntl 错误。旧实现的 `Linux::check` 在读入参数前探测整段，查询时还提前探测写入。mm 安装读者遇到布局写者会返回 Pending。预检丢失等待对象，应用就收到错误。错误可能发生在解锁操作上，不能在调用方盲目重试，也不能把真实坏地址改成成功。

[Linux LP64 分派](https://github.com/torvalds/linux/blob/master/fs/fcntl.c#L459-L481)先读入参数，只有成功查询才写回。[范围和类型](https://github.com/torvalds/linux/blob/master/fs/locks.c#L478-L521)、[查询](https://github.com/torvalds/linux/blob/master/fs/locks.c#L2299-L2336)和[设锁](https://github.com/torvalds/linux/blob/master/fs/locks.c#L2422-L2460)的错误顺序有区别。在 Linux ARM64 7.0.0-44-generic 实测，持有写锁、读锁和无锁时，F_GETLK 加 F_UNLCK 都返回 EINVAL，F_OFD_GETLK 加 F_UNLCK 都报告未锁定，目标只读时后者返回 EFAULT。三个 OFD 命令传入非零 PID 和溢出的区间均先得到 EOVERFLOW。设锁的文件打开方式先于 OFD PID 校验。保留有效查询的未改写字段、填充、命名空间 PID、OFD 所有者、范围合并、EOF 和文件偏移规则。

| 时点 | 本次修改和保留条件 |
|---|---|
| 接受 | [原有调度入口](../../crates/trames-session/src/syscall_dispatch.rs)对 5–7、36–38 六条命令走既有策略和直接分派。原文件表提供一个 RecordFile。无效 fd 和 O_PATH 先返回 EBADF。未预建普通文件缓存的描述符也使用原表。 |
| 复制 | [内核已有的 Cursor](../../crates/trames-kernel/src/user_access.rs)按实际页边界读写 LP64 的 32 字节结构。当前 Guest 使用已有硬件访问与异常恢复。Hosted 保持原内存访问能力。删除读写整区预检。页等待只保留文件引用、原参数、缓冲区、已完成字节和阶段。没有跨调度的内存借用。 |
| 提交 | [同一套命令处理](../../crates/trames-linux/src/record_locks.rs)在输入完整后处理一次。GETLK 先冻结结果，写回等待不会重查或重写已完成前缀。非阻塞冲突保留 EAGAIN。阻塞冲突才转到原 inode 的 [RecordWait](../../crates/trames-vfs/src/locks.rs)，共用死锁图、信号和关闭逻辑。进程锁在授予时校验 fd，OFD 锁跟随所持原文件。 |
| 取消与释放 | [文件等待](../../crates/trames-linux/src/direct/file.rs)的既有取消路径取走唯一接收的操作。迟到就绪没有第二个可提交者。等待资源不重复占用执行槽。同步嵌入直接完成复制，无调度器的接口仍不能停放异步等待。 |
| 删除 | 去掉 DirectFile、FileAuthority 预建的记录锁引用、独立的范围解码和写入方法、打开普通文件就创建 inode 锁表的入口、未消费的单持有者查询和重复的阻塞输入解析。保留真实的进程锁和 OFD 释放、死锁图所需的全部冲突者枚举、独立的 flock 文件锁。没有新增 Guest 专用 Linux 实现、驱动、宿主请求或调度策略。 |

## 2. 同输入反例和单位成本

旧镜像来自 R2ax `d095ab2d`，R2ay 仅改变记录与测试。新版正式镜像为本批源码，均为 4 vCPU 的 Session，启用 guest-crng，amd64 无红区。两版对每个 ISA 使用哈希相同的 ELF。每个输入独立启动，4,096 轮，每轮同一有效地址顺序执行 GETLK、SETLK 写锁与解锁、SETLKW 读锁与解锁。另测 fstat、pread、pwrite 和取文件标志。0、1、2 个同 mm 线程各自对不相交的匿名页交替 mprotect。记录成功修改数以确认有并发活动。各线程没有固定修改次数。表内每格分母为 20,480 次有效锁操作。[逐命令计数、实际修改数、ELF 和内核哈希](common-kernel-r2az-20261222/concurrent.csv)

| 后端 | 旧版 0 / 1 / 2 个干扰线程的 EFAULT | 本批 0 / 1 / 2 |
|---|---:|---:|
| 原生 Linux ARM64 对照，Lima | 0 / 0 / 0 | 复用同一 ELF 的结果 |
| Guest HVF ARM64 | 0 / 8,281 / 6,308 | 0 / 0 / 0 |
| Guest KVM amd64 | 0 / 5,092 / 4,791 | 0 / 0 / 0 |
| Guest WHPX amd64 | 0 / 8,084 / 6,697 | 0 / 0 / 0 |

控制项没有 EFAULT 或其他异常。三端有效锁调用共 184,320 次，旧版误报 39,253 次，本批为零。永久回归 [session_locks.c](../../tests/abi/guest/session_locks.c)另覆盖同页与跨页的六条命令、错误 fd、不可访问与只读地址、非法 PID 和溢出。旧 HVF 镜像在错误顺序断言退出 50。同一个 ARM ELF 在原生 Linux 和新版 HVF 退出 0。新版 KVM 与 WHPX 使用相同 amd64 ELF 退出 0。

### 无并发映射编辑的稳态调用

[全部原始时间](common-kernel-r2az-20261222/cost.csv)。相同 ARM64 ELF `e9dd57683cc035292b9e6e9dc7b4b964eb732970590bcf30eb13dd456019abfe`，同一个普通文件的偏移 120、长度 1，结构起点在页内 64 或 4,080 字节。每组预热 160 轮，再测 8,192 轮，每轮同上五个操作。按 POSIX 和 OFD 分别测单页及跨页，核对所有返回和查询结果。HVF 12 对独立启动，奇偶对交换顺序。列出线程时钟每次调用的中位纳秒数和每对相对差的中位数。线程时间包括用户和内核执行，不能用作内核占比。Lima 12 次原生执行是方向参照，缺同机裸机结果。

| 结构 | Linux ARM64 | HVF R2ax | HVF R2az | 配对变化 | 变慢对数 |
|---|---:|---:|---:|---:|---:|
| POSIX 同页 | 186.46 | 634.62 | 541.54 | −14.70% | 0/12 |
| POSIX 跨页 | 185.38 | 768.09 | 546.08 | −29.06% | 0/12 |
| OFD 同页 | 179.79 | 635.99 | 568.78 | −10.65% | 0/12 |
| OFD 跨页 | 177.31 | 770.12 | 571.23 | −25.82% | 0/12 |

正常路径也有收益，但仍有约三倍于 Linux 参照的调用成本。这组测量没有浏览器、设备服务或真实锁竞争，不能外推 Firefox 提速。

## 3. 验证范围与重建身份

- 本批 Runtime 生产 Rust 相对 `67a736ee` 加 215 行、删 257 行，净删 42 行。单元测试、ABI 用例及其入口加 315 行、删 47 行。按修改行所属的生产模块和测试模块分别统计，文档与原始数据另计。
- macOS 上的内核、文件锁、Linux、VFS 定向单元测试分别通过 1、6、16、33 项。另在外层 `trames-core --test kernel-conformance` 跑 5 项，通过原 worker 的文件控制、seccomp、阻塞与死锁图用例。包含查询输出等页时锁状态改变、输入等页时 fd 复用、首段完成后页等待和等待中取消。执行边界检查通过，`--native-mm-clean` 零遗留，1,238 个文件没有公共 std 引用。沿用 R2av 的软件执行器与独立构建证据，未重跑整套产品。
- 正式 Guest 使用 `tests/abi/guest/arm_session_smp.py` 中的 `locks` 用例。ARM64 内核 SHA-256 为 `7d676b0dc8bed55e0d876937953ff84b06727cd1407ef0a855e4d12f2c8fdbb3`，回归 ELF 为 `258eb9bd67251bc2a8b4d57d82a32d88c63aeb464fedabbcb0491a0b975d0b76`。amd64 内核为 `84e26b2247ce1ec82504289a930ba6ac6bc8104d7d1d646b42321b1da073f797`，回归 ELF 为 `09d7e7ee1fc375d4068662164ae9ba80cb46a304201c9e66a3ff9a30c12f39b3`。
- [gVisor resident](../../tests/gvisor/resident.py) 复用 12 月 12 日冻结的 ARM 清单与用例，Guest HVF、512 MiB、每例独立启动，`--suite fcntl --suite flock --chunk-size 1`。fcntl 97/97、flock 34/34，零跳过。这一组不覆盖双 ABI 全量差分。
- Linux amd64 Hosted KVM 的原 `amd64-session --locks-only` 在 1、4 CPU 各通过一次。交叉构建时改用支持 ELF 的归档工具并补齐目标系统库搜索目录，测试程序剥离调试信息后运行。未改产品构建。临时输入与 Guest 验证目录在各开发机清理。
- Windows Dev 从 R2ay 配对点 `e849afe` 的 WHPX 代码与本批 Runtime 构建临时 release 产物。CLI 为 `e85ff24a46febb76e34b7a98c5004da99b43374cc279ce0b3cec40febaa1889a`，正式监视器为 `3c573f0b8e9e5489c96f091197df7419f7dfcc25192606f9804337ffd18a9c62`，4 CPU、4 GiB 的 Session RAM 为 `6d29d792fde9bcf484cada181d0669b1841f1b2de50a5e932ba80067a87f82c4`。不覆盖稳定版。

## 4. Windows Dev 的 Firefox 复测

沿用 [R2ay 的测量环境和口径](common-kernel-r2ay-20261222.md#3-windows-的对照边界)。本次平台配对起点为 iPad `e8be752d`、macOS `fc65750`、Linux `2719f6d`、Windows `e849afe`、Android `990b3ae`。正式轮和带计数器的诊断轮使用相同 CLI、不同 RAM。每个页面使用独立的 Firefox 配置，启动环境时固定 4 CPU 和 4 GiB。保留[输入和程序哈希](common-kernel-r2az-20261222/inputs.csv)、[应用计时](common-kernel-r2az-20261222/firefox-perf.csv)、[两遍滚动](common-kernel-r2az-20261222/firefox-scroll.csv)、[长停顿](common-kernel-r2az-20261222/firefox-gaps.csv)、[滚轮标记](common-kernel-r2az-20261222/firefox-wheel.csv)和[原始报告摘要](common-kernel-r2az-20261222/firefox-hash.csv)。

### 退出与文件锁

诊断内核按 vCPU 统计 amd64 syscall 72 的六种记录锁命令，成功、EFAULT、EAGAIN、其他错误分列。每次启动浏览器前，测试进程对临时文件和六条命令各传一次无效指针。四次对照均准确增加六个 EFAULT。下表只计对照结束至 Firefox 退出的差值，包含该环境内其他进程的同类调用。未按进程推断 SQLite 独占这些调用。[逐命令和分段计数](common-kernel-r2az-20261222/fcntl.csv)

| 环境 | 页面 | 成功操作 | 其中滚动报告至退出 | EFAULT | 其他错误 |
|---|---|---:|---:|---:|---:|
| Alpine Guest | PNG | 581 | 7 | 0 | 0 |
| Alpine Guest | 首页 | 1,561 | 13 | 0 | 0 |
| Debian Guest | PNG | 717 | 10 | 0 | 0 |
| Debian Guest | 首页 | 1,755 | 10 | 0 | 0 |

四次诊断均正常退出，4,614 次成功操作之外没有记录锁错误。旧版的误报已在独立并发用例上复现并消除。此处只对本次回放负责，无法据此排除所有退出问题。诊断轮不并入正式性能结果。

### 正式计时，每个发行版五对

本节补齐 Runtime `27ee91ef` 的原对照，独立于 [R2ba 文件传输](common-kernel-r2ba-20261222.md)修改。核对 inputs.csv，十对沿用同一正式 RAM、CLI、监视器和页面夹具。首对与后续轮次间隔数小时，每个发行版按 GH、HG、GH、HG、GH 顺序独立启动，每次依次运行固定 PNG、实时首页、独立批量图片与滚轮测试。g111 的滚轮结果已写出，汇总脚本随后读取不存在的 viewport 字段报错。保留原数据，修正汇总后只补 h111。所有启动均已恢复原资源设置并清理临时目录。

正式轮 80/80 有效、均正常退出，日志未见 STORAGE_IOERR。报告至退出用时的中位数 / 最大值，Alpine Guest 1.28 / 1.56 秒、Hosted 1.76 / 2.76 秒，Debian Guest 0.89 / 1.14 秒、Hosted 1.20 / 1.81 秒。未重现 R2ay 的退出超时。WebGL、Vulkan 扩展与桌面服务警告仍可见。Debian 两种部署的 40 份正式页面日志各出现一次 Firefox seccomp 的 syscall 28 警告。未证明这些警告与空窗有因果关系。退出改进与文件锁修复相符，尚不能把先前每次失败都归结于锁。

用 [pairs.py](common-kernel-r2az-20261222/pairs.py) 从同目录的 perf、scroll、wheel 三表重建[逐指标配对统计](common-kernel-r2az-20261222/firefox-pairs.csv)。记录原值范围及每一对 Guest / Hosted − 1 的中位数。下表各格按 Guest / Hosted 列出各侧中位数，最后三行在每侧 50 个滚轮标记上直接统计，p95 为向上取整的第 48 项。窗口回执、rAF 均不能代替实际不同呈现帧。滚动页均可见，视口 1280 × 888、DPR 2，两遍均从 0 滚到 3840，复滚沿用第一遍的页面状态。

| 指标 | Alpine | Debian |
|---|---:|---:|
| Dev 环境冷启动，秒 | 16.26 / 7.81 | 1.23 / 0.72 |
| 第一轮 Firefox 会话就绪，秒 | 7.14 / 8.81 | 12.075 / 13.335 |
| 单独 112 张 PNG，URL 至 decode，张/秒 | 122.1 / 71.6 | 108.2 / 74.9 |
| 批量 fetch，张/秒 | 193.1 / 129.9 | 150.9 / 139.1 |
| 预取后 Blob 解码，张/秒 | 397.2 / 144.1 | 530.8 / 154.3 |
| 固定页面首个图片响应，ms | 408 / 349 | 471 / 591 |
| 固定页面首张解码，ms | 542 / 602 | 573 / 694 |
| PNG 首滚窗口回执，Hz | 40.42 / 34.21 | 37.31 / 37.95 |
| PNG 首滚 rAF，Hz | 42.83 / 37.71 | 53.80 / 53.46 |
| PNG 复滚窗口回执，Hz | 47.79 / 45.48 | 39.89 / 45.36 |
| PNG 复滚 rAF，Hz | 49.20 / 49.89 | 41.64 / 46.69 |
| 首页轮 Firefox 会话就绪，秒 | 4.24 / 7.80 | 10.08 / 12.89 |
| Firefox 启动至检测到首页卡片，秒 | 10.71 / 14.57 | 15.77 / 19.45 |
| 会话就绪至检测到首页卡片，秒 | 6.48 / 6.77 | 5.68 / 6.56 |
| 首页首滚窗口回执，Hz | 27.86 / 29.61 | 29.42 / 32.53 |
| 首页首滚 rAF，Hz | 24.03 / 25.12 | 29.34 / 32.24 |
| 首页复滚窗口回执，Hz | 36.64 / 34.55 | 32.22 / 35.15 |
| 首页复滚 rAF，Hz | 38.13 / 34.88 | 37.48 / 41.57 |
| 滚轮标记至回执中位数，ms | 44.20 / 41.81 | 48.51 / 44.95 |
| 滚轮标记至回执 p95，ms | 163.47 / 153.85 | 104.91 / 283.24 |
| 滚轮标记至回执最大值，ms | 177.45 / 304.98 | 225.27 / 467.72 |

**时间起点。** 环境冷启动包含 Dev 命令、配置和状态确认，Hosted 还有配置还原。两个发行版的十对环境冷启动中，Guest 全部更慢，尤其是 Alpine。第一轮 Firefox 使用固定 PNG。首页轮另起 Firefox 进程，环境已经运行。[首页脚本](../../tests/perf/firefox-scroll.py#L303)在进程启动前计时，导航命令返回后每两秒检查一次卡片。表中会话就绪到卡片的间隔逐轮相减后再取中位数。十对均更早检测到卡片，单看会话就绪后，Alpine 仅 3/5 对更早，Debian 为 5/5。不能把整个差值归给页面自身，也不能将独立测试的冷启动和首页时间直接相加。

### 仍能复现的停顿

- 独立 PNG 的 URL 至 decode 吞吐十对均较高，Alpine、Debian 配对变化中位数分别为 +71.70% 和 +42.93%。固定 PNG 首滚回执在 Alpine 五对均较高，在 Debian 四对较低。Debian 复滚五对回执和 rAF 都更低，配对变化中位数为 −10.78% 和 −9.59%。
- 固定 PNG 每侧十段滚动。Alpine 的完整回执间隔超过 500 ms 共 3 / 2 次，最长空窗 998 / 690 ms。Debian 为 5 / 0 次，最长空窗 843 / 355 ms。Debian Guest 五次启动每次都出现，g121–124 复滚分别为 751、843、782、602 ms，g125 首滚 654 ms。所有固定页单段回执间隔 p95 均小于 80 ms，仍会漏掉这些停顿。
- [窗口分析](../../tests/perf/whpx-scroll.py)的长停顿明细以 rAF 间隔超过 500 ms 为触发条件，回执各自计数。Debian Guest 每次有一段 rAF 长空窗，依次为 745、864、773、626、684 ms。窗内新提交依次为 0、2、0、1、2。已有窗口在途覆盖各为 33、66、38、66、54 ms，提交到排队前覆盖各为 0、6、0、12、7 ms。两类覆盖可能交叠。逐窗以 rAF 间隔减去两类覆盖之和，得到未覆盖时间下界，向下取整分别为 711、791、739、547、622 ms。优先对齐同一空窗中的上一帧依赖、任务就绪至实际运行、Vulkan 请求与返回和下一次提交。没有新提交也可能在等上游资源。
- 首页首滚回执 9/10 对更低，Alpine、Debian 配对变化中位数分别为 −5.91% 和 −9.57%。首页滚动超过 500 ms 的回执间隔，Alpine 为 3 / 0 次，Debian 为 1 / 0 次。Alpine Guest 三次均未同时出现超过 500 ms 的 rAF 间隔。首页内容不固定，Alpine 在滚动前可见的封面计数有 10 与 19 两档。首滚结束时 Alpine 封面数为 43–46 / 43–46，Debian 为 44–46 / 44–46。保留所有输入，避免用实时页面独立判断内核退化。

### 范围与回退

已覆盖文件锁的原失败输入及每个发行版五对同机启动。未测实际不同呈现帧、同机原生 Linux、新旧 Hosted 的完整配对或全部产品。当前数据不能放行 Guest。独立调优仍待审查。若锁行为出现回归，先停止受影响测试，排空写回，按本节起点的五端引用和 Runtime `67a736ee` 冷启动复现。
