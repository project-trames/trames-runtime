# 文件和共享大映射的稀疏后备

[通用内核计划](../roadmap/trames-kernel-tramix-20261213.md#guest-内核同步与互斥锁) · 2026-12-16

## 目标与行为边界

基线 `72008da2`，实现 `f73d5766`。原系统调用入口和显式描述符总量都在 4,194,304 个 4 KiB 页处拒绝映射。即使删除检查，原有实现仍会按整个虚拟长度构造后备对象。现在普通文件、共享匿名区、私有 HostFS 文件、FUSE 线性映射和收包环均可按范围持有来源。保留进程地址上限、RLIMIT_AS、可调 VMA 数量、映射权限、文件偏移、对象几何和显式内存预算。设备专用映射仍由各自接口验证。

- [共享内存索引](../../crates/trames-shared/src/memory.rs)使用 core 和 alloc。共享匿名对象及 AF_PACKET 收包环按对象偏移保留规范页。两个进程在 fork 后才访问的页仍然共享数据。2 MiB 用于选择显式或稀疏表示，不影响准入。
- [原内存实现](../../crates/trames-memory/src/backing.rs)保留原始对象、起点和权限。区间切分后保持文件偏移。普通读取、写入、私有 COW、映射移动、共享别名、截断、回写继续走同一套后备对象。写授权沿用最初的打开文件描述和租约。收包环仍检查总长度、偏移和配置期间的映射引用。
- [并行执行](../../crates/trames-memory/src/anonymous.rs)在首次触及冷后备时通过当前 mm 的检查点建页。等待按映射代次和页合并，队列只保留弱引用。取消或替换后不会在另一映射上执行旧请求。单点缺页准备一页。发现连续访问后沿访问方向准备最多 256 个描述符，遇到拆分边界停止。权限、fork 建议和 userfault 检查覆盖冷区间。禁止将此类范围按普通私有匿名 RAM 导出。
- Trames 仍按实际触页收费，现有只读 `/proc/sys/vm/overcommit_memory` 改为如实报告 1。没有实现模式 0 和模式 2 的动态切换或全局提交核算。Linux 对照机约 8 GiB RAM、无交换区、模式 0，默认 32 GiB 共享匿名映射返回 ENOMEM。以下大映射测试显式指定 MAP_NORESERVE，未改宿主策略。

## 对照结果

[功能探针](../../tests/abi/linux-sparse-backing.c)以 AArch64 Linux gcc -pthread -O2 -static 构建。原生和 Hosted 使用同一个 ELF，SHA-256 为 `74f1f72035bac65b27fcb31ac7dd720246831ccdc19134e86a670ef70e8a91c3`。旧 Hosted 在 1 和 4 CPU 下均在第一次 mmap 返回 ENOMEM。原生、最终 Hosted 单核和四核均全部通过。覆盖 32 GiB 共享匿名、memfd 共享与私有映射、mincore、mprotect、mremap 零长度别名、固定移动、fork 后首次触页、四线程跨别名累加、MADV_DONTNEED、msync、截断后的 SIGBUS、重新增长、F_SEAL_FUTURE_WRITE 和描述符关闭。

[耗时探针](../../tests/abi/linux-backing-sequential.c)的 ELF SHA-256 为 `bce4ef153dc54fc0950c7aa3ba782d273074d1557909e6cc78815604c9a87448`。macOS Hosted 调试版解释器使用默认配置。交替执行新旧版，排除一次预热后取完整进程耗时中位数。稀疏组取三次，连续组取七次。内存为宿主进程峰值 RSS，含运行时及程序装载。

| 场景 | CPU 数 | 原耗时 | 当前耗时 | 宿主峰值 RSS |
|---|---:|---:|---:|---:|
| 256 MiB 读写首尾页 | 1 | 703.5 ms | 16.3 ms | 126.59 → 38.33 MiB |
| 256 MiB 读写首尾页 | 4 | 703.2 ms | 15.8 ms | 126.61 → 38.39 MiB |
| 双线程顺序写 8 MiB 每页首字节并核对 | 1 | 56.4 ms | 57.9 ms | 未测 |
| 同上 | 4 | 43.5 ms | 50.6 ms | 未测 |

逐页请求的中间版本在另一轮四核调试测量中用时约 1.96 秒，触发本批连续访问优化。最终四核连续写仍比基线慢约 16%。后续需测首次缺页、快照更新和不同批量开销。未测发布构建或 Firefox 帧率。

## 验证

- macOS 和 AArch64 Linux 八库单测通过。优化后在两端单独复跑内存库，另在 Windows Dev 跑三项稀疏回归。Hosted kernel-conformance 639 通过、7 忽略。
- gVisor 原生 Linux、Hosted 1 和 4 CPU 逐项比对一致。brk 1、mincore 5、munmap 3、mremap 34、mmap 118、madvise 18、memfd 20、msync 110。每组环境合计 309 项通过，均跳过 MemfdTest.TmpfsFilesHaveSealSeal。
- [共用执行测试](../../tests/abi/revocation.rs)在解释器、HVF 和 AArch64 KVM 上验证了 32 GiB 映射的首次缺页、重试、父子共享与撤销。KVM 另有八项硬件测试通过。Windows Dev WHPX 映射撤销与共享脏页重新布防均通过，测试临时目录已清理。Linux 原生 JIT 在同一映射的 1 GiB 位置保持零回退，32 GiB 末页超出其 16 GiB 快速访存窗口，读写各回退一条指令。双地址测试分别核对这两种执行开销和数据结果。
- x86_64 Linux 十一库与 Windows 七库编译检查通过。Windows、iOS、Android 交叉检查 shared、memory 和 elf。未在移动端实际运行。裸共享配置通过 18 项测试和 Clippy。裸链接检查覆盖 ARM64 与 x86_64，分别在 Linux 和 WSL2 执行探针。该验证只覆盖已移植的依赖。
- 执行边界和标准库扫描通过。1,045 个扫描文件、2,354 处显式 std、734 处普通库候选，其中 561 处同步。普通库候选数不含通过第三方库引用的锁。新索引由调用者提供同步，原内存及网络模块的对象锁仍需单独审查。完整内核尚未裸链接。
