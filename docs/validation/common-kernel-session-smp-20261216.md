# 原 Session 的 ARM64 多核执行与跨核同步

[通用内核计划](../roadmap/trames-kernel-tramix-20261213.md#guest-内核同步与互斥锁) · 2026-12-16

代码提交 `b9a3304e`，第 386 批。

## 接管范围

[共同启动入口](../../guest/common/session.rs)只创建一个原 Session 和一个 [Resident](../../crates/trames-shared/src/embedding/resident.rs)。启动 CPU 运行原有进程和文件系统初始化，其他 CPU 直接进入同一个执行器的 serve。原 Session 的任务组、调度队列、futex、信号、定时器、Linux、Memory 和 VFS 仍是唯一的运行时所有者。ARM64 上的次级 CPU 没有再进入旧测试板的任务表或系统调用分发器。

[打包器](../../tests/abi/guest/arm_session.py)把请求的 CPU 数传给链接器和 Rust。每个 CPU 有单独的执行本地存储、两端带未映射保护页的内核栈、抢占状态、定时器缓存、只读随机数页和诊断页。CPU 编号由监控器传入，ARM64 在进入 Rust 前写入 TPIDR_EL1，用户 TLS 继续使用 TPIDR_EL0。各自的异常栈保存通用寄存器、全部向量、FPCR 和 FPSR。启动时等待各 CPU 的本地中断控制器就绪，发布执行器后用 GIC SGI 唤醒。每个执行槽退出前排空已接收工作，监控器等到副核结束才读取结果。

[HVF 和 KVM 的监控器](../../tests/abi/guest/arm_session_smp.h)只在启动阶段协调处理器创建。常规等待由 Guest 执行 WFI，工作队列和唤醒条件在 Guest 内。每个 CPU 的随机页仅在该 CPU 停在设备访问时补充。监控器不代替 Linux 分配任务。多核启动前缀有独立标记，校验镜像中的处理器数、栈间距和区域范围。原单核前缀仍可使用。

## 映射和生命周期

[用户执行层](../../guest/common/cpu.rs)的每个地址空间按 CPU 分开保存根表、硬件页引用和写入日志。线程共享原 Memory 和后备页。一次进入只取出当前 CPU 的表，检查映射版本和发布状态后使用。安装叶项、处理缺页和执行用户代码期间不持有表槽守卫。映射读准入失败时返回原有 PageWait，交给原 Session 挂起和重试。

ARM64 多核每次离开用户执行段都先断开 TTBR0，再在本 CPU 失效用户 ASID，完成后才离开映射读区间。指令缓存失效覆盖共享域。映射变更仍使用原来的执行线程会合机制，未打开 concurrent_mappings。这样可以验证跨核撤权，代价是每个活跃 CPU 都可能重新建表和填充 TLB。尚未实现用户线程不停机时的远端撤权和页表增量更新。单核保留原 ASID 缓存。Hosted 硬件后端、[JIT 的 34 位直通窗口](../../crates/trames-jit-v2/src/native/fastmem.rs)和用户虚拟地址范围未改动。

## 竞争处理

原来在单核下不会竞争的若干同步入口，在双核和四核下会把 Busy 当成不可达错误。把调度队列原有的[执行器内部等待](../../crates/trames-shared/src/sync/guest.rs)移到共享库。无竞争时直接取得对象，竞争时订阅原对象释放信号并重新检查，再通过当前执行器等待。等待期间不重入另一个任务，不持有禁止抢占的自旋守卫。该机制会占用一个执行槽，只用于所有者可在当前同步调用内完成的元数据操作。Linux 阻塞系统调用继续使用已有等待和恢复协议。Hosted 仍用标准库原锁。

| 对象 | 同步边界 |
| --- | --- |
| 任务组、父子关系、退出监听、子进程、信号目录 | 原父子图可进入任务组或子进程目录。通知在关系更新之后发出。信号目录按目录、成员顺序访问，保留并行读 |
| 资源限制和旧地址空间 | 创建进程可进入限制目录。跨进程操作取得稳定引用后释放目录。旧地址空间只在取走与交还工作时持有索引，回收和资源关闭在外面执行 |
| 信号处置和投递 | 先查处置，再更新待处理队列。同时访问两队列时先线程后进程。两种架构的信号帧都持有原处置表的引用，写用户内存时不持有表锁 |
| 退出回收和统计 | 按原队列移交工作，资源等待仍由原请求持有。释放队列后再通知 |
| futex | 原分片顺序和票据短操作不变。分片和就绪收件箱独立等待，用户任务等待不占有分片 |
| 定时器 | 先从注册表摘除，再处理每个定时器。状态先于截止时间索引，释放索引后唤醒 |
| cgroup、inode、伪节点目录 | 成员表处理并发加入和退出。读设备完成后按 inode 更新访问时间。缓存索引独立于内容，文件字节和 I/O 继续用原准入 |

开发中先后在任务组、父子关系、退出回收、futex、定时器、inode 和进程限制目录观察到竞争错误。额外的管道用例在双核 KVM 触发一次通用锁断言，旧日志未记录对象类型。审查了子进程同时退出时的 SIGCHLD 投递和处置表访问。保留普通锁的准入要求，补充对象类型诊断。不能凭复测结果反推当时的具体锁。

新增的执行器竞争测试要求无关工作唤醒时重新等待当前对象，直到持有者发布结果后才能执行下一个任务。尚未证明任意锁组合无死锁，仍须检查慢路径持有时长、嵌套顺序和任务级等待覆盖。

## 实测

- macOS 和 Linux 均完成 Hosted Session 构建检查。按变更范围分组运行了共享库无默认特性 104 项、任务与定时器等 168 项、VFS 148 项、进程关系与限额 35 项、信号 157 项，均通过。各组过滤条件有交集，不合计为独立用例数。
- ARM64 单核、双核、四核以及 amd64 单核镜像均通过裸目标链接检查和页表走查。所有内核栈上下保护页都没有映射。单核和双核在 HVF 与嵌套 KVM 各通过正常启动、七组隔离、抢占与浮点恢复共 9 项。
- ARM64 原生 Linux 对照沿用 [arm_threads.S](../../tests/abi/guest/arm_threads.S)。7 项中 4 项退出 37，3 项因写入只读、无权限或解除映射的地址收到 SIGSEGV。双核、四核分别在 HVF 和嵌套 KVM 对齐这 7 项，另通过并发读取随机数和 8 轮管道测试。每轮管道里子进程把软限制从 256 降到 128，父进程最终仍读到 256。原生 Linux 用系统 tr 核对输出，VM 使用 Alpine BusyBox。
- 16 个执行参与者轮换时，四核 HVF 各 CPU 的抢占次数为 88、83、84、84，嵌套 KVM 为 91、94、82、91。每个 CPU 均记录了用户执行和缺页。额外压力测试中，HVF 与嵌套 KVM 四核分别完成 5 轮各 9 项，双核 KVM 又单独完成 5 轮管道测试，均通过。
- 四核 HVF 与嵌套 KVM 各通过 Alpine 22 项、Debian 15 项和内存 5 项，另拒绝错误前缀与无效内存授予。覆盖 260 次 exec、memfd、48 MiB 输出和高地址内存。开发期间一次嵌套 KVM 归档测试触发 20 秒看门狗。原镜像单独重跑 3.10 秒，最终四核镜像 4.80 秒。未提高超时，原超时原因未确定。
- amd64 原 Session 单核在 Linux KVM 和 Windows Dev WHPX 各通过 38 项。对比退出码、stdout、stderr 以及指定用例的抢占和空闲记录。未验证 amd64 多核。

## HVF 耗时

[基准脚本](../../tests/abi/guest/arm_session_bench.py)使用同一份 Alpine、同一监控器与本批的三个内核镜像，轮换执行顺序。每种组合先预热一次，再取 9 次中位数。每次启动全新 VM，检查实际 stdout、stderr 和退出码。计时从主 CPU 首次进入到主 CPU 终止退出，包含 Guest 初始化、根目录导入、任务运行和调度。监控器创建 VM、创建副核和等待副核线程退出的时间不包含在内。

| 负载 | 单核 ms | 双核 ms | 四核 ms |
| --- | ---: | ---: | ---: |
| 三段管道 | 12.128 | 13.044 | 13.215 |
| 单 shell 递增 20,000 次 | 21.184 | 22.177 | 22.268 |
| 四个 shell 各递增 80,000 次 | 208.776 | 112.391 | 67.420 |

同一组并行工作，双核加速 1.86 倍，四核加速 3.10 倍。短管道和单任务在四核下分别多用 1.087 ms 和 1.084 ms。当前计时尚不能把这部分开销归因于启动、调度或 TLB。没有与旧产品或原生 Linux 做同口径性能比较，也没有测 JIT、WHPX 桌面、Firefox 或 Vulkan。

## 复现

在 Runtime 根目录按[单核说明](common-kernel-session-el1-20261216.md)编译 SESSION_BOOT 监控器并在 macOS 签名。使用相同架构的 Alpine 根目录。跨主机测试可传 --threads 指定在构建端生成的 arm_threads ELF。

```sh
python3 -B tests/abi/guest/arm_session.py target/arm1
python3 -B tests/abi/guest/arm_session.py target/arm2 --cpus 2
python3 -B tests/abi/guest/arm_session.py target/arm4 --cpus 4
python3 -B tests/abi/guest/arm_session_smp.py --kernel target/arm4/kernel --monitor ./session-monitor --rootfs "$alpine"
python3 -B tests/abi/guest/arm_session_check.py "$alpine" --kernel target/arm4/kernel --monitor ./session-monitor
python3 -B tests/abi/guest/session_memory.py "$alpine" --kernel target/arm4/kernel --monitor ./session-monitor
python3 -B tests/abi/guest/arm_session_bench.py "$alpine" --monitor ./session-monitor --kernel target/arm1/kernel --kernel target/arm2/kernel --kernel target/arm4/kernel
```

ARM64 Linux 原生对照使用 arm_session_smp.py --native，在运行前禁用 core dump。三个撤权测试预期被 SIGSEGV 终止。双核使用 --cpus 2，单核省略 --cpus。

## 尚未接管

amd64 的原 Session 仍仅支持一个 vCPU，需要独立 TSS、系统调用入口暂存区、内核栈和 APIC 唤醒。原 Session 的[CPU 数量处理](../../crates/trames-session/src/lib.rs)和[调度统计](../../crates/trames-session/src/run_queue.rs)仍有 32 CPU 限制，镜像构建暂时拒绝无法完整表达的拓扑。CPU 数目前在构建时指定。更大的 CPU 集合、运行时扩缩、跨核增量失效和全套 gVisor 尚未验收。旧测试板仍被检查点、动态内存和外部设备测试使用，本批没有删除仍有调用方的旧模块。产品默认部署未切换，联网、桌面、移动端和 WHPX 性能结论仍需单独验收。
