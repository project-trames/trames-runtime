# 通用内核首批抽取与 Windows Dev 基线

2026-12-13 · Runtime `9e7d5f2e` · [迁移方案](../roadmap/trames-kernel-tramix-20261213.md)

## 交付边界

首次将 `trames-kernel` 分成默认 Hosted 构建和关闭默认特性后的 `no_std + alloc` 子集。两者编译同一份任务号分配、getpid/gettid 选择、就绪任务 CPU 分配、周期与超限计时、futex 单次完成判定代码。两种用户 ABI 继续在原始系统调用号上完成过滤和跟踪，再进入规范化分派。worker 持有命名空间本地的进程与线程号，冷路径只翻译请求的号码。父进程和凭据仍按原规则刷新。

等待向量的获胜成员和结果仍由同一原子字段决定。队列锁、订阅、唤醒、时间来源和宿主线程留在原处。`hosted` 特性仍覆盖任务图、VFS、内存、信号与定时器执行。两个裸机目标目前产出 Rust 库，尚未引入特权入口、内核映像或内核 SIMD A/B 构建。

## 可复现检查

从 Runtime 根目录执行以下命令。独立解析两个目标的正常依赖和构建依赖，当前只允许 `trames-kernel` 与 `trames-execution`。常规依赖检查无需安装裸机标准库，附加 `--freestanding` 时会实际构建两份库。

```sh
rustup target add x86_64-unknown-none aarch64-unknown-none-softfloat
python3 scripts/check-execution-boundaries.py --freestanding
cargo test --locked -p trames-kernel --lib --no-default-features
cargo test --locked -p trames-kernel --lib --no-default-features --features guest-amd64
cargo test --locked -p trames-kernel --lib
cargo test --locked -p trames-kernel --lib --features guest-amd64
```

- 两个裸机目标构建通过。关闭默认特性后的两组宿主单元测试各通过 4 项。默认 Hosted 在 Apple Silicon 上分别通过 AArch64 用户 ABI 242 项、amd64 用户 ABI 225 项。
- iPad 主仓 `kernel-conformance` 选测 124 项通过，另有 1 项手工计时按设置忽略。其中 1 项因沙箱不允许回环端口绑定，单独在沙箱外复测通过。覆盖过滤、身份、非主线程 exec、调度与 futex 竞争。
- Linux amd64 GNU 的 Session 交叉检查、iOS arm64 的 Core 编译检查和 Windows 原生 Release 构建通过。未进行 iPad 真机或完整发行验收。

## Windows Dev 对照

原安装版 `c374f28` 配 Runtime `adb2d8f3`，更新版 `adb4cd7` 配 Runtime `9e7d5f2e`。同一 Windows WHPX 主机、已有 Alpine 环境，均为干净 Release 安装。两次都运行 Hosted。沿用原环境，更新安装时重启 Alpine。Stable 未参与。[原始批次与页面时间序列](common-kernel-20261213.json)保留版本、测试二进制散列、窗口尺寸和页面可见性。

在 guest 内运行[系统调用探针](../../tests/perf/kernel-entry.c)。编译命令中的 `-mavx` 仅用于本次已启用 AVX 的 amd64 环境，AArch64 或仅启用 SSE 的 amd64 应移除它。

```sh
cc -O2 -Wall -Wextra -Werror -pthread -mavx kernel-entry.c -o t
for i in 1 2 3 4 5; do ./t; done
```

每次启动先校验 fork、线程、非主线程 exec 和一次原始 gettid 前后的向量标记。两版二进制的 SHA-256 一致，全部校验通过。每进程预热一批，再测 9 批，每批 2,048 次。用整批时间减空循环时间后除以次数。表内 p95 按全部 45 个批次均值的最近秩计算，不能代表单次调用的尾延迟。

| 版本 | 五个进程的中位数（µs） | 中位数的中位数（µs） | 批次 p95（µs） |
|---|---|---:|---:|
| 原版 | 6.52、6.52、6.81、7.90、7.39 | 6.81 | 10.50 |
| 更新版，已恢复呈现 | 7.25、6.45、8.03、6.68、9.42 | 7.25 | 11.84 |
| 更新版，未启动呈现 | 6.77、6.71、6.42、6.39、6.53 | 6.53 | 10.62 |

同样有 WinUI 呈现进程时，更新版中位数高约 6.4%，批次 p95 高约 12.8%。本次先测原版再测更新版，进程间波动大，不能排除回退，也无法把差值归因到身份查询。无呈现进程的数据只用于说明运行条件，不能用来宣称加速。

### Firefox 离线滚动

先确认桌面 Dev 的 WinUI 已为 Alpine 启动 `--presenter`。在有图形会话的 Linux guest 中，从 Runtime 根目录运行 `python3 tests/perf/firefox-scroll.py`，保留[探针](../../tests/perf/firefox-scroll.py)和它加载的 [Marionette 辅助代码](../../tests/acceptance/release/guest.py)的相对位置。这次经 Dev CLI 将两份代码一起送入 guest。脚本使用临时配置启动 Firefox，在回环地址提供 112 张预生成的 640×360 PNG，根据滚动位置加载图片。按每秒 320 CSS 像素滚到 3,840，等待 1.2 秒后从顶部重复。两版均为 Firefox 142，视口 1,280×888，DPR 2，页面始终可见，各请求 104 张，最终全部解码成功。

| 版本与轮次 | 轮内累计解码数变化 | rAF 次/秒 | 回调间隔 p95（ms） | 最长（ms） | 超过 500 ms 次数 |
|---|---:|---:|---:|---:|---:|
| 原版首次 | 0 → 84 | 5.46 | 988 | 2,812 | 6 |
| 更新版首次 | 0 → 92 | 5.06 | 1,033 | 2,847 | 7 |
| 原版重复 | 93 → 104 | 21.90 | 52 | 3,865 | 4 |
| 更新版重复 | 104 → 104 | 21.24 | 169 | 1,463 | 4 |

首次滚动期间每秒完成的 `img.decode()` 分别是 6.96 和 7.63 张，包含按需请求和主线程兑现回调的时间。重复滚动时更新版已完成全部解码，仍出现 4 次超过半秒的停顿。两版各只有一次有效回放。rAF 只反映页面回调，未测最终呈现、输入延迟和线上首页，不用这两次回放判定 WHPX 或 Guest 内核的去留。

原版首次尝试在导航后读取结果超时，改用页面 DOM 属性返回。更新后仅用 CLI 启动 Alpine 时，两次均在 `WebDriver:NewSession` 等到 150 秒总期限，未进入测试页。恢复 Dev 托盘及呈现进程后，10.68 秒建立会话，11.24 秒完成导航。以上失败单列，不折算为零帧。后续需交错版本多次复测，补齐反向滚动、宿主呈现与等待时间关联。

### WHPX 诊断采样

在更新版启动已停止的 Alpine 前，仅给本次 Dev 启动进程传入 `TRAMES_WHPX_PROFILE`，指向已有目录下独立的 JSONL 文件。先运行短命令触发计数写入，随后运行上述两个探针。关闭采样后重启 Alpine，已核对 Dev 托盘和呈现进程。

开计数时五个进程的 gettid 中位数为 7.37、7.78、7.34、8.06、7.70 µs，总中位数 7.70 µs，批次 p95 为 9.29 µs。相对同版有呈现时的 7.25 µs 高约 6.2%，两组经历重启且没有交错，不能当成固定采样开销。Firefox 本轮首次和重复分别为 5.74、41.07 次回调/秒，首次滚动解码 100 张，最长回调间隔 3,214 ms。诊断样本单列，不能与未开启计数的结果混算。

[计数数据](common-kernel-20261213.json)的 `profiled.whpx` 保留同一进程的累计值，`windows` 是参与相减的两个零起始样本下标。以启动滚动脚本后首条样本（9.49 秒）近似对齐宿主命令起点，用页面的 `timeOrigin` 与两段 `start` 定位滚动。按约一秒的采样粒度，取两段内部各约 10 秒比较。整段包含命令间空闲、浏览器启动与退出，无法逐帧对齐。各项为调用计数或跨工作线程的累计毫秒，计时有嵌套、有并发，不能相加或换算成用户等待占比。

| WHPX 计数 | 首次 22.56–32.56 s | 重复 35.56–45.57 s | 整段 7.42–58.90 s |
|---|---:|---:|---:|
| vCPU 运行调用 `run` | 206,835 | 167,662 | 876,238 |
| 完整交接 `full_handoff` 次 / ms | 118,283 / 214 | 145,703 / 145 | 534,103 / 656 |
| 缺页处理 `admission` 次 / ms | 69,659 / 39,073 | 18,801 / 308 | 307,100 / 50,857 |
| 其中 `pf_slow` 次 / ms | 43,433 / 20,826 | 15,525 / 238 | 212,271 / 28,220 |
| 映射 `map` 次 / ms | 23,318 / 6,684 | 217 / 294 | 57,030 / 9,649 |
| 撤销 `unmap` 次 / ms | 3,269 / 724 | 107 / 128 | 49,875 / 8,982 |
| 共享页表检查 `shared_pages_examined` | 15,995 | 4,262 | 180,742 |
| 写映射刷新 `sync_write_refresh` | 2,200 | 0 | 36,475 |
| 写映射同步 `sync_write_time` ms | 3.13 | 1.65 | 19.57 |
| 读取扩展状态 `get_xsave` 次 / ms | 3,620 / 47.86 | 218 / 3.62 | 5,450 / 75.11 |

首次滚动的缺页耗时和映射次数明显增加，完整交接次数却更少。优先拆分页表分块锁等待、后备页准备、WHP 映射和跨 vCPU 暂停，并与呈现时间线核对。现有 `admission` 在取得分块锁前开始计时，`pf_slow` 在锁后才开始，二者差值也包括其他路径。写映射刷新只统计页表同步阶段，不能代表所有共享写提交。`get_xsave` 只覆盖这条宿主读取路径，不能推断未来 Guest 内核的 SIMD 开销。
