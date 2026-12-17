# Guest 页表按范围撤销与共享 VFS 连续读取

[通用内核迁移](../roadmap/hosted-kernel-nostd-20261216.md) · 第 400 批 · 2026-12-17 · 代码 `82baf65d`

## 从用户程序到内核

[第 399 批](common-kernel-session-code-20261217.md)在 Windows Dev 运行 code-server 4.141.0 的 IPv4 流程时记录了 2,359,648 次 Guest 缺页。复查发现每个 vCPU 缓存了自己的进程页表，但一处映射变化就可能丢弃整棵树。另一路开销来自 ELF 读取。装载器按段给出最多 64 KiB 的窗口，VFS 逐页拆分后又在填充缓存时逐页请求设备。

- [Guest 公共执行层](../../guest/common/cpu.rs)沿用生产 Memory 的 [hardware_sync_ranges](../../crates/trames-memory/src/parallel/hardware.rs)。在原映射读作用域内、该 CPU 的用户根脱离硬件期间，按合并的地址区间撤销写发布令牌、页表项和物理页引用。各层只索引已安装的子节点，回收空分支。保留未变的翻译，读转写时持有旧页直至硬件完成本地更新。写时复制导致无法获取增量、历史过期、发布域替换时重建该根。两种 ISA 共享这条路径，原 Hosted JIT 的地址布局和运行入口未改。
- [ARM64](../../guest/aarch64/session/cpu.rs)多核继续在脱离时刷新本 CPU 用户 ASID。单核在编辑或销毁仍被缓存的根之前失效该 ASID。[amd64](../../guest/amd64/session/cpu.rs)继续在未启用 PCID 时切到启动 CR3。本次没有放宽映射更新前会合所有执行者的条件。
- [共享文件缓存](../../crates/trames-vfs/src/file_cache.rs)在同一个普通文件字节读作用域里合并调用者需要的连续冷页，遇到已有缓存条目、文件末尾或窗口边界停止。窗口仅暂存一次读取的结果，逐页保留并发填充、计费、回收和已有映射的优先权。短读只补齐缺少部分，意外提前结束不发布伪造的页尾。限流时保持原单页准入。[可执行文件](../../crates/trames-vfs/src/executable.rs)通过可续读接口保存已完成的前缀。64 KiB 是临时传输窗口，文件和进程规模仍由原有资源规则决定。
- 本批移除了 Guest 原来随整棵树一起释放的无地址索引页引用列表和不再使用的物理地址反查。没有增加第二套 Linux 实现，也没有切换产品默认内核。

## 正确性

[跨边界程序](../../tests/abi/guest/session_mappings.c)在 1 TiB 边界两侧建立 512 页，反复 32 轮保护中间两页、读回全部页面、解除映射和重新映射，再检查父子进程私有写时复制、共享写和原地址替换。原生 ARM64 Linux 和 amd64 Linux 均正常退出。表内均为 4 vCPU 单次运行，单位毫秒。计数来自用户态异常入口，包含权限升级等情况。

| 环境 | 第 399 批缺页 | 第 400 批缺页 | 用时变化 |
|---|---:|---:|---:|
| ARM64 HVF | 17,076 | 654 | 11.001 → 4.941 |
| ARM64 嵌套 KVM | 17,074 | 656 | 285.243 → 258.057 |
| amd64 KVM | 17,076 | 655 | 95.242 → 57.968 |
| amd64 WHPX | 17,076 | 655 | 39.205 → 25.479 |

HVF 单 vCPU 另通过相同程序，654 次缺页。HVF、amd64 KVM 和 WHPX 各通过 [七项 SMP 用例](../../tests/abi/guest/arm_session_smp.py)，逐项核对退出码 37 或 139、输出和轮转时的各 CPU 活动。临时远程启动脚本曾把预期非零退出标为失败，KVM 因此提前结束应用组。回收的原始结果经逐项解析，另在新盘补跑应用组。

macOS 和 Linux 的 VFS 定向测试分别通过 242 和 243 项，各忽略 2 项。两端初轮各有一项断言要求三次单页读取。解除限流后后两页合并，更新为同时检查两次实际操作、读取总字节恰好等于原文件长度、等待期间没有新增 IO、恢复后内容一致。两端复测恢复和取消用例均通过，已去重。双架构裸内核构建和指令检查通过。

## code-server 同盘对照

沿用完整应用包、精简 Debian 依赖、4 vCPU 和 3 GiB RAM。首轮安装、PTY 写文件及服务初始化在新内核完成，之后每次重启独立 VM，在同一持久卷轮换版本，最后验证关机恢复。WHPX 各三次，顺序 ABC、BCA、CAB。A 为第 399 批，B 单独替换页表，C 同时合并读盘。HVF 各四次，按 AC、CA、AC、CA 运行。各列独立取中位数，样本少，不能估计长尾。监控器和设备库沿用验证配置。

| 环境及版本 | IPv4 全程（秒） | Guest 缺页 | 抢占 |
|---|---:|---:|---:|
| WHPX A | 7.919 | 2,187,048 | 27,393 |
| WHPX B | 6.484 | 436,146 | 16,456 |
| WHPX C | 5.932 | 433,917 | 16,426 |
| HVF A | 2.330 | 2,085,481 | 9,780.5 |
| HVF C | 1.811 | 421,902 | 6,361.5 |

WHPX 的 A、B、C 三组耗时分别为 7.919 / 8.015 / 7.809，6.514 / 6.428 / 6.484，5.888 / 5.932 / 5.949 秒。A 到 C 中位数缩短 25.1%，缺页减少 80.2%。HVF 的耗时中位数缩短 22.3%。HVF 另用同一诊断盘执行 Node 版本命令，设备 READ_AT 从 25,519 次降至 3,499 次，OPEN 均为 8 次。amd64 KVM 上 Node 版本命令启动 CPU 的 KVM_RUN 计数，三个版本依次为 32,635、32,635、9,789。Guest 缺页、定时器抢占、设备请求和宿主进入 vCPU 的次数口径各不相同。

每次 IPv4 流程验证回环登录、健康检查、首页、20,168,531 字节工作台脚本与发行包逐字节一致、manifest、会话标记、退出登录和关服。最终重启检查 SQLite 完整性、95 个扩展、用户配置及 PTY 写入的文件。测量含进程和 VM 生命周期。没有运行浏览器、编辑器 WebSocket 或 Firefox，不能推断首屏时间、输入延迟、帧率和相对 Hosted 的收益。

## 运行边界和待查问题

- 首次 IPv4 验收单次用时为 HVF 2.105 秒、WHPX 6.133 秒、amd64 KVM 17.223 秒。三端最终版分别通过安装与 CLI、Node 版本、PTY 与文件监听、IPv4 服务、冷启动读回。单次安装有波动，例如 HVF 26.612 秒，上批 24.907 秒。没有确认安装性能改善。
- amd64 KVM 的额外同盘对照没有完整结束。A 在已初始化的卷上用时 25.075 秒。B 的 Node 版本检查通过，随后服务样本超过三分钟，四个 vCPU 均曾处于 KVM 休眠，后续仍观察到唤醒，设备读写计数连续多次采样未增加。限时中止了这个临时样本，没有取得最终的应用输出。C 在同一卷重启，16.957 秒完成登录、工作台校验、会话提交及正常停止。B 未计为通过，不能排除共用路径也有偶发停顿。ARM64 嵌套 KVM 只验证映射程序。
- 仍需保留卡住时的用户进程、等待队列、各 vCPU 空闲和定时器现场，区分等待外部事件、丢失唤醒和调度成本。当前 [执行器](../../guest/common/cpu.rs)用共享调度器的 250 微秒时间片设置定时器。没有调整该常量。还需分解剩余缺页，复查全根重建频率、迁移与首次触页。Guest 仍是实验入口。

## 复现

在 Runtime 根目录使用第 399 批相同的 Debian 依赖和发行包。A 为 `69aab95a`，C 为 `82baf65d`。B 使用 A 的库和 C 的 guest 目录。对照时传入相同架构、CPU 数及磁盘协议的内核。amd64 构建和应用脚本加 `--amd64`。只有 A 和 C 时移除 B 参数，HVF 对照另加 `--cycles 2`。

```sh
python3 -B tests/abi/guest/arm_session.py "$OUT" --cpus 4
python3 -B tests/abi/guest/session_mappings.py "$OUT/kernel" --monitor "$MONITOR"
python3 -B tests/abi/guest/arm_session_smp.py --kernel "$OUT/kernel" --monitor "$MONITOR"
python3 -B tests/abi/guest/session_code.py "$OUT/kernel" "$MONITOR" "$DEBIAN" "$PACKAGE" --timeout 600 --compare "$A" --compare "$B"
cargo test --locked -p trames-vfs --all-features --lib -- storage file_cache file_data executable mapped:: disk_read cgroup::io tmpfs
```

Windows 和远程 Linux 使用预打包的相同输入及本地结果解析。四核最终内核 SHA-256 如下。

| 架构 | SHA-256 |
|---|---|
| ARM64 | `e32ee6eddcd7b66d17a4affd431c9ea414f0acfae87b37793da95ac8e670b62a` |
| amd64 | `cdfe46920dc3a7879dd738b5925ec1b9ad1d7aa92cf29c0a96767f28e94ca4e1` |
