# 通用内核第二批 · futex 等待与硬件缺页

2026-12-13 · Runtime `f10a857f` · Windows Dev `f231303` · [总体计划](../roadmap/trames-kernel-tramix-20261213.md) · [前一批基线](common-kernel-20261213.md)

## 这一批改了什么

- [普通等待](../../crates/trames-kernel/src/futex.rs)在无标准库构建中处理 WAIT 和 WAIT_BITSET 的比较值、位掩码、时间格式和相对或绝对时限。生产 worker 与兼容性测试的冷路径共用 [wait_word](../../crates/trames-session/src/worker_syscalls.rs)。先按原有顺序验证地址和键，再读超时，最后在原 futex 队列锁内比较用户字和登记等待。访存、实际时钟、排队、信号重启与执行槽交还仍由现有 Runtime 提供。PI 和 waitv 保留原入口。
- [页访问契约](../../crates/trames-execution/src/memory.rs)可在两个裸机目标编译。Memory 继续导出同一类型。软件翻译与硬件缓存使用同一组读写执行位，写权限可按页状态收窄。新 [4 KiB 缺页入口](../../crates/trames-memory/src/parallel/hardware.rs)保留发生错误的字节地址。一次定位的 Frame 用于存储、页信息和可选写记录，先登记写记录再发布叶项。保留真实写入前的 COW 额度检查、现有映射读锁与页表失效机制。
- amd64 WHPX 及两种 KVM 接入该入口。HVF 沿用兼容导出接口。本次没有迁移整个地址空间、启动特权内核或改变 SIMD 保存策略。
- Windows 原先在一把导入表锁下执行 WHP 映射。现在按卷、文件号、页偏移或驱动分配的规范地址分到 32 把锁。每个分区内仍比较完整键，别名共用物理地址及借用状态，回收时还要核对旧对象指针。哈希冲突仍会串行。没有增加后台线程或普通访存屏障。

## 验证

从 Runtime 根目录运行。Linux 使用对应目标的 C 编译器和 sysroot。

```sh
python3 scripts/check-execution-boundaries.py --freestanding
cargo test --locked -p trames-kernel --lib --no-default-features
cargo test --locked -p trames-kernel --lib --no-default-features --features guest-amd64
cargo test --locked -p trames-memory -p trames-execution -p trames-kernel -p trames-x86_64 -p trames-aarch64 --lib
cargo test --locked -p trames-kernel --lib --features guest-amd64
cargo check --locked --target x86_64-unknown-linux-gnu -p trames-session -p trames-kvm --features guest-amd64
cargo check --locked --target aarch64-unknown-linux-musl -p trames-kvm
```

[计数对齐脚本的单元测试](../../tests/perf/test_whpx_scroll.py)通过 3 项。两个裸机库构建通过，无标准库子集的两组宿主测试各通过 5 项。默认配置的五个库合计通过 704 项，4 项忽略。amd64 用户 ABI 内核另通过 226 项。两个 Linux 目标交叉检查通过。iOS arm64 Core 编译通过，iPad 仓库在 macOS 上选测 45 项通过。未执行 KVM 真机、iPad 真机和完整发行验收。

Windows 主机以 `cargo test --locked -p trames-whpx --lib --target-dir runtime/target -- --test-threads=1` 通过 93 项、忽略 9 项。新增用例同时从 8 个线程导入同一页，核对 GPA 与借用唤醒，并验证相邻页的导入锁能独立取得。Dev Release 构建与安装通过，未更改 Stable。

## Windows Dev 实测

延续[原始探针及运行方法](common-kernel-20261213.md)。WHPX、既有 Alpine、Firefox 142、1280×888、DPR 2。沿用同一份 gettid ELF 和同一份离线滚动脚本，比较前一批 Dev `adb4cd7` 与本批。所有测量都使用 Hosted 内核。每次 Firefox 从独立临时配置启动，同一进程内执行两轮滚动。[本批原始数据及计数](common-kernel-waits-pages-20261213.json)保留页面可见性、图片请求、解码和回调序列。

### 未开启采样的结果

五次独立进程的 gettid 批次中位数分别为 7.04、6.51、6.51、7.81、6.63 µs。总中位数为 6.63 µs，45 个批次的 p95 为 13.22 µs。上版有呈现时分别为 7.25 与 11.84 µs。中位数降低而尾部升高，无法确认系统调用性能改善。开启详细计数后本版为 8.37 与 12.22 µs。

五次独立启动都完成 104 张图片请求和解码。首次滚动按实际经过时间计算 `img.decode()` 新增完成速率，包含请求与回调等待。后面三列均按首次 / 重复的顺序列出。

| 启动 | 首次解码张数 | 张/秒 | 首次 rAF Hz | 重复 rAF Hz | 间隔 p95 ms | 最长间隔 ms | 超过 500 ms 次数 |
|---|---:|---:|---:|---:|---:|---:|---:|
| 1 | 96 | 7.79 | 7.22 | 38.67 | 626 / 34 | 1,989 / 1,898 | 6 / 2 |
| 2 | 84 | 6.77 | 5.72 | 17.00 | 801 / 192 | 4,324 / 3,158 | 5 / 3 |
| 3 | 92 | 7.11 | 3.55 | 28.31 | 1,172 / 74 | 2,448 / 2,396 | 9 / 2 |
| 4 | 77 | 6.34 | 5.76 | 10.31 | 849 / 452 | 3,630 / 1,417 | 6 / 5 |
| 5 | 85 | 7.04 | 4.06 | 8.07 | 1,262 / 429 | 3,539 / 3,556 | 4 / 3 |

首次解码完成速率中位数为 7.04 张/秒。首次和重复滚动的回调频率中位数为 5.72 与 17.00 Hz，最长间隔 4,324 ms。上版只有一次未开启采样的有效回放，分别为 5.06 与 21.24 Hz。新版本完成了五次独立启动，旧版样本不足，且没有交错版本。页面回调与最终呈现的关系尚未测量，不能据此判断线上首页或宣布提速。


### 诊断轮次

两版各一次，开启 WHPX 计时。用[对齐工具](../../tests/perf/whpx-scroll.py)从单次启动的完整 JSONL 计算各阶段的累计差值。停止环境后保存原文件的最后写入时间。脚本以最后一次写入近似定位计数器的时间原点，假设测量期间宿主与 guest 的墙钟一致。复制时如果没有保留原时间戳，传入 Windows 上通过 `Path(profile).stat().st_mtime_ns` 取得的纳秒值。

```sh
python3 tests/perf/whpx-scroll.py scroll.json whpx.jsonl --last-write-ns "$original_mtime_ns"
```

阶段统计只含首尾都在滚动内的整段样本。上版用同一脚本从原始日志重算，首次比[旧报告](common-kernel-20261213.md)多含约一秒，不能混用两份统计。上版和本版原文件时间分别为 `1797106473079843200` 与 `1797107575638275100`。新增计数没有历史值，表中记为缺测。多个 vCPU 会重叠执行，页表锁等待和导出发生在缺页处理内部，导入映射又在导出内部。时间为各线程累计耗时，不能相加或直接换算成用户等待占比。

| 计数或累计耗时 | 上版首次 | 本版首次 | 上版重复 | 本版重复 |
|---|---:|---:|---:|---:|
| 实际覆盖秒数 | 11.001 | 11.008 | 11.017 | 11.015 |
| 整轮页面回调 Hz | 5.74 | 6.87 | 41.07 | 25.66 |
| 缺页处理次数 | 82,469 | 76,025 | 25,697 | 41,636 |
| 缺页处理 ms | 45,043 | 48,105 | 452 | 1,620 |
| 页表分块锁等待 ms | 缺测 | 22,144 | 缺测 | 135 |
| 4 KiB 页导出 ms | 缺测 | 25,616 | 缺测 | 1,343 |
| 导入表锁等待 ms | 缺测 | 1,090 | 缺测 | 8 |
| 导入映射次数 | 31,295 | 27,728 | 333 | 1,882 |
| 导入映射 ms | 7,406 | 23,688 | 258 | 1,187 |
| 完整交接 ms | 247 | 273 | 159 | 159 |
| 读取扩展状态 ms | 55 | 61 | 4 | 8 |

本版诊断轮首次滚动最长回调间隔 2.053 秒。覆盖这次停顿的相邻采样边界为 22.932–25.932 秒，期间有 7,626 次导入映射，累计 3,235 ms，页表锁等待累计 1,914 ms。区间含停顿前后的工作，只能说明时间重合。旧版没有独立的锁等待数据，不能声称拆锁消除了这些停顿。导入映射平均耗时从约 237 µs 升到 854 µs，可能包含更多并发 WHP 调用之间的等待。应单独对照导入并发度和分块锁持有时间。

下一批优先验证两个问题。一是能否把昂贵的后备页准备和宿主映射移出页表分块锁，在发布前复查页身份、权限、代际、已有叶项以及撤销状态，并安全回收竞争失败的候选页。二是能否按连续存储区间预先登记 GPA，保留逐页授权、别名、宿主借用和撤销语义。还需补最终呈现和输入延迟，判断这些等待对实际帧的影响。
