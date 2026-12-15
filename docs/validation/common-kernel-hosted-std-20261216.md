# Hosted 内核全库依赖迁移与共用时钟

[通用内核计划](../roadmap/trames-kernel-tramix-20261213.md#guest-内核同步与互斥锁) · 2026-12-16

实现提交 `9a9e9d70`，基于 `862ca6e1`。基线只在 `19226a82` 之后添加计划。第 290 批的 iPad、Windows、Mac、Linux、Android 引用依次为 `e2fd3800`、`8b029c7`、`ea5aa1e`、`2895720`、`54c78fc`。本批修改标准库依赖与部署接口，未新增系统调用，未替换产品默认内核。

## 横向迁移

[扫描与复查步骤](../../tests/abi/kernel-std/README.md)覆盖 11 个内核 crate。两次批量改写共涉及 532 个不同文件。第一个统计点在拆出共享等待机制之后、批量改写之前。显式 `std` 路径按导入叶子或路径计数，包括测试、宏中的显式路径和各平台条件分支。原来 6,424 处，2,493 处改用 core，950 处改用 alloc，264 处改用共享时间接口。新增的 Hosted 时钟出口重导出四个标准库名称。最终 1,032 个文件里还可见 2,721 处显式路径。

| 源码范围 | 改写前 | 当前 | 后续归属 |
|---|---:|---:|---|
| shared | 242 | 135 | 宿主存储、原生事件、协议、锁和时钟适配 |
| execution | 6 | 5 | 检查测试用线程和同步设施 |
| kernel | 232 | 104 | 任务和计时器的 Hosted 依赖 |
| kernel-files、kernel-net | 0 | 0 | 保持无宿主依赖 |
| memory | 965 | 242 | 物理页供应、映射、回收及同步 |
| elf | 6 | 0 | 本 crate 生产代码使用 no_std，完整依赖树仍有 memory 和 Hosted shared |
| net | 666 | 245 | 分离原生套接字和虚拟网络策略 |
| vfs | 2,596 | 1,306 | 存储、设备、I/O 错误和对象同步 |
| linux | 708 | 272 | 调用入口、用户复制与外部完成 |
| session | 1,003 | 412 | 执行槽、调度、线程和暂停 |

剩余显式路径分为同步 930、平台 669、线程 616、I/O 462、panic 捕获 27、哈希容器 13、Hosted 时钟出口 4。另有 5,286 个 prelude 相关标识符、2,280 个宏调用候选、1,350 个平台依赖标识符。这些候选包含已显式导入的名称。宏展开、别名解析、生成代码、传递依赖和实际链接仍须单独核对。以上计数不能换算为迁移完成率。

## 代码归属与部署

| 原有位置和调用 | 统一实现与部署边界 |
|---|---|
| shared 的 lib.rs、readiness.rs、host_events.rs | 共享存储移到 [storage.rs](../../crates/trames-shared/src/storage.rs)，仅 Hosted 编译。原有 IoSignal、弱引用登记、独占选择、原子发布、注销和解锁后通知在 [wake.rs](../../crates/trames-shared/src/wake.rs)。Hosted 的 Readiness 委托给 WakeQueue，保留平台驱动。裸链接事务用相同队列和本地借用验证，尚未替换 Guest 文件调度器。 |
| kernel 的 sync.rs、futex/queue.rs | [Lock](../../crates/trames-shared/src/lock.rs) 统一静态接口，内核重导出。保留 Hosted Mutex 和 Apple 原有独占 RwLock。RefCell 限单一所有者。登记表可能分配，不能置于禁止抢占的短自旋锁下。没有批量替换锁。 |
| 内存、文件、网络、任务、信号等计时调用 | [时间接口](../../crates/trames-shared/src/time.rs) 在 Hosted 重导出 std 类型。Guest 链接到同一镜像内的 Rust 取样函数，AArch64 读取已有虚拟计数器，amd64 读取已有 TSC，墙钟沿用启动记录。通用层处理有符号时间差、负向运算、饱和与溢出。会话暂停和 CPU 计时策略仍由原模块持有。 |
| 构建与回归 | [边界检查](../../scripts/check-execution-boundaries.py) 对已迁移类别拒绝新增直接引用。[裸链接检查](../../tests/abi/kernel-link/check.py) 允许共享基础库，同时拒绝 default、hosted、std-locks 特性泄漏。Hosted 的 session 继续绑定 HVF、KVM、WHPX，未改后端选择。 |

## 验证

- macOS / Linux 均通过 ELF 16 项、execution 40 项、shared 42 项、Hosted kernel 484 项、关闭 kernel 默认特性的 219 项、session 全部 44 项。memory 分别通过 415 / 418 项，各忽略 5 项。测试构建可能合并依赖特性，裸构建单独检查。
- 两端 amd64 ABI 定向测试分别通过 Linux 调用层 400 / 400、网络 69 / 69、VFS 349 / 348，默认 ABI 调用层均通过 376 项。每个调用层选择各忽略 1 项。两端 session 的 guest-amd64 构建检查通过。macOS 解释器内核一致性定向测试通过 248 项。Windows x64、iOS arm64、Android arm64 交叉检查 shared、memory、elf 通过。未运行 WHPX 或移动端产品。
- shared 独立关闭默认特性后 4 项通过。两个裸目标实际链接仅测试退出进入 Linux。AArch64 裸事务在 Linux 执行通过。AArch64 六种普通镜像与三种专用镜像通过指令检查，普通镜像另做布局检查。amd64 普通与 SSE 睡眠镜像通过构建与指令检查，未执行。
- Hosted HVF 映射撤销通过。Hosted ARM KVM 单步用例首轮在 hardware.rs 的 Trap 断言失败，其余 7 项通过。单步独立重试 3 次通过，撤销测试通过。随后在同一 Linux VM 交替运行旧版和新版硬件测试各 20 轮，双方均为 20 × 8 项通过。首次失败原因未明，保留记录。
- Guest HVF、KVM 各完成 36 次事件场景和 33 次专用异步 I/O 场景。没有把这些结果计入 Hosted 硬件覆盖。
- 工具各 4 项单元测试、边界检查、改动文件格式及差异检查通过。未测量应用性能。

## 历史输入和对照

按 [gVisor 说明](../../tests/gvisor/README.md#hosted-kernel-migration-baselines)逐套验证原始 ELF 的架构和 SHA-256，检查每项首次结果。压缩清单与原始记录逐例回读一致。以下是 12 月 12 日的历史记录，本批没有重跑全量。

| Hosted 历史运行 | 套件 | 总数 | 通过 | 失败 | 跳过 | 无结果 | 超时 | ABI 不适用 |
|---|---:|---:|---:|---:|---:|---:|---:|---:|
| HVF arm64 | 255 | 14,543 | 13,984 | 13 | 543 | 1 | 2 | 0 |
| WHPX amd64 | 260 | 14,606 | 13,907 | 128 | 527 | 39 | 1 | 4 |

同一个 arm64 eventfd_test 在 1 / 4 CPU Hosted 解释器上迁移前后逐项一致，均通过 8、跳过 3。原生 Linux 通过 9、跳过 2，额外一项 BigWriteFails 受上游内核版本条件影响。横向改写前的实验 Guest 另有 IllegalPread / IllegalPwrite 两项不符。此次没有向实验 Guest 增加任何文件语义分支。

P0、P1 尚未完成。后续继续按依赖类别拆分，先核对隐式导入与实际编译图，再集中处理 I/O 错误、平台资源和执行器。同步按对象独立审查。保持双端 Linux 行为以原生为准，完整应用快照、调用图、多核与产品性能验收仍待完成。
