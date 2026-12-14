# AArch64 Guest 固定地址 ELF、按需装载与原版 Node

[通用内核计划](../roadmap/trames-kernel-tramix-20261213.md#guest-内核同步与互斥锁) · 2026-12-15

Runtime `c0a90133`。M6 在 AArch64 Guest 运行 code-server 4.141.0 原包中的 `node --version`。HVF 和 Linux 嵌套 KVM 均输出 `v24.21.0`，退出状态为零。**JS 初始化仍失败，code-server 尚未启动。**

## 地址与装载

[EL1 页表](../../guest/aarch64/memory/address.rs)与[两端运行器](../../tests/abi/guest/arm.c)使用同一套新布局。运行器、启动模板和动态归档须配套重建。旧的小内存启动协议不再用于动态验收，静态镜像仍有自己的固定页和弹性帧测试。设备的物理地址与宿主事件处理保持不变。

| 动态镜像中的虚拟地址，单位 MiB，左闭右开 | 用途 |
| --- | --- |
| 0–4 | 启动内核、栈、信号跳板及启动数据 |
| 4–260 | 当前进程的 ELF、brk、文件和匿名映射，四个地址空间按需切换 |
| 272–400 | 实际授予 10 至 128 MiB 的只读归档，按 2 MiB 对齐 |
| 400–510 | 页表、映射元数据、子进程栈和内核分配器 |
| 512、640、672 起 | EL1 终端和通知端口、GIC 分发器和重分发器 |
| 896–1024 | 可选文件帧池 |
| 1024–2048、2048–3072 | 每个进程各 256 MiB 的私有页和可选 exec 暂存，EL1 用两个一级块直接访问 |

- [ELF 预检](../../guest/common/exec.rs)允许带解释器的固定地址 ET_EXEC 主程序。每个加载段都要落在应用窗口，仍拒绝互相覆盖及可写可执行段。解释器按应用末端和窗口中点选址，仍要求可重定位。
- 归档在整个启动期间只读。装载器把每页的来源和有效字节交给[现有缺页路径](../../guest/aarch64/memory/address/pages.rs)。首次访问才复制、补零及同步指令缓存，纯 BSS 可先映射共享零页。可写卷的暂存区会复用，提交时仍要完成私有复制。
- 每个地址空间用 128 位记录用过的二级目录项。fork、清理和文件引用遍历跳过从未使用的区域。取消映射后可以保留标记，直到下次清理。重用子进程前先清除旧记录和叶表，防止遗留映射。缺页和标记更新都在单 vCPU Guest 内完成。
- 动态运行器通过匿名映射预留空间，实际物理使用量随访问变化。扩大窗口仍增加了地址预留、页表和元数据上限。此处未改变产品默认后端，未验证 WHPX、Firefox、移动端或多 vCPU 动态应用。

## 实测

[Node 探针](../../tests/abi/guest/arm_node.py)只提取发行包的 `lib/node`，沿用[上一批](common-kernel-guest-arm-tmpfile-20261215.md)的二进制和七个 Debian 运行库，归档为 128,327,680 字节。每种镜像跑一次。下表从首次进入 vCPU 前计到终止退出，包含执行期间的缺页和中断，不含归档构造、宿主读取及 VM 创建。不同后端的调度和嵌套开销差异很大，不能用这些单次采样选择 SIMD 策略。

| Node 版本查询 | 纯整数 | SIMD | SIMD 寄存器破坏检查 |
| --- | ---: | ---: | ---: |
| HVF | 4.31 ms | 3.79 ms | 3.74 ms |
| 嵌套 KVM | 226.62 ms | 300.73 ms | 311.90 ms |

六次均记录 228 次系统调用、1,426 次页故障、零 ENOSYS 和零持久卷请求。相同二进制在最初整段复制的 KVM 整数镜像上单次为 3.17 秒。此值仅记录开发阶段的现象。

扩大地址空间后，Debian 连续执行 260 次程序的 HVF 整数镜像出现回退。将全表处理和按已用目录项处理两种版本在同机交错运行，前者为 43.779、44.157、44.021 ms，后者为 23.286、24.897、25.766 ms。中位数下降约 43%。上一批整数镜像单次为 26.259 ms。两种新版本的该场景都记录 28,765 次页故障，高于上一批的 17,517 次。嵌套 KVM 整数镜像在其他回归结束后单独测得 601.35 ms，并发跑验收时为 1,032.76 ms。

## 下一步

`node -p "process.arch+' '+(6*7)"` 在两端均报告 V8 的 `SegmentedTable::InitializeTable (subspace allocation)` 内存不足。开发时记录到最后的匿名私有预留为 `mmap(NULL, 268496896, PROT_NONE, MAP_PRIVATE|MAP_ANONYMOUS|MAP_NORESERVE, -1, 0)`，返回 ENOMEM。单笔已比整个窗口多 60 KiB。原生 Linux 上该申请成功，随后还申请了 256 MiB。Guest 另记录到 io_uring_setup（425）返回 ENOSYS，本批未引入模拟成功或绕开检查的分支。

同一 Node 在原生 ARM64 Linux 上完成表达式、定时器和异步 stat。用 `fs.readFileSync('/proc/self/status', 'utf8')` 和 `/proc/self/maps` 在一个独立进程内采样，启动阶段 VmSize 为 1,075,768 KiB、VmRSS 为 73,064 KiB、7 个线程。异步 stat 回调中分别为 1,174,584 KiB、74,092 KiB、11 个线程。后续需把地址区间预留、实际页表分配和物理页额度分开，验证局部 mprotect、固定覆盖、取消映射、fork 与 exec 后的回收，再复测 JS 和事件循环。

## 验证与复现

- [固定地址探针](../../tests/abi/guest/arm_fixed.c)通过原生 Linux 的缺页场景。HVF 与嵌套 KVM 各运行三种镜像，每种验证 fork 前后首次访问、BSS、丢弃后还原，以及旧设备地址的普通映射。另验证 EL1 地址无法作为输出缓冲区或固定映射，低于窗口和侵入归档的两种 ELF 都在进入 EL0 前失败。每端合计 12 次。归档另测略大于 10 MiB、128 MiB 上限、虚报长度及三种非法镜像长度。
- 原有动态回归每端 1,923 次通过，不含新增用例。sysinfo 探针先预热输出缓冲区，避免将第一次复制到 BSS 的缺页计为子进程泄漏，退出前后仍要求父进程占用完全相等。另测 D-Bus、终端、Alpine、管道、存储唤醒、静态多核、抢占、向量破坏检测与每端八次双核恢复。六种 AArch64 内核通过指令检查，栈保护页前最少余 24,664 字节，常量区最少余 5,912 字节。
- Debian systemd 每端三次服务检查通过。五组服务覆盖有终端和无终端，每端完成 30 次主动关机和 30 次重新挂卷读回。独立常驻 PID 1 仍由五秒看门狗结束，窗口内只记录到 bpf（280）返回 ENOSYS。

沿用[运行器和探针工具链](common-kernel-guest-arm-keys-20261215.md#复现)重建当前版本。下列命令在 Runtime 目录运行，`root` 为含所需库的 ARM64 Debian 目录，`package` 为 code-server 4.141.0 Linux arm64 压缩包。原生 ARM64 Linux 可给两个 Python 脚本加 `--native`。最后一行是单独复现未通过项的命令。

```sh
a=target/aarch64-unknown-none-softfloat/release
b=target/aarch64-unknown-none/release
set -- "$a/arm.ram" "$b/arm.ram" "$b/clobber/arm.ram"
clang --target=aarch64-linux-gnu -Wall -Wextra -Werror -O2 -ffreestanding -fno-stack-protector -fno-pie -c tests/abi/guest/arm_fixed.c -o target/fixed.o
"$(rustc --print target-libdir)/../bin/rust-lld" -flavor gnu -m aarch64elf -z max-page-size=4096 --image-base=0x400000 --dynamic-linker /lib/ld-linux-aarch64.so.1 target/fixed.o "$root/usr/lib/aarch64-linux-gnu/libc.so.6" -o target/fixed-probe
python3 -B tests/abi/guest/arm_fixed.py "$runner" "$root" target/fixed-probe "$@"
python3 -B tests/abi/guest/arm_node.py "$package" "$root" "$runner" "$@"
python3 -B tests/abi/guest/arm_node.py --case javascript "$package" "$root" "$runner" "$a/arm.ram"
```
