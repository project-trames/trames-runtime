# AArch64 Guest 动态地址空间与同机终端

[通用内核计划](../roadmap/trames-kernel-tramix-20261213.md#guest-内核同步与互斥锁) · 2026-12-15

Runtime `71973f10`，接续[共享文件页与 Firefox 交互](common-kernel-guest-arm-interactive-20261215.md)。M6 的单 vCPU AArch64 Guest 已移除 16 个进程地址空间的硬上限。Apple HVF 上三种镜像都完成了同机 Firefox、code-server 和集成终端的闭环。Linux 嵌套 KVM 的工作台仍有明显卡顿。这里测的是无头 Firefox 和本地回环网络，未测 Windows WHPX、桌面呈现或真实站点。

## 资源所有权

- [进程组](../../guest/aarch64/schedule/family/groups.rs)和[间隔定时器](../../guest/aarch64/interval.rs)按需扩展，退出可复用。时钟中断把到期信号暂存在定时器条目内，释放表借用再投递。进程 ID、任务槽、地址空间和硬件标签各自有生命周期。
- [地址空间目录](../../guest/aarch64/memory/address/spaces.rs)保留引导地址空间。创建新进程时先在[物理页池](../../guest/aarch64/memory/address/frames.rs)预留记录，再发布任务。准备队列或文件上下文失败时自动撤销。每个记录含四级根表所需的四页、低地址叶表、稀疏区域状态和低地址元数据。子进程分配顺序从物理段高端向下，普通页从低端向上，二者共用位图。回收时清空已触及的块并释放文件、页表和 COW 引用。曾分给普通页的区域在解释为元数据前清零。
- [地址空间标签](../../guest/aarch64/memory/address/context.rs)为引导保留 ASID 0，在 255 个用户标签上记录当前属主。换属主、退出回收、替换旧镜像以及 fork 收紧父页权限时执行相应失效。vfork 子进程借用父地址空间，执行新镜像前退出只归还自己的预留。打开的 [proc maps](../../guest/aarch64/memory/address/pages/maps.rs) 校验地址空间是否仍存在及其创建序号，避免从复用的槽位读到别的进程。
- 可写 ELF 的[装载器](../../guest/common/exec/stage.rs)逐页保留未发布的私有页。等待跨块 I/O 时保留页和复制进度，成功后把所有权交给页表，取消时自动归还。提交前检查栈和对应页表容量。移除了 4 GiB 的旧暂存地址区预留，实际节约的驻留内存没有测量。启动记录 `0x11f0a0` 现在用 0 或 1 标记可写卷，须配套更新[运行器](../../tests/abi/guest/arm.c)与引导镜像。
- 当前每份非引导记录按 64 页取整，共 21 组，即 5.25 MiB 的连续 Guest 物理地址。保留容量从可用内存扣除。大量小进程仍有元数据开销，物理碎片可能提前造成 ENOMEM。单进程稀疏私有页已可使用整个页池，仍受虚拟地址布局、VMA 表、内核堆、进程配额和总授权约束。未实现完整 Linux OOM 选择、PID 回绕和多 vCPU 动态进程调度。

## 同机工作台

[同机脚本](../../tests/abi/guest/arm_workstation.py)在同一 Guest 启动 Debian Firefox ESR 153.5.1、code-server 4.141.0 和 dash。通过 Marionette 操作编辑器。时间从发起工作台访问起算，单位为秒。WebDriver 会话建立另计。

| 环境 | 会话建立 | 工作台 | 保存 | 终端 | 监听到文件 | shell 退出 |
| --- | ---: | ---: | ---: | ---: | ---: | ---: |
| HVF 软浮点 | 1.928 | 4.247 | 7.579 | 9.832 | 10.573 | 10.918 |
| HVF SIMD | 2.097 | 4.074 | 7.058 | 9.497 | 10.233 | 10.581 |
| HVF SIMD 覆盖 | 2.153 | 4.152 | 7.218 | 9.514 | 10.239 | 10.581 |

三组均执行算术命令，监听到新文件，退出 shell，并在冷启动后读回 `seeddraft` 和值为 42 的结果文件。两份 SQLite 校验通过，扩展缓存 95 项。每次退出均有一次强制清理套接字的警告，且中继已排空。仍记录 ENOSYS 60、165、167、213、425。另一次软浮点版完成终端和冷启动校验后出现额外的 ENOSYS 283（membarrier），严格验收失败。上表为后续逐版复测，检查条件不变。没有据此选定 SIMD 策略。

以下工作台诊断和图片性能采样基于 `40c9a9dc`，任务数未达到 ASID 复用边界。嵌套 KVM 软浮点版在 62.982 秒保存，76 秒总预算耗尽时正在向命令面板输入终端命令。单独运行 SIMD 诊断，将总观察时间改为 280 秒，各步骤等待条件不变。120.210 秒保存，143.371 秒命令面板关闭，随后在等待工作区信任提示时超时。能看到终端面板和 xterm 输入框，未证实 shell 可用。诊断记录到 agent host 通道 1 秒超时后重试成功，以及外部扩展域名解析失败。在 Linux 内将测试进程限定到 CPU 2，SIMD 版 44.668 秒保存，仍在等待信任提示时触及 76 秒期限。各一次采样，无法分离绑核与运行波动的影响。

键盘往返耗时包含 WebDriver、浏览器事件和页面处理。SIMD 诊断中输入 `File: Save` 的 20 个按下和抬起事件，HVF 一次耗时 0.229 秒，嵌套 KVM 一次耗时 48.641 秒。嵌套 KVM 在约 125 秒时进程 CPU 使用约 100%，累计 Guest 时间 116.15 秒，RSS 约 1.88 GiB，无交换。前一次采样 Linux 可用内存约 5 GiB。仍需拆分嵌套翻译、调度和用户态热路径。这些数据不能推断原生 KVM 或 WHPX 的性能。

## 验收

- [进程与线程组](../../tests/abi/guest/arm_family.c)两轮各保留 270 个子进程，同时写入相同的低地址全局变量和 256 GiB 处的稀疏页。跨调度读回各自的值与计时器，确认父进程未变。Guest 将 threads-max 设为 271，下一次 fork 返回 EAGAIN。回收全部进程后重复。两套线程规模 288 和 1,024，每端三版合计 72 项。默认规模另跑原生 ARM64 Linux 11 项。Alpine 的[进程测试](../../tests/abi/guest/arm_process.S)同时保留 31 个子进程，再次创建后验证 EL0 不能读取物理直映区。
- [内存测试](../../tests/abi/guest/arm_maps.c)逐页写入 512 MiB，超过原来 496 MiB 的单进程稀疏页额度。fork 后分散写入，父进程逐页验证，MADV_DONTNEED 后检查零页。另验证在子进程退出、槽位复用和回收期间读取原先打开的 maps。原生 Linux 对照 12 项。两端各 57 项。
- [可写 ELF](../../tests/abi/guest/arm_memfd.c)用管道同时放行 32 个子进程，从密封的 memfd 执行新程序，核对 CLOEXEC、保留的文件描述符和封印，再由父进程执行。磁盘冷读和替换失败沿用原有启动测试。
- 两端各 53 套回归、24 次管理器启动、27 个静态 ELF。六种 ARM 镜像布局、静态双 vCPU 抢占与破坏向量寄存器的负例通过。共 120 次 Debian 目标启动、60 份控制台、612 项负向检查，沿用既有预期失败清单。嵌套 KVM 并行运行工作台和管理器时，工作台和三组控制台触发超时。串行重跑受影响的管理器组合全部通过。工作台结果单独列出。
- 独立 Firefox 图片页在两端三版均通过可信键鼠、104 张滚动图片、112 张批量图片和退出检查。两轮滚动 requestAnimationFrame 平均频率 59.91 至 60.07 Hz。批量解码 HVF 为 108 至 113 ms，嵌套 KVM 为 164 至 175 ms。该指标只反映回调和本地图片处理，不能用来估算桌面显示帧率。

## 标签直接交接与资源耗尽

HVF 首个独立压力探针按出生顺序等待子进程，两轮均为 2,262 个。改用线程组程序、按任意次序等待后，`40c9a9dc` 偶发 EL1 写权限异常。五次三版复跑中两次失败，EL1 在 rseq 恢复时向 `0x103ff508` 写回，第二轮分别切换 1,530 或 2,040 次后出错，恰逢第 6 或第 8 次标签回绕。旧根仍在使用时执行 TLBI，存在重新填入旧翻译的窗口。

`71973f10` 在同标签直接换属主时先切回 ASID 0 引导根，再失效并安装新根。三版各跑 24 次，每次两轮，共 144 轮。每轮 2,265 个子进程同时存活，下一次 fork 返回 ENOMEM，全部回收后容量一致。两端均复跑进程、线程组、procfs、间隔定时器，HVF 复跑工作台。未涉及同标签交接的测试复用前一提交结果。嵌套 Linux 的内存小于整份授权，大页可能将稀疏记录实际提交到宿主内存，未在该环境跑耗尽探针。

## 复现

从 Runtime 根目录按[上一批环境](common-kernel-guest-arm-interactive-20261215.md#回归与复现)准备输入和启动器，重新构建镜像。将三版镜像依次传作位置参数。线程压力版在编译 arm_family.c 时额外加 `-DWORKERS=1024`。仅在原生 ARM64 Linux 为默认规模 arm_family.py、arm_maps.py 和 arm_memfd.py 加 `--native`。工作台默认运行保留验收时限，`--diagnostic` 只用于定位。

```sh
linker="$(rustc --print target-libdir)/../bin/rust-lld"
for probe in family maps memfd; do
    clang --target=aarch64-linux-gnu -Wall -Wextra -Werror -O2 -ffreestanding \
        -fno-stack-protector -fpie -c "tests/abi/guest/arm_$probe.c" -o "target/$probe.o"
    "$linker" -flavor gnu -m aarch64elf -z max-page-size=4096 -pie \
        --dynamic-linker /lib/ld-linux-aarch64.so.1 "target/$probe.o" \
        "$root/usr/lib/aarch64-linux-gnu/libc.so.6" -o "target/$probe-probe"
done
clang --target=aarch64-linux-gnu -c tests/abi/guest/arm_process.S -o target/process.o
"$linker" -flavor gnu -m aarch64elf -z max-page-size=4096 -pie \
    --dynamic-linker /lib/ld-musl-aarch64.so.1 target/process.o -o target/process-probe
python3 -B tests/abi/guest/arm_family.py "$runner" "$root" target/family-probe "$@"
# 仅在有足够内存的宿主中运行 Guest 耗尽测试
python3 -B tests/abi/guest/arm_family.py --pressure-only "$runner" "$root" target/family-probe "$@"
python3 -B tests/abi/guest/arm_maps.py "$runner" "$root" target/maps-probe "$@"
python3 -B tests/abi/guest/arm_memfd.py --grants "$runner" "$root" target/memfd-probe "$@"
python3 -B tests/abi/guest/arm_process.py "$runner" "$alpine" target/process-probe "$@"
python3 -B tests/abi/guest/arm_workstation.py "$package" "$manifest" "$node_root" \
    "$root" "$runner" "$init" "$firefox" "$fonts" "$@"
```
