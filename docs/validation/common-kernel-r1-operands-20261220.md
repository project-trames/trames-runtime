# R1 第五批 · 按执行能力持有软件操作数

2026-12-20 · [执行计划](../roadmap/common-kernel-native-execution-20261220.md)目标 5 部分接管。父版本 `658daea40050f64bbf26e4645dfc46f12b398848`，本文和正式验证代码同提交。进入本批时 iPad `0f460e32`、Mac `bcbcf0e`、Android `9561f79`、Windows `48d526a`、Linux `322df66` 的 `feat/kernelv2` 均引用父提交。保持 Hosted 默认。

## 原生语义和执行状态

同一 mm 的用户看到相同映射、权限、COW 和共享写。物理后备没有授予指令执行、直接写或免检查资格的含义。硬件执行线程读取一个标量，不需要构造解释器操作数表。JIT 的物理直通窗口仍需要软件访问处理未编译块和受控退路。

- [登记和克隆](../../crates/trames-memory/src/parallel.rs)先进入映射撤销域，再按访问能力领取软件行。复用时核对登记代和当前代，任一不符清掉旧行。解释器和 JIT 保留自己的行、原生别名、写入登记和读租约。访问结束先退休写权限，释放借用，再归还可复用的表，最后注销访问者。硬件执行不领取、不填充、不归还该表。
- [内存准入](../../crates/trames-memory/src/parallel/hardware.rs)保留实际物理后备选择。原生硬件使用 `enable_hardware`，[JIT](../../crates/trames-jit-v2/src/lib.rs) 和它的 fastmem 用例改用 `enable_fastmem`。切换时释放旧授权。没有改变用户高地址、软件窗口布局或后备页共享方式。
- 删除 `View` 必有的 `translations`、`mmu_cache`、`raw_writes`、`read_leases` 和解释器作用域字段、`Table` 和 `take_tlb`。行及其所有权按 [Operands](../../crates/trames-memory/src/parallel/translation.rs) 一起管理。把别名和行命中从硬件目录移至 [operands.rs](../../crates/trames-memory/src/parallel/operands.rs)。原生函数和解释器仍共享授权、原子性和写入可见性。
- [公共访问](../../crates/trames-memory/src/parallel/access.rs)沿用一份页身份、权限、缺页、字节所有权与写入决策。物理映射上的固定宽度操作复用已检查的分片访问。跨页写入第二页无权限时，前两个字节保持原值。硬件用户页直访、异常修复、消除分片检查归 R2–R3。

**反证与回收**　父版本创建、克隆、读写和释放两个硬件访问者后，软件表池新增两张表。新测试在原实现报 2 对 0。现在普通物理后备和 COW 两种均为 0，并核对活跃访问者无表。相同的物理后备下，JIT 仍能取回自己的空表。首次实现混淆了后备与执行准入，并且在并发 discard 时过早放开了已读的匿名对象。保留原有未验证 COW 和旧访问范围的反例。匿名读在本次访问范围内固定对应 Frame，元数据借用按实际对象保留。更新映射或停放时释放，已确认撤销后不会沿用旧页。原碰撞测试覆盖确实有表的 JIT，纯硬件单独验证停放时最后引用消失。

Apple AArch64 的 `layout_receipt` 实测每个 `View` 从 784 降至 392 字节，Frame 仍为 184，Snapshot 仍为 912。软件路径的描述符占 24 字节，另持有 400 字节的冷数据和原行存储。物理硬件路径去掉了此前每个访问者必备的 64 行表及其附属数组。对象尺寸不能折算为整机 RSS 或浏览器收益。

## Hosted ARM64 KVM

父提交独立构建，在 4 KiB 页面 Linux 的 SMCCC 和 MMIO 两种方式均复现两项失败。

1. [异常分类](../../crates/trames-kvm/src/aarch64/engine.rs)曾在识别异常类别前解释 ISS 低 6 位。未定义指令陷入会拿上次的 FAR 误报越界。现在只有低特权级的取指和数据中止解释访存状态，其余交回原分类入口。保留原生调用的指令、profile 与授权校验及量子截止时间。枚举 64×64 组类别和低位，额外覆盖写入及缓存维护。HVF 在 C 入口已经按类别分流。
2. 17,000 页的检查把 33 个块映射排除在外，只看见 104 个单页。保留 17,000 页、两个同址独立 mm、三轮往返和检查次数不增长的约束。改为逐页检查有效读权限、物理地址和映射粒度，比较根身份与精确覆盖量。

[单步集成测试](../../crates/trames-kvm/tests/hardware.rs)在 MMIO 下还出现过一次不符合预期的返回。固定 Linux CPU 0，每种传输同时启动四组，各组 200 次。原断言失败 349/1600，含首条 84、第二条 238、SVC 27。前两类均返回 Yield，PC 在原指令，SVC 原断言未打印类型。2 ms 量子允许在指令退休前耗尽。仅在 Yield 且整个可见现场等于原值时重入，同现有 syscall 测试的 3 秒总限时。仍须出现原定调试信号、准确 PC、寄存器、SVC 和下一任务隔离。相同压力复验 1600/1600 通过。生产量子和重试规则未改。

## 行为对照

[session_parity.py](../../tests/abi/guest/session_parity.py)与 [session_pairs.py](../../tests/abi/guest/session_pairs.py)复用同一份线程配置和 rights 探针。Linux ARM64 原生进程、Hosted 解释器、Hosted 原生 JIT、Hosted HVF、Guest HVF 各 8/8。原生在本机 Lima Linux 7.0.0-44-generic 运行，限定 CPU 0–3。Guest 4 核，Hosted 的 Runtime 配置为 4 CPU。原生的信号退出由子进程状态核对，Trames 比较返回码。JIT 的 [Session 测试](../../crates/trames-session/tests/preemption.rs)用原生编译启用的执行器，仅对照退出码。同机原生性能基线待补。覆盖线程创建、让出、futex、零页竞争、权限撤销、取消映射、迁核、定时等待、Unix 权限传递与最后关闭。

| 输入 | 原生结果 / Trames 退出码 | ELF SHA-256 |
|---|---|---|
| threads | 37 | `c0f0f5635df8069f2bd4f020f0b69cd915d24cc891ba00134e0bac1e0d92a5f8` |
| zero | 37 | `8d38b09afb4eb9d3ee519ef4fa568d014b0681a580e456ae871fcbd4934c3549` |
| readonly | SIGSEGV / 139 | `744390c693f8e0d6a18f9dec5494b39d9b1a8d419a5d6d0aabc4a6d800126eea` |
| none | SIGSEGV / 139 | `fcce593f6f9f0904391a4cd0baa5cd1af3b567e1c2a37e040b9116fd8fd0bce3` |
| unmap | SIGSEGV / 139 | `8fae88016b2331913122cfe234104152a749db53d233ae84fefedee09e12bacf` |
| rotate | 37 | `e90a66aa41112e8e91aeb171c9af54283a3cf7d9711fd64ec7e86f5be1ef31e7` |
| timeout | 37 | `b4c523ae61ddfc8dabb685d54edb1049113ec76b60031296afb3364754b7d5f2` |
| rights | 0 | `ea1764958b0b48b9e12e788f82bd9cb6c1d636085e7be67a096526ca3c915ed8` |

在 Runtime 下构建固定输入，复制同一目录到各测试端或通过共享目录读取。原生入口直接执行生成的可信静态 Linux 程序。使用 `rust-lld` 和支持 Linux 目标的 clang。解释器用 iPad 工程的 `trames-run`，macOS 用带 Hypervisor 权限的 `trames-mac-run` 和独立临时目录，均为 dev 构建。解释器最初传入了 Mac CLI 的网络禁用值，程序未开始执行，改用对应的 `off`。macOS 首次构建验证目录缺少命令补全和版本文件，补齐产品提交中的原文件后通过。

```sh
python3 -B tests/abi/guest/session_parity.py build "$cases"
taskset -c 0-3 python3 -B tests/abi/guest/session_parity.py native "$cases"
python3 -B tests/abi/guest/session_parity.py interpreter "$cases" --runner "$interp"
python3 -B tests/abi/guest/session_parity.py hvf "$cases" --runner "$mac" --rootfs "$alpine"
TRAMES_SESSION_CASES="$cases" cargo test --release --locked --offline -p trames-session --test preemption -- native::session_linux_inputs --ignored --exact --nocapture
python3 -B tests/abi/guest/arm_session_smp.py --kernel "$arm" --monitor "$monitor" --rootfs "$alpine"
```

## 构建与回归

本机 Apple M6，12 核，24 GiB，macOS 27.0.1，低电量模式关闭。Rust 1.101.0-nightly (4ebd25825 2026-10-15)，Runtime Cargo.lock SHA-256 `baa42c14416e4dbe0e1bc8203bbf7d308ec277efc3c98443213c24327744de91`。沿用 [R0](common-kernel-r0-mounts-20261220.md) 的硬件入口。Guest 使用 `arm_session.py --product --cpus 4 --memory-mib 4096`，amd64 加 `--amd64`，正式 release，无探针。工作负载由对应测试按原参数打包，短例使用自身的 RAM 配额。

| 产物 | SHA-256 |
|---|---|
| AArch64，检查 3,676,723 条指令，无 hypercall | `15db50558c65d205a29014388309a15b47458dd797588d035935b9bee75490a1` |
| amd64，检查 4,061,077 条指令，无 Linux 调用 | `6f524b765c822dbc870dece44198d05be2e9a675e9282bb44af9fb35048f1335` |
| HVF 监视器 | `6d65d79ddea7903013f00ff217c9a32de3757908249592198549e410fe2caba4` |
| Alpine ARM64 | `eaba4c90ec1fa3b6a62e35bcd1d1746921e07d7c6fea8346371fff2cab50165e` |
| Hosted 解释器 CLI | `0066a2c0c7e0a82cbad5439861b3321b71c7459f6961d19c01e341182ddcf7a5` |
| Hosted HVF CLI | `419dde91927afa31ffdd9fbf9bf8c45eb02057cd4871d9bd01dd1445c8f929af` |
| Hosted HVF 库测试 | `9da30380086acd05d2d67bf296ece191ffd9dedb28857ffd84633196261d0863` |

- Runtime 的 `trames-memory --all-features --lib` 516 通过、6 忽略，另运行布局用例通过。全目标检查通过。解释器 111 通过。iPad 工程 `cargo test --locked --offline -p trames-core --test kernel-conformance` 664 通过、7 忽略。早期沙箱不允许本地套接字的 20 项曾单独通过，最终版在允许回环的环境下整体通过。
- Hosted Linux ARM64 `trames-jit-v2 --features native-aarch64 --lib -- --include-ignored` release 60 通过，含 512 MiB 直通、代码失效和 fork 压力。Hosted Linux ARM64 `trames-kvm` release 异常分类新用例通过，`TRAMES_KVM_TRANSPORT=smccc` 和 `mmio` 的 `--lib --test hardware --no-fail-fast -- --ignored --test-threads=1` 各 28+8 通过。Hosted `trames-hvf --lib` 含忽略项 66 通过。
- Apple Hosted、Linux x86_64 KVM 与 Session、amd64 no_std 检查均通过。执行边界脚本和宿主执行检查通过，1,225 个文件无可移植代码的 std 引用。未重建 WHPX 整包。
- Guest HVF 的上表 8 项、entropy、Alpine pipeline 和 [session_mappings.py](../../tests/abi/guest/session_mappings.py) 默认、executable、pressure、fork-pressure、cow、cow-tasks、proc-retire 共 17 项通过。amd64 在 KVM 和 WHPX 各回放 7 个线程配置、rights 和这 7 个映射场景，均 15/15。使用原测试生成器、本批监视器和原结果校验函数，分别检查预期状态、输出、CPU 和 COW 结果。远端临时目录已清理。

## 软件访问成本

用 [memory-pairs.py](../../tests/perf/memory-pairs.py) 交替运行两个 release 构建的原 `memory-hot-bench b2`。父程序 SHA-256 `e507830eda0bbf0b7fd3590b8e5ddac0945344f7d8faa481917313d28eee9755`，本批 `a2a303fdfe8a81f28ebc9b6327a5451bef3b12dadb8cf5ec1a043e82f8ec3dbf`。按基准原设计强制关掉该页的 CPU 别名，检查资格、操作数、八个计数器的校验和与程序内部断言。每对由两个独立进程组成。每次只读执行 N 个操作，另两种模式都执行 2N 个。单位为计时区间墙钟 ns/操作，先算每对差。右栏为改后较慢对数。自比运行两次父版本，未绑定核心。

```sh
cargo build --release --locked --offline -p trames-memory --features bench-internals --example memory-hot-bench
python3 -B tests/perf/memory-pairs.py --before "$old" --after "$new" --csv "$result" --iterations 5000000 --pairs 80
```

| 序列 | 对数 | 前后中位 | 前后 p95 | 前后最大 | 成对中位差 | 较慢 |
|---|---:|---:|---:|---:|---:|---:|
| self-long guarded | 40 | 4.7591 / 4.7284 | 4.9063 / 4.9326 | 5.2706 / 5.0294 | -0.0246 | 16 |
| self-long exclusive | 40 | 4.6440 / 4.6199 | 4.8000 / 4.7608 | 4.8192 / 4.8349 | -0.0017 | 20 |
| self-long readonly | 40 | 1.7806 / 1.8010 | 1.8691 / 1.8702 | 2.0135 / 1.8852 | +0.0020 | 21 |
| confirm guarded | 80 | 4.7922 / 4.7843 | 4.8774 / 4.8661 | 4.9837 / 4.9019 | -0.0047 | 36 |
| confirm exclusive | 80 | 4.6546 / 4.6290 | 4.8450 / 4.7105 | 7.6791 / 4.8884 | -0.0303 | 28 |
| confirm readonly | 80 | 1.7897 / 1.7475 | 1.8820 / 1.8132 | 2.0230 / 1.8758 | -0.0529 | 14 |
| self-b2 guarded | 24 | 4.7418 / 4.7289 | 4.8904 / 4.9396 | 5.2649 / 4.9634 | -0.0182 | 9 |
| self-b2 exclusive | 24 | 4.6637 / 4.6484 | 4.8557 / 4.8218 | 5.0461 / 5.0943 | +0.0040 | 12 |
| self-b2 readonly | 24 | 1.8012 / 1.7637 | 1.9828 / 1.9620 | 2.0236 / 2.2306 | -0.0050 | 11 |
| confirm-short guarded | 60 | 4.7272 / 4.7395 | 4.8725 / 4.8699 | 4.9935 / 5.0129 | +0.0337 | 34 |
| confirm-short exclusive | 60 | 4.6317 / 4.5881 | 4.8494 / 4.8561 | 4.9645 / 4.9228 | -0.0358 | 24 |
| confirm-short readonly | 60 | 1.7699 / 1.7800 | 1.9727 / 1.9680 | 2.0236 / 1.9883 | -0.0550 | 23 |

[全部配对原始值](common-kernel-r1-operands-b2-20261220.csv)含未选用的开发试验。test1–4、self-b2、pass-b2 和 confirm-short 用 120 万次，其余 500 万。test1 将整个表描述符放到 Box 后只读变慢，test2–4 尝试内联、冷数据和借用划分。pass-b2 和 long-b2 的受保护访问分别增加 0.105 和 0.111 ns/操作。随后 small 缩小热字段，compact 额外拆分写入造成独占写退化，已撤回。read、admit、ready、scalar、dispatch 比较读片段、资格、行命中条件和分派边界。aliases-b2 为最终结构探索轮。保留常用写入路径，把受保护的别名退路与原始数据命中分开。confirm 和 confirm-short 为独立确认轮。受保护访问的成对中位差在长短两组方向不同，先前的稳定回退未再现。保留首次启动较慢的样本。该实验不覆盖有别名时的完整收益，也不能推出 JIT 或整机加速。

## HVF Guest 同输入

父版 AArch64 SHA-256 `d45a282cf9ee9ceb5d9e2830f6efb53d6549a17cfdefe88c2c7f88d55308d444`。线程、迁核和 rights 输入见上，pipeline 输入 `869e515a0ee4d1a78a34a27f5c6d9c96cda64adef7775b1160c48f1b98b72d44`。使用 `session_pairs.py --before "$old" --after "$new" --monitor "$monitor" --rootfs "$alpine" --csv "$output" --pairs 90 --case threads --case rotate --case rights --case pipeline`，先以同一父版运行 30 对。每对交换启动顺序，未绑核。记录监视器报告的每次完整工作负载墙钟毫秒。共 960 次独立启动，失败 0。[逐对数据](common-kernel-r1-operands-hvf-20261220.csv)。

| 用例 | 对数 | 前后中位 | 前后 p95 | 前后 p99 | 前后最大 | 差值中位 | 差值 p95 |
|---|---:|---:|---:|---:|---:|---:|---:|
| threads 自比 | 30 | 10.5005 / 10.522 | 11.125 / 10.777 | 11.137 / 10.849 | 11.137 / 10.849 | -0.0240 | +0.3050 |
| threads  | 90 | 10.456 / 10.3335 | 10.755 / 10.629 | 11.058 / 10.846 | 11.058 / 10.846 | -0.0935 | +0.2530 |
| rotate 自比 | 30 | 23.158 / 23.977 | 28.986 / 27.809 | 29.957 / 28.525 | 29.957 / 28.525 | +0.0425 | +4.9580 |
| rotate  | 90 | 23.664 / 23.4245 | 28.674 / 28.532 | 29.404 / 31.615 | 29.404 / 31.615 | -0.0025 | +6.8760 |
| rights 自比 | 30 | 4.422 / 4.4165 | 4.637 / 4.591 | 4.64 / 4.673 | 4.64 / 4.673 | -0.0100 | +0.1740 |
| rights  | 90 | 4.4645 / 4.4435 | 4.631 / 4.551 | 4.784 / 4.813 | 4.784 / 4.813 | -0.0180 | +0.1350 |
| pipeline 自比 | 30 | 28.6475 / 28.718 | 29.47 / 29.284 | 31.251 / 29.505 | 31.251 / 29.505 | +0.0210 | +0.7500 |
| pipeline  | 90 | 29.179 / 28.8765 | 30.014 / 29.453 | 30.241 / 31.444 | 30.241 / 31.444 | -0.2885 | +0.7130 |

threads 有 28/90 对变慢。rotate 有 45/90 对变慢，先后顺序分组的差值中位分别 +0.556 和 −0.497 ms。rights 和 pipeline 为 38/90 和 26/90。后者按顺序分组为 +0.034 和 −0.650 ms。四项 p95 均未变差，rotate、rights 和 pipeline 最大值仍有增长，不能保证尾部改善。保留极值，在 R2 和 R4 结合切根、抢占与等待时间线复查。未独立归因 K、U、idle、宿主抢占和硬件服务，全部计时只代表端到端窗口。未用上述数值推断 Firefox、原生差距或产品放行。

## 剩余调用者

本批删除了物理硬件的操作数表及其热访问依赖。公共 worker 仍经 `run_scheduled_memory_pause` 传递 `Option<Box<View>>`，Guest 的时钟只关心允许续跑与截止时间，WHPX 仍需实际的映射会合。下一项在 R1 拆开这些能力和软件预算，保留真实检查点、取消、精确步进和有限额度。再沿原测试验证真实后端和最后调用者。R2 核实 `Active`、映射代际、远端撤销、amd64 内核别名回收和每次交接是否仍生成快照。R3 承接当前 mm 的受控硬件直访。R1 阶段复验和 R6–R7 仍欠浏览器真实负载、跨端核时与完整兼容性。
