# 第 417 批　文件页回收与执行视图的生命周期

2026-12-17 · 基线 `227481b1` · [执行计划 E2](../roadmap/common-kernel-execution-20261217.md) · [上轮压力记录](common-kernel-session-writes-20261217.md)

## 从页缓存到最后一个物理引用

原路径会在文件页首次计费和重新读入时使回收扫描失效。请求的字节数变大也可能再次排队。每个地址空间都会放弃整份并行快照，再各自扫描同组资源。文件页的最近一次回收记录还可能比旧映射活得更久。这样一来，回收可能扩大下一次执行时要分配的工作集。

1. [普通文件](../../crates/trames-vfs/src/file_cache.rs)和 [FUSE](../../crates/trames-vfs/src/fuse/mount/cache.rs)在各自的填充或布局保护下，确认页可回收并发布归属组，再通知原有[映射成员](../../crates/trames-memory/src/backing.rs)。普通失效、失败的写回和已分离的私有副本不会发出压力淘汰通知。
2. [驻留状态](../../crates/trames-execution/src/memory/residency.rs)将已淘汰的旧映射按缺页重新准入。只在淘汰时发布[地址空间回收代次](../../crates/trames-memory/src/residency.rs)。同一页在本进程重新读入后，之前的通知失效。其他进程提前读入和写脏的内容仍由原提供者管理。
3. [原地址空间检查点](../../crates/trames-memory/src/cgroup_memory/reclaim.rs)按组和代次合并请求，待运行者交还视图、提交写入后处理。同一物理页的全部旧别名都要撤销。提供者按物理字节选择回收目标，不能按虚拟地址数量截断。连续地址合并，保留无关帧，通过[原有增量日志](../../crates/trames-memory/src/parallel/snapshot.rs)退还快照引用。回收发起者负责下一次全组检查。
4. [Guest 页表](../../guest/common/cpu.rs)在该地址空间全部 CPU 已经退出时同步撤销受影响的休眠根和写入登记。沿用原有架构撤销操作，遍历时不持有槽锁。Hosted 保留原有发布校验。仍未允许在其他 CPU 使用该地址空间期间改写活动页表。
5. [扫描计数](../../crates/trames-memory/src/pressure.rs)直接统计稀疏匿名区间内的实际驻留页，避免构造全部地址列表或读取区域模板。[物理回收计数](../../crates/trames-memory/src/pressure/physical.rs)取自隐藏根组累计释放量，包含等待完成后最后一个外部引用的释放。Hosted 的主动通知路径仍独立计数。

`pgscan_direct` 包含驻留扫描和提供者选中且已释放的页，`pgsteal_direct` 记录实际回收。两个计数的口径均已修正，不能直接用前后批次的比值声称加速。一个物理页可以对应多次映射撤销，仍有固定引用时回收计数不会提前增加。

## 验证

Apple 上 trames-execution、trames-memory、trames-vfs 分别通过 1、113、8 项相关测试，另有两个手动计时项目保持忽略。相同三个 crate 的 Linux amd64 测试目标通过编译检查。新增覆盖包括[跨别名和重新读入](../../crates/trames-memory/src/cgroup_cache_tests.rs)、未变化的地址空间合并不同大小的请求、拆分 4 GiB 稀疏区间后驻留页由 3 变 2、等待和任务迁移后才释放的最后一个物理引用。文件写回和另一进程提前写脏的回归测试一并通过。

[别名用例](../../crates/trames-memory/src/cgroup_cache_tests.rs)先保留一个外部视图，确认不能提前撤销。释放后一次空检查保持原快照。四个地址中三个指向同一物理页，仅回收一页也撤销这三个地址，合并为两段。重新执行时累计全量构建仍为一次，增量更新一次。重新读入后再回收另一个页，仅撤销第四个地址。

### 正式内核与 VM

用 [Session 构建器](../../tests/abi/guest/arm_session.py)生成 AArch64 和 amd64 的单核与四核普通内核。四个 ELF 均通过指令检查。每个配置依次在 128 MiB 独立实例运行[压力与退出后复用](../../tests/abi/guest/session_pressure.c)、[撤销和重映射](../../tests/abi/guest/session_mappings.c)、[写入发布](../../tests/abi/guest/session_writes.c)。三种后端共 18 次退出码均为 0，用户程序输出和错误流为空。压力程序要求第一个子进程因超额触页被 SIGKILL，原父进程能写读并释放 16 MiB，再创建一个正常完成 8 MiB 写读的子进程。

| 后端 | 单核压力耗时 | 四核压力耗时 | 映射与写入 |
|---|---:|---:|---|
| HVF AArch64 | 2.077 s | 2.098 s | 单核与四核通过 |
| KVM amd64 | 2.713 s | 2.719 s | 单核与四核通过 |
| WHPX amd64 | 2.293 s | 2.290 s | 单核与四核通过 |

各配置一次，包含耗尽后等待。用途为验证回收生命周期，不能据此排列后端性能。

### 真实会话的剩余问题

同一四核 HVF 普通内核，Firefox 153.5.1，[独立观察进程](../../tests/abi/guest/session_firefox_compare.py)在浏览器前建立流，结束后核对原 PID 和挑战应答。两次失败的原流均断开，即使后来有新的 ready 日志也记为失败。

| 授予与监视器 | 观察 | 原连接 |
|---|---|---|
| 1 GiB 普通 | CPU 2 在 [Operations::read_recursive](../../crates/trames-shared/src/access.rs) 遇到独占操作，未先取得读取许可，触发断言。生产调用方集中在套接字路径，具体调用点尚未捕获 | 断开 |
| 2 GiB 异常退出采栈 | 完成键盘、滚轮、两轮滚动、112 张图片和正常退出 | PID 2 存活 |
| 1 GiB 异常退出采栈 | 10.059 s 就绪，37.6 s 完成输入，81.926 s 进入滚动页。随后 CPU 3 因 4,096 字节分配失败终止内核 | 断开 |

2 GiB 单次就绪 5.677 s，输入耗时 29.7 ms，滚轮命令中位数 14.3 ms。两轮页面回调 60.01 和 60.07 Hz，间隔 p95 为 22 和 21 ms，最大 25 和 28 ms。图片响应收齐 283 ms，当时已完成 40 张。全部完成 506 ms，最长相邻完成间隔 15 ms。离线无头页面回调不代表真实显示帧率，单轮数据无法判定性能变化。本批没有重测 Windows 浏览器或 Hosted 对照。

四核 ARM64 ELF 的 SHA-256 为 `e6f3bf2af4ceac002a268651343c4404055f84fe809e1daa5f1f89fa21a40539`。对 SP_EL1 附近候选返回地址核对同一 ELF 的分支指令。[parallel_view](../../crates/trames-memory/src/parallel/commit.rs) 在相对地址 0x8f94c8 调用 prepare_frame，0x963ee8 发起 4 KiB 分配，0x963eec 空指针分支到 0x9642c4，0x9642cc 调用分配失败处理。共享存储快照和普通页复制均可到达此分配点。无法仅由栈区分具体源页。此次记录确认了复制路径，不能由此断定整个工作集都来自 fork。

**E2 仍未通过。** 需要在写入前维持父子只读共享，核对首次写入时的物理准入、执行视图、硬件页表和失效范围。进程创建失败回滚、元数据分配、回收过程中剩余临时分配和套接字竞争仍须处理。保留 1 GiB 原连接断开的两个反例。没有切换产品默认部署，也没有改变内存预算。
