# 硬件地址空间切换 · R2u

2026-12-20 · [分步计划](../roadmap/common-kernel-native-execution-20261220.md#实现顺序与提交边界)第 1 步 · 目标 5、7、8 部分完成。基线 Runtime `8fdf1474`，五端依次为 iPad `3649c71d`、macOS `d58d5fd`、Android `ab2416f`、Windows `90bf721`、Linux `9b5e881`。本记录与实现一起提交到 `feat/kernelv2`，macOS 和 Windows 需同时采用引用这次 Runtime 的适配器提交。

## 先让旧入口不可用

在独立归档中做两次反向编译，保存诊断后撤掉临时改动。第一次对 View、Snapshot、构造、提交和硬件导出入口加本地弃用标记，让上游库继续产出元数据，实际硬件入口拒绝使用。Guest 按真实 `session_boot`、`-Cpanic=abort`、4 核配置直接检查两个 main。Hosted 按各自的 lib 目标检查。第二次在内存库用 `cfg(any())` 隐去两个类型、构造和提交方法，让编译在首层依赖处失败。表中数字是编译器诊断条数，包含签名和重复使用。

| 目标 | 最外层调用诊断 | 内存库缺失能力 |
|---|---:|---:|
| ARM64 Guest | 24 | 40 |
| amd64 Guest | 25 | 40 |
| Hosted ARM64 HVF | 22 | 42 |
| Hosted ARM64 KVM | 23 | 42 |
| Hosted amd64 KVM | 34 | 42 |
| Hosted amd64 WHPX | 30 | 42 |

ARM KVM 调用方在本地 Linux ARM 构建，amd64 KVM 用 musl。Guest 的上游还有 Session 46 条、Engine 3 条。Hosted 还要追到 trames-aarch64 与 trames-x86_64 中的页面授权与写入发布，不能只依赖清单列出的包。首层包括 `hardware_writes.rs` 的 View 和原 Memory 的提交、匿名页、报告及访问入口。未向正式源码加入临时开关。

按正式 Session 选包和特性、KVM 双目标及 HVF/WHPX 独立清单分别跑 `cargo tree --locked -e features`。六份图都包含 trames-memory，未选 trames-interpreter 或 trames-jit-v2，但仍可在内存库构造冻结对象。三个仓库的 `--check-native-mm` 通过，严格 `--native-mm-clean` 仍分别失败。新增 0，删除 `Snapshot.execution_state` 一处，Runtime 230、HVF 25、WHPX 34。守卫也拒绝在 Snapshot 回填 mm、指令失效代、原身份或修改许可，在平行匿名页和 Users 回填准入门。

## 执行域及修改许可

原 [Memory](../../crates/trames-memory/src/lib.rs) 持有稳定的 [Mm](../../crates/trames-memory/src/mm.rs)，负责原身份、指令失效代、映射许可和唯一执行域。代码版本回绕使用的身份仍独立。CLONE_VM 在原对象同一次独占访问中查找和初始化，已有执行域可由活动用户复用。fork 创建独立域。成功 exec 只在安装时替换，仍共享旧 mm 的其他进程继续使用旧域。首次软件准入遇到在用的服务访问时继续延迟，保留待发布写入。

- 删除 Snapshot 的执行域、原身份和指令失效代、匿名冻结对象和 Users 的许可字段、View 原执行域查询及无条件 setter。Guest Active、两套 KVM、HVF、WHPX 和 JIT 直接查询 mm，COW、映射编辑、匿名页准入与根替换使用同一个门。收集硬件写入也回到原对象。
- 活动 View 过渡期直接持有一个 mm 强引用，先退还访存借用、再释放引用、最后通知空闲。每个活动 View 多一个指针和一次引用取得与释放。没有每次普通访存的额外同步。外部保留的快照无法使执行域续命。真实驻留的 CPU 和设备继续遵守原物理固定与撤销协议。
- 换后端必须先等所有代的用户返回，沿用原硬件准入错误。收集旧域写入并成功发布后才初始化和安装。写回失败保留未提交的后缀，初始化失败保留原域。测试覆盖旧快照独立存活、活动用户跨 Memory 最后引用、共享失效代、fork 隔离、首次软件准入和替换失败。两项旧测试先装默认后端再用同类型覆盖，改为首次安装即传入延迟确认条件，原撤销断言保留。
- 上轮 [macOS CI](https://github.com/project-trames/trames-runtime/actions/runs/50641963052) 的测试预期过期。`d0718967` 已让共享匿名页使用版本化写入。成功安装后跟踪一个块，干净时无发布。补实际 PTE.D 置位、收集一次、失效代推进、再收集为空和撤销后清零。分配失败仍不得登记写入者。

## 验证

- macOS 内存库默认特性 512 通过、6 忽略，含上述两项测试夹具修正后复测整个编辑组 15 项。解释器及原生函数撤销 2 项。用 `tests/abi/check-task-conformance.py` 验证 `exec_changes_the_mm`、`failed_exec_preserves`、`valid_clone_and_both_exec`。amd64 页表库 23 项。边界脚本通过，kernel-std 17 项。受影响包严格 Clippy 通过。
- Linux ARM 内存库全特性 549 通过、6 忽略。JIT 原生撤销 1 项，代码共享、失效和释放 5 项。Hosted ARM KVM 27 项硬件和 1 项撤销。macOS Hosted HVF 11 项。Linux amd64 KVM 用本机 musl 交叉工具构建，剥离符号后在开发机运行 10 项硬件、2 项撤销与写入重置。Windows Dev 原生 Hosted WHPX 14 项。远端测试文件已清理。
- 双 ABI 使用 `tests/abi/guest/arm_session.py` 的正式 build，单核和四核无内核探针，另编四核 write_probe。HVF、KVM、WHPX 每端 8 + 9 + 30 项，合计 141 通过。正式组为 `session_handoff` 的 256 轮、512 共享页和地址复用、只读、撤销、PROT_NONE、COW。诊断组含相同交接、mm、writes、mappings、rights、returns、6 组并发撤销、5 组 VMA 和 5 组移动。撤销与移动为 64 轮，信号用例 1 轮。写入探针各标记 532 次，候选数 HVF 12,423、KVM 与 WHPX 各 38,095。计数差距说明仍须移除正常交接中的多余工作。

| 构建 | ELF SHA-256 |
|---|---|
| ARM64 1 核 | `a8bc4fb5a64b4921bf6bd890db73860131bf7896172c3e88187059eda86bcdf8` |
| ARM64 4 核 | `f2492ba7e7c34e0a02abcd8aaa19112cb73e7b313649e8e5c7f68c45d0d1b117` |
| ARM64 4 核诊断 | `2eddfbf81929c1982daf372c0fc0ab13419b73066ef197bc573ceb013c139d12` |
| amd64 1 核 | `1c48b65a36e465fa20c1ff96cce65a2965d9a76381af622460e0808bb52300b1` |
| amd64 4 核 | `0a24a9b3ed2e465491e9a843989d396acf8f307fdc9f91d7ea40bb19fa1e71df` |
| amd64 4 核诊断 | `951fa622def157370b34e3eedbd88c3acaefa8a616b06b7889fff0d81649360f` |

四核无探针各一次，依次为同 mm、另有 512 个共享页、fork、跨核，每次完成 512 次交接。HVF 为 1884、1705、2392、1085 ns/次，KVM 为 13563、12938、15615、9105，WHPX 为 2422、2480、3842、708。仅留可回放样本，未做同机交错配对，不据此判断提速、WHPX 回退解除或 Firefox 体验。

## 剩余责任

Work 和 Cpu 仍经 View 取得 mm。Guest 缺页仍从冻结匿名和文件页导出，`Level.children` 仍保留物理引用。下一步落实分段 PFN 目录和硬件页表的所有权，验证最后访问、跨核撤销、未授权洞、非连续别名、失败回滚和回收。之后按消费者族移除 View，最后关掉旧构造与提交。保留写入追踪，禁止把 R2u 当成无快照构建或阶段放行。
