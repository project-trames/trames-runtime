# AArch64 Guest 大归档与 Firefox 动态装载

[通用内核计划](../roadmap/trames-kernel-tramix-20261213.md#guest-内核同步与互斥锁) · 2026-12-15

Runtime `bd7f077c`。M6 的单 vCPU ARM64 Guest 现在可以启动 Debian 原版 Firefox ESR 并加载 XPCOM，六次版本检查均以 0 退出。无头截图仍失败，尚无页面渲染或帧率数据。这里的 Linux 结果来自 Apple Silicon 上的 Lima 嵌套 KVM，不能推算 Windows WHPX 性能。

## 大归档与地址布局

- [启动器](../../tests/abi/guest/arm.c)和 [EL1 页表](../../guest/aarch64/memory/address/context.rs)将只读归档放在稀疏匿名页之后。36 位 IPA 的可用区间为 28 至 64 GiB。只授予实际镜像舍入到 2 MiB 的范围。完整 GiB 使用 L1 块，尾部使用共享 L2 表，EL0 不可访问，EL1 不可执行。模板和运行器互验布局。归档保持私有快照，在支持稀疏文件的文件系统上跳过空洞。
- [缺页索引](../../guest/aarch64/memory/address/frames.rs)以 512 字节扇区编号记录弱引用，完整地址使用 64 位。索引单独按归档长度预留，按访问占用物理页。早期方案在首次缺页时分配索引桶，Debian 的禁止抢占路径触发 0xbad9。现有实现保留分配器检查，缺页和写时复制均不分配堆对象。退出时回收所有地址空间并检查帧和缓存计数归零。
- 移除 16,384 项归档限制，挂载与归档 ID 分区覆盖整个 IPA 可容纳的扇区数。实际节点索引仍依赖 Guest 堆和连续分配空间。36 GiB 是地址窗口上界，未做同等大小的密集镜像压力测试。
- [ELF](../../crates/trames-execution/src/elf.rs)按 PT_LOAD 对齐和含 BSS 的内存范围将解释器放在应用上方的最高合法位置，避免固定居中切断库映射空间。主程序和文件映射目前仍共用 256 MiB 低地址区。对有效负载约 164 MiB 的 libxul.so，调整前加载失败，调整后能执行版本命令。
- [进程映像](../../guest/common/proc_tasks.rs)由线程组持有，随 fork 继承，成功 exec 时替换，最后一个线程退出时释放。内建和显式挂载的 procfs 均支持 self 和数字 PID 的 exe 链接。跟随链接使用已固定的文件对象，跨进程检查文件系统凭据。验证了截断、空路径、O_PATH、跟随与不跟随、失败回滚、重新执行、延迟卸载、僵尸及回收。

## Firefox 与未通过的场景

使用 Debian arm64 firefox-esr 153.5.1esr-1~deb13u1，deb SHA-256 为 `4854768634d337bb774b89d6b98792bc7b261b8b6c6550df01ceb6c6a024586b`。归档 360,960,000 字节。软浮点、SIMD、主动清空 Q 寄存器三种镜像的 [Firefox 检查](../../tests/abi/guest/arm_firefox.py)均验证完整输出 `Mozilla Firefox 153.5.1esr`。每次记录 1,148 次系统调用，4,184 至 4,193 次缺页，未支持调用 167、213 仍显示在报告中。原生 Linux 使用同版 Debian 加载器和依赖确认版本，另有用户命名空间权限提示。直接混用宿主加载器与 Debian 库曾异常退出。

在 HVF 里给 /tmp 接可写卷，运行 `--headless --screenshot /tmp/blank.png about:blank`。配置目录创建后退出，未得到截图。`--help` 也在打印帮助后异常退出。独立诊断镜像显示两者首次异常都在 libxul.so 文件偏移 0x3b563c4。调用 pthread_getattr_np 后返回 2，进入 MOZ_RELEASE_ASSERT(!res) 分支并向零地址写入。独立 glibc 探针在 Guest 中同样返回 2 且无法打开 /proc/self/maps，在原生 Linux 返回 0。下一步需要真实的 VMA 枚举与栈信息。另观察到 prctl、readahead、clone 的部分请求返回 ENOSYS。没有关闭 Firefox 沙箱或改写浏览器。

## 回归与复现

- 两个平台 trames-execution 单测各 39 项通过。六种 ARM 镜像通过布局检查。沿用[上批回归矩阵](common-kernel-guest-arm-static-exec-20261215.md#回归与复现)，两后端合计 120 次 Debian 目标启动，60 份控制台检查和 612 个负向样本通过。可写配置没有失败的启动作业，缺少持久状态或缓存的对照配置仍有预期失败。
- 每后端 53 组回归及 27 个静态 ELF 场景通过。procfs 大组初次调用旧探针，单独重编译后按每镜像 11 个场景复测，原生 Linux 对照 4 项。两个后端都从 4 GiB 加 2 MiB 和 36 GiB 稀疏归档末端执行了 BusyBox 与 musl，并通过 65,537 个节点的索引测试。
- 重建运行器、启动模板和探针。下列 `root` 为 Debian 基础树，`firefox` 为同时解出 Firefox、依赖库（含 libc6 与 zlib1g）及字体的 usr 合并目录，`alpine` 为 Alpine minirootfs。位置参数依次给出三种 arm.ram。仅在原生 ARM64 Linux 给 arm_procfs.py 添加 `--native`。

```sh
clang --target=aarch64-linux-gnu -Wall -Wextra -Werror -O2 -ffreestanding -fno-stack-protector -fpie -c tests/abi/guest/arm_procfs.c -o target/procfs256.o && "$(rustc --print target-libdir)/../bin/rust-lld" -flavor gnu -m aarch64elf -z max-page-size=4096 -pie --dynamic-linker /lib/ld-linux-aarch64.so.1 target/procfs256.o ../target/common193/root/usr/lib/aarch64-linux-gnu/libc.so.6 -o target/procfs256-probe
python3 -B tests/abi/guest/arm_procfs.py "$runner" "$root" target/procfs256-probe "$@"
python3 -B tests/abi/guest/arm_firefox.py "$runner" "$firefox" "$@"
python3 -B tests/abi/guest/arm_alpine.py --grants "$runner" "$alpine" "$@"
python3 -B tests/abi/guest/arm_fixed.py "$runner" "$root" target/fixed-probe "$@"
```
