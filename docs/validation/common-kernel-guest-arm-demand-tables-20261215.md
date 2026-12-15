# AArch64 Guest 按需多级页表与 Firefox 线程耗尽

[通用内核计划](../roadmap/trames-kernel-tramix-20261213.md#guest-内核同步与互斥锁) · 2026-12-15

Runtime `9c022fa4`。M6 单 vCPU AArch64 Guest。原版 Debian Firefox ESR 153.5.1 在内存统计调整前的镜像已生成可验证的页面，**最终版连续截图 0/6，未通过**。动态执行目前最多 128 个任务，本批定位了线程创建失败与浏览器主动崩溃的三个现场。

## 地址空间和回收

- [地址放置](../../guest/aarch64/memory/address/sparse.rs)保留 256 MiB 的低地址 ELF/堆区和 4 至 12 GiB 的兼容映射区。大映射优先在 64 GiB 至 2⁴⁸ 字节之间从高向低查找。主栈起始 128 KiB，最大 8 MiB，保留 1 MiB 的增长保护间隔。12 至 64 GiB 保留给 EL1 私有页、暂存、授权和归档，固定映射和区间编辑都不能穿越。TCR 仍为 48 位虚拟地址和 36 位物理地址。
- [硬件页表](../../guest/aarch64/memory/address/sparse/tables.rs)保留每个地址空间的根及低端 L1，按需分配缺失的 L1、L2、L3。先检查整条路径和私有数据页的预算，确认权限、文件长度和提供方数据就绪，从下往上初始化再发布。EL1 接收所有层级的翻译缺页。稀疏区的权限和文件区间不需要预建硬件页表。
- 遍历跳过不存在的子树，包含持有物理页的 PROT_NONE 表项。fork 独立建表并保护写时复制页。解除映射、固定替换、丢弃、文件截断和地址空间销毁都会回收空表。先断开父链接，按 ASID 刷新缓存后再复用页。每批 32 页仅控制栈上暂存量，回收可以跨多批。
- 原来每个地址空间预留 16 MiB 末级表的空间已还给物理池。每个地址空间 496 MiB 的稀疏预算覆盖页表与私有页。进程状态报告 VmPTE，系统内存信息分列 PageTables、AnonPages 和 Cached。16 个地址空间、每个空间 65,536 个权限区间、文件缓存和物理授权仍有边界。可大范围预留不代表可写满全部地址。
- [内核堆](../../guest/common/arena.rs)的 64 KiB 专用块耗尽后，满足对齐要求的请求继续尝试伙伴分配器。释放按实际来源归还。管道测试现在会超过旧的 32 个块，一直分配到真实 ENOMEM，再验证释放复用和只有一个可用 fd 时的 EMFILE 回滚。

## Firefox

在 Apple HVF 上用启用 SIMD 的镜像、可写 128 MiB 临时卷和本地 HTML 运行 [arm_render.py](../../tests/abi/guest/arm_render.py)。每次独立启动，再由另一个虚拟机读回 PNG。校验 CRC、解压、尺寸、标题像素及 CSS、Canvas、JavaScript 采样点。成功样本均为 960 × 540，46,762 字节，SHA-256 为 `9944a2ff05a39ca7a01c4b78adfa523f48c47b650313a73a010958bf0117aab1`。

修正 PageTables 统计前的六次独立运行有四次通过像素校验，另外两次超时。最终版六次均超时，每轮有 3 至 6 条子进程 SIGSEGV 警告。两组运行时的机器负载和调度顺序也存在差异，不能据此把变化归因于内存统计。

基于最终源码的独立诊断镜像第一次耗尽任务槽时有 128 个活跃任务，11 个可运行。累计拒绝 25 次，进程 133 创建线程失败并触发崩溃。此时父进程退出码为零，PNG 逐字节正确，启动器仍报告 CHILD_FAULT 133 11。验收脚本 `227c1337` 因而增加了对子进程致命信号的检查。回放该日志验证了渲染和读回两个入口都会拒绝这个样本。严格检查启用后独立补测一次，仍然超时。

独立诊断镜像在 [Queue::reserve](../../guest/common/queue.rs) 无空槽时记录活跃数、可运行数和拒绝次数。三轮首次拒绝均为 128 个活跃任务，可运行数分别为 18、20、31，整轮拒绝 20、7、7 次。即使成功落盘，也可能有线程创建失败。另有 SandboxBroker 报 EAGAIN。未关闭浏览器沙箱，未修改浏览器二进制。

按本次归档的 libxul.so 起点 0x4519200 和可执行段地址差 0x10000 还原三次故障。日志中的地址和偏移只适用于该构建。

| 归档偏移 | ELF 虚拟地址 | 断言字符串偏移 | 错误 |
| --- | --- | --- | --- |
| 0x81d09c4 | 0x3cc77c4 | 0x4206ea | PR_CreateThread failed |
| 0x8a946cc | 0x458b4cc | 0x78f80 | 创建 image I/O thread 失败 |
| 0x805ad50 | 0x3b51b50 | 0x3c2732 | 创建 TaskController 线程池线程失败 |

三处都先写入崩溃原因，清零 x8，再执行 `str x9, [x8]`，下一条调用 abort。后两个现场同时记录到了任务耗尽。其他超时和早期出现的父进程异常仍需独立复查。后续要解开任务容量与单个 u128 的绑定，让调度、文件订阅、线程组、futex、信号、退出回收和资源限制使用同一套可增长的任务索引。尚无 WHPX、真实网站或交互帧率结果。

## 验证

六种内核布局通过。Apple HVF 与 Lima Linux 嵌套 KVM 各运行软浮点、SIMD 和主动覆盖向量寄存器三种动态镜像。两端各 54 个映射场景，原生 ARM64 Linux 对照 11 项。2 TiB 预留和 mprotect 不增加 VmPTE。跨 2 MiB、1 GiB、512 GiB 边界访问八处，增加 3 页 L1、5 页 L2、7 页 L3，共 60 KiB。另两轮各新增和回收 130 页，检查相邻映射、权限恢复、fork 隔离、丢弃和卸载后的计数。原生测试使用 MAP_NORESERVE，避免把 2 TiB 可写承诺计入 Linux 的提交预算。

每端分配器单测 6 项、回归 53 组、静态 ELF 27 项、管理器启动 24 次。高地址文件缓存矩阵从 1 TiB 起测，和常规矩阵在两端合计 852 项。Debian 两端合计 120 次目标启动、60 份控制台、612 项负向检查。首次发现页表计入匿名内存和管道断言仍依赖旧容量，修正后两端复测内存统计、映射、procfs、管道和存储等待。HVF 首轮有一次存储等待失败，KVM 有一次状态目录启动看门狗超时，复测均通过。复用未受统计调整影响的其余结果。浏览器版本和帮助在三种镜像上均通过，截图独立统计。

## 复现

在 Runtime 根目录按[可写卷](common-kernel-guest-arm-store-20261214.md#复现)重编本批 arm.c，复用[稀疏文件映射](common-kernel-guest-arm-sparse-files-20261215.md#验证与复现)的目录和镜像参数。仅在原生 ARM64 Linux 为 arm_maps.py 添加 --native。

```sh
clang --target=aarch64-linux-gnu -Wall -Wextra -Werror -O2 -ffreestanding -fno-stack-protector -fpie -c tests/abi/guest/arm_maps.c -o target/maps260.o && "$(rustc --print target-libdir)/../bin/rust-lld" -flavor gnu -m aarch64elf -z max-page-size=4096 -pie --dynamic-linker /lib/ld-linux-aarch64.so.1 target/maps260.o "$root"/usr/lib/aarch64-linux-gnu/libc.so.6 -o target/maps260-probe
clang --target=aarch64-linux-gnu -Wall -Wextra -Werror -DHIGH_MAPPINGS -O2 -ffreestanding -fno-stack-protector -fpie -c tests/abi/guest/arm_cache.c -o target/cache260.o && "$(rustc --print target-libdir)/../bin/rust-lld" -flavor gnu -m aarch64elf -z max-page-size=4096 -pie --dynamic-linker /lib/ld-linux-aarch64.so.1 target/cache260.o "$root"/usr/lib/aarch64-linux-gnu/libc.so.6 -o target/cache260-probe
python3 -B tests/abi/guest/arm_maps.py "$runner" "$root" target/maps260-probe "$@"
python3 -B tests/abi/guest/arm_cache.py "$runner" "$root" target/cache260-probe "$@"
python3 -B tests/abi/guest/arm_firefox.py "$runner" "$firefox" "$@"
python3 -B tests/abi/guest/arm_render.py "$runner" "$firefox" "$fonts" "$root" target/screens "$@"
```
