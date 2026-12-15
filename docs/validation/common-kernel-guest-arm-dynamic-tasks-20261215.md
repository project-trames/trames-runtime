# AArch64 Guest 动态任务容量与 Firefox 渲染对照

[通用内核计划](../roadmap/trames-kernel-tramix-20261213.md#guest-内核同步与互斥锁) · 2026-12-15

Runtime `afadf37e`。上一批[最终版连续六次渲染超时](common-kernel-guest-arm-demand-tables-20261215.md#firefox)，诊断镜像确认 128 个活跃任务时创建线程失败。本批同一路径在 Apple HVF 上连续六次通过。另加两端三种镜像各一次、每端六对交替对照，共 36 次独立渲染，全部通过。没有更改浏览器、关闭沙箱或放宽子进程故障检查。

## 任务和等待

- AArch64 单 vCPU 动态镜像将[任务存储](../../guest/aarch64/schedule/slots.rs)拆为引导区和按需分配的块。每块 16 条，已有寄存器帧地址保持稳定。关本地中断，在调度队列锁外准备空间，成功后才发布任务。可运行环在回绕状态下也能扩容。退出后复用索引，保留高水位容量直到实例销毁。
- 寄存器、TLS、SIMD、挂起调用、文件等待、定时器、进程和 pidfd 状态随任务扩容。线程组、停止集合与文件订阅使用稀疏位图。文件表用引用计数，私有文件表和工作目录分别跟随所有者。子进程退出记录与活跃槽分离，等待回收时仍保留状态。
- [futex 等待队列](../../crates/trames-kernel/src/futex/queue/bounded.rs)在固定用户字和持锁前准备常驻空间。保留按位筛选、顺序和取消语义。唤醒按 16 条分批，继续处理到调用者的上限或队列耗尽。未增加宿主锁和服务线程。
- `kernel.threads-max` 支持 1 至 1,073,741,823。默认值按本镜像物理授权的八分之一、每任务名义 16 KiB 估算。这是初始策略，实际创建仍受内存、PID、cgroup pids 和真实 UID 的 RLIMIT_NPROC 约束。对 UID 0、SYS_ADMIN、SYS_RESOURCE 复用通用内核豁免规则。
- 独立地址空间仍受 16 个内存区限制。PID 达上界后的回绕分配尚未实现。静态 SMP 和 x86_64 的引导任务布局保持原状。本次没有验证多 vCPU 动态扩容或所有分配失败点。

## Firefox 对照

Debian Firefox ESR 153.5.1 在 960 × 540 的无头窗口加载[本地页面](../../tests/abi/guest/arm_render.html)。每端复用同一归档，顺序为 AB、BA，重复三轮。每次新建虚拟机及 128 MiB 可写临时卷，另启实例读回 PNG。A 使用整数内核，B 在入口保存向量状态并启用 SIMD。主动覆盖寄存器的第三种镜像只验证正确性。

[计时](../../tests/abi/guest/arm.c)取渲染实例 RESULT 第五项，包含 Guest 内程序启动、渲染及写盘，不含外层脚本组装、另一次启动和读回。表中保留各策略的运行顺序。

| 后端 | 策略 | 六次渲染用时（ms） | 中位数（ms） | 最大值（ms） | EL1 栈峰值（字节） |
| --- | --- | --- | ---: | ---: | ---: |
| HVF | A | 1816.3、1597.2、1801.8、1789.4、1666.1、1706.8 | 1748.1 | 1816.3 | 20808 |
| HVF | B | 1685.8、1685.2、1746.5、1700.2、1732.1、5914.9 | 1716.2 | 5914.9 | 24496 |
| KVM | A | 3186.5、2640.3、2770.2、3100.9、3085.5、3361.0 | 3093.2 | 3361.0 | 20808 |
| KVM | B | 2894.6、3105.0、3124.9、3175.9、3296.1、3117.0 | 3120.9 | 3296.1 | 24496 |

HVF 每轮累计创建 176 至 234 个任务，Lima Linux 嵌套 KVM 为 173 至 228 个。累计数不能代表同时存活的峰值。HVF 的第 11 次运行耗时 5.915 秒，累计创建 234 个任务，执行 8,119 次交接，未发现子进程故障。单次慢样本的原因仍不明确。两端中位数差异方向相反，暂不据此决定 SIMD 策略。

全部截图均通过 CRC、解压、标题、布局和 Canvas 像素检查。每张 46,762 字节，SHA-256 均为 `9944a2ff05a39ca7a01c4b78adfa523f48c47b650313a73a010958bf0117aab1`。这里没有外网、窗口呈现或输入事件，无法推断网站图片吞吐、滚动帧率或 WHPX 产品性能。

## 验证

- [线程组测试](../../tests/abi/guest/arm_family.c)分别以 288 和 1,024 个工作线程编译。每端三种镜像各执行两套 11 项，共 66 项。原生 ARM64 Linux 对照默认规模 10 项。连续两轮在线程总数达到上限时确认 EAGAIN，再提高配额，由高索引线程派生进程并回收。经管道和 eventfd 唤醒后在同一 futex 上验证精确唤醒数和索引复用。
- 192 个阻塞线程整组退出，两轮 192 个线程分别拆分文件表与目录上下文，检查 umask、私有关闭和 ppoll 挂断。保留 160 个 WNOWAIT 可见的退出状态后反序回收。UID 1000 下将 RLIMIT_NPROC 降至 2，检查创建线程和进程被拒及回收后恢复。另测 threads-max 和 pid_max 写入边界。
- Apple 和 Linux 各通过 481 项 trames-kernel 单测。独立存储测试 2 项，包括稀疏索引 4,194,303。六种 ARM 布局检查通过，两端静态双 vCPU 测试覆盖暂停、抢占、定时器和向量破坏检测。amd64 只做构建和镜像检查。
- 每端回归 53 组、管理器启动 24 次和静态 ELF 27 项。两端合计 120 次 Debian 目标启动、60 份控制台、612 项负向检查。预期失败沿用各自清单，包括部分 tmpfiles 配置返回 DATAERR。未切换产品默认后端。

## 复现

在 Runtime 根目录复用[上一批环境和参数](common-kernel-guest-arm-demand-tables-20261215.md#复现)，位置参数传入三种新镜像路径。仅在原生 ARM64 Linux 为默认规模加 `--native`。压力版在 clang 命令中增加 `-DWORKERS=1024`，重新链接并运行。a 和 b 分别指向软浮点和 SIMD 产物目录。

```sh
clang --target=aarch64-linux-gnu -Wall -Wextra -Werror -O2 -ffreestanding -fno-stack-protector -fpie -c tests/abi/guest/arm_family.c -o target/family261.o && "$(rustc --print target-libdir)/../bin/rust-lld" -flavor gnu -m aarch64elf -z max-page-size=4096 -pie --dynamic-linker /lib/ld-linux-aarch64.so.1 target/family261.o "$root"/usr/lib/aarch64-linux-gnu/libc.so.6 -o target/family261-probe
python3 -B tests/abi/guest/arm_family.py "$runner" "$root" target/family261-probe "$@"
python3 -B tests/abi/guest/arm_render.py "$runner" "$firefox" "$fonts" "$root" target/screens "$@"
python3 -B tests/abi/guest/arm_render.py --pairs 6 "$runner" "$firefox" "$fonts" "$root" target/pairs "$a/arm.ram" "$b/arm.ram"
```
