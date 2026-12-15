# 全内核显式导入与资源等待迁移

[通用内核计划](../roadmap/trames-kernel-tramix-20261213.md#guest-内核同步与互斥锁) · 2026-12-16

实现提交 `ae8d55fb`，基于 `9e95e14a`。继续执行[原地移植计划](../roadmap/hosted-kernel-nostd-20261216.md)的 P0、P1。本批处理全内核导入、资源错误和等待的依赖，未改系统调用规则、产品启动方式或 CPU 后端。

## 横向改动

| 范围 | 共享代码和两端适配 | 保留的边界 |
|---|---|---|
| [内核依赖检查](../../tests/abi/kernel-std/README.md) | 11 个库一律关闭隐式 std 预导入。用 core、alloc 和 [shared 的 prelude](../../crates/trames-shared/src/lib.rs) 提供集合、字符串、分配和格式化 | memory、net、vfs、linux、session 仍显式链接 std。elf 仍依赖 Hosted 的 memory。生产裸构建按依赖图和实际链接判断 |
| [资源错误](../../crates/trames-shared/src/io.rs) | 全库改写错误类型、结果和模块导入。Hosted 直接重导出标准库类型，保留 ABI、错误来源和类型转换。裸目标在原始 Linux 编号、分类和带所有权的具体错误间区分，保留内部等待对象 | 原始错误号不会被分类覆盖。没有为 Guest 提供虚构的宿主线程 errno，原生平台读写仍保留 std 的流接口。裸目标错误的显示文本未做本地化 |
| [订阅、取消和重试](../../crates/trames-shared/src/readiness.rs) | 复用原 ResourceWait、ResourcePending 和 IoSubscription，进度饱和累加，保留等待对象与截止时间，订阅释放时从原队列注销。Hosted 保留原 Mutex 和具体队列引用。裸目标由部署传入监听队列的锁，取消句柄通过接口引用原队列 | 原生 fd、事件驱动器和动态绑定留在 Hosted。队列管理可能分配内存，未直接套用自旋锁。尚未接入完整 Guest 调度器 |
| [裸链接测试](../../tests/abi/kernel-link/src/main.rs) | 直接引用 trames-kernel 的共享资源错误和等待类型，验证普通 EAGAIN、超时等待对象身份、进度溢出和截止时间 | 计时输入由测试提供，单元测试使用的宿主锁不参与生产裸链接 |

没有维护第二套 Guest syscall 策略，也没有删除尚待迁移的旧 Guest 文件对象。后续在权威对象双端接入时一并清理。

## 依赖复查

扫描 1,033 个源文件。改写工具在 148 个文件中处理 I/O 路径及原先隐式调用的宿主宏。原先 369 处显式 io 模块、Error、ErrorKind、Result 相关引用，改写后仅在适配模块里有四处标准库引用。显式标出 62 处打印和 22 处线程局部宏。总计仍有 2,441 处显式 std 引用，含平台条件和测试。余量中同步 931、执行 616、平台 669、流 I/O 93、哈希 13、捕获展开 27，另有上述宏及两个适配模块各四处。间接清单标记了 75 处 last_os_error 候选，不能把这些调用随资源类型一起搬到 Guest。

检查器拒绝隐式 std 预导入、遗漏的已支持路径与未显式标注的宿主宏。扫描器不解析别名或展开宏。计数不代表生产调用频次或移植完成度。

[构建归属工具](../../tests/abi/kernel-std/scope.py)将审计结果与单次 cargo check 的库、测试依赖文件对应。先标记语法上要求测试配置的项目，再按所在文件归类。两次分析保留全部 2,441 条原始记录。库文件里的引用可能位于未启用的条件分支，仍需逐类核实。构建之外的文件含其他配置和测试，不能直接删掉。

| 构建 | 明确测试项目 | 仅测试编译的文件 | 库文件候选 | 本构建之外 | 库文件候选中涉及同步 |
|---|---:|---:|---:|---:|---:|
| Linux x86_64，amd64 ABI | 1,479 | 116 | 763 | 83 | 561 |
| macOS arm64，默认 ABI | 1,479 | 116 | 760 | 86 | 562 |

## 验证

- macOS 和 Linux arm64 各通过 ELF 16、execution 40、Hosted kernel 484、禁用 kernel 默认特性的 219、session 44。shared 分别通过 44 / 45，memory 415 / 418，各忽略 5。单独关闭 shared 默认特性后通过 6 项。Linux 对照 0 至 4095 的所有错误号，Guest 分类与 Linux 上标准库的分类一致。此处只验证资源错误分类。
- 两端 amd64 ABI 定向测试分别通过 Linux 调用层 506 / 506、网络 111 / 112、VFS 833 / 833。默认 ABI 调用层均通过 495。每个调用层选择忽略 1 项，VFS 各忽略 2 项。两端 guest-amd64 session 编译通过。macOS 解释器一致性定向测试通过 423，忽略 2。
- iOS arm64、Android arm64、Windows x64 的 shared、memory、elf 交叉检查通过。Mac 初次直接交叉检查缺少目标 C 工具与 SDK。用 WSL2 的 Linux 头文件、Clang 和项目固定版 Rust 复核了 x86_64 Linux 的 11 个库及测试。Windows Dev 用项目原生构建环境检查 amd64 的 kernel、net、session 和测试，修正 interfaces.rs 的 Unix 专用导入后复查通过。这两项检查未运行 x86_64 测试二进制。
- 两个裸目标分别检查依赖图、编译和链接。AArch64 与 x86_64 链接探针检查 107,975 和 122,264 条指令，只有测试退出调用 Linux。AArch64 探针执行通过。六个 ARM 镜像布局、三个环测试镜像、amd64 普通与 SSE 睡眠镜像通过构建与指令检查。amd64 裸镜像未执行。
- Hosted HVF 映射撤销、ARM KVM 硬件 8 项和映射撤销均通过。Guest HVF 与 KVM 各通过 36 次事件场景和 33 次专用异步 I/O 场景。工具 6 项单测、Clippy、工程边界、格式和差异检查通过。

未重跑全量 gVisor、WHPX 硬件和应用性能验收。下一步依据构建归属整类移植流接口与外部资源。同步依赖按对象审查等待条件、所有权和临界区。
