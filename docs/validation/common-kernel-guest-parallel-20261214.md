# 双核用户线程与跨核迁移

[通用内核计划](../roadmap/trames-kernel-tramix-20261213.md#guest-内核同步与互斥锁) · 2026-12-14

## 运行方式

`acd68586` 让 amd64 Guest 的 `--smp` 静态程序在第二颗 vCPU 空闲时把新建的 Linux 线程交给它。当前每次最多交出一个线程，额外的可运行线程仍由启动核调度。只有启动核修改队列、堆、等待对象和匿名映射。任务标识保存在各核 GS 块内，紧跟 TSS。启动时检查 I/O 位图偏移和任务字边界。

- 启动核先写入 TID，保存用户通用寄存器、FS 和 FP 状态，随后发布任务槽。第二颗核独占这个槽，直到完成保存并用 release 交还。启动核用 acquire 接收后才允许重新入队或在进程退出时清理。没有跨核传递栈地址和锁守卫。
- 第二颗核从自己的内核栈返回用户态，可直接执行 getpid、gettid 和 set_tid_address。其他调用在发生副作用前保存完整现场。启动核在自己的栈上恢复线程并分派一次，不倒退用户 RIP。阻塞后仍使用已有等待票据和恢复路径。
- 第二颗核首次进入用户态时切换 CR3。它共享低 2 MiB 的固定页表，用户只能访问原有用户叶项。匿名窗口暂不映射到第二颗核。发生用户缺页时将故障指令现场迁回启动核重试。保留硬件写入的 RF 位，继续检查 IOPL、NT 和 VM。只读 futex 比较使用自然对齐的普通 32 位加载，用户复制不持有指入并发用户区的 Rust 引用。
- 远端交还线程时用向量 66 请求重新调度，能打断没有定时器的用户循环，也可唤醒已休眠的启动核。该中断不会消耗尚未到期的本地定时器。进程组退出会召回正在运行的子线程，若停止请求早于领取任务，第二颗核直接交还所有权。上述流程都在 Guest 内完成。

## 计算对照

同一份可信静态 ELF 连续进行 32 轮 clone。父子线程各做 120 万次有依赖的整数乘法，校验结果、线程标识、独立用户栈、TLS、XMM 和可选的 YMM 高半部。子线程通过 sched_yield 迁回启动核，随后退出。父线程用 futex 等待清零 TID，再复用任务槽。最后一个子线程发布就绪标志并进入无系统调用的循环，由父线程 exit_group 结束整个进程。

下表为每种组合交错运行单核和双核各三次的中位数。A 为整数内核，B 为允许 SSE2 且在入口保护用户 SIMD 的内核。两版使用相同的用户 ELF。时间从宿主准备运行 vCPU 到全部返回，包含启动、计算、线程创建和退出。双核仅做一轮启动握手。

| 后端与用户状态 | 内核 | 单核 ms | 双核 ms | 加速比 |
|---|---|---:|---:|---:|
| KVM，SSE2 | A | 168.57 | 83.46 | 2.02× |
| KVM，SSE2 | B | 169.26 | 83.63 | 2.02× |
| WHPX，SSE2 | A | 47.96 | 24.66 | 1.94× |
| WHPX，SSE2 | B | 48.51 | 24.73 | 1.96× |
| WHPX，AVX | A | 47.80 | 25.11 | 1.90× |
| WHPX，AVX | B | 48.19 | 24.66 | 1.95× |
| WSL2 KVM，AVX | A | 51.54 | 27.07 | 1.90× |
| WSL2 KVM，AVX | B | 51.13 | 26.38 | 1.94× |

每种组合额外关掉抢占时钟运行一次双核程序，检查时钟计数为零。父线程在最后一次 clone 后持续读就绪标志，必须由第二颗核运行子线程才能结束。共 56 次启动，其中 32 次双核启动均记录 33 次远端领取、97 次本地短调用、32 次调用迁移和零次缺页迁移。两个运行器各核只返回一次最终 OUT。这里统计的是运行器可见返回，未计虚拟化平台内部处理的退出。程序也记录两段计算的时间区间，单核轮转也会使区间重叠，不能用重叠比例证明并行。

样本量小，CPU 频率与主机负载会影响结果。单核轮转有定时中断和状态切换开销，个别比值可略高于 2。机器不同，跨主机绝对时间不能归因于后端。这是可在固定窗口内完成的计算负载，尚不能推断浏览器、图像解码、图形提交或产品启动收益。

## 缺页与退出验证

- 原有 init 的子线程在匿名栈上执行 push。72 次双核启动均恰好发生一次远端缺页迁移，输出和退出码一致。覆盖 100,872 轮双向通知、4,096 批失效、599,040 页次的读取及失效。映射压力测试发生在进入用户程序之前。
- macOS 本机 QEMU 系统模拟通过 88 次启动。另用临时 ELF 让父线程在 clone 后立即 exit_group，子线程不发系统调用。多线程模拟 64 次均已领取任务，串行模拟 16 次均在领取前取消，两核均正常返回。模拟使用额外启动代码、移开的栈物理页和终止观察入口，仅用于正确性检查。
- 原生 amd64 Linux 通过静态程序。Lima 上 QEMU 用户模式在缺少 CLONE_SYSVSEM 时返回 EINVAL，仅补上此标志后 SSE2 和 AVX 均通过。Guest 允许两种形式，当前没有 semop，撤销列表始终为空。
- 单核复验覆盖寄存器、异常栈、负例、自动抢占、定时等待、批量唤醒、堆和内存回收。

## 复现

在 Runtime 根目录执行。Windows 用 `cl /O2 /W4 /WX tests\abi\guest\whpx.c WinHvPlatform.lib`，将运行器替换成 whpx.exe 并省略原生 Linux 参数。AVX 组合构建时追加 `--avx`，路径改为 release/avx/smp。只运行可信测试镜像。

```sh
for workload in --parallel --init; do
    python3 -B tests/abi/guest/build.py --smp "$workload"
    python3 -B tests/abi/guest/build.py --smp "$workload" --simd
done
a=target/x86_64-unknown-none/release/smp
b=target/guest-sse/release/smp
cmp "$a/guest-parallel" "$b/guest-parallel"
cc -pthread -std=gnu11 -Wall -Wextra -Werror -O2 tests/abi/guest/kvm.c -o target/kvm
python3 -B tests/abi/guest/parallel.py --native "$a/guest-parallel" target/kvm "$a/parallel.ram" "$b/parallel.ram"
python3 -B tests/abi/guest/smp.py --native "$a/guest-init" target/kvm "$a/program.ram" "$b/program.ram"
```

## 下一步

优先处理匿名栈和数据页。当前普通线程第一次访问匿名栈就会回到启动核。需要让第二颗核直接使用已授权的匿名页，并在并发撤销、权限降级、物理页复用时兑现失效确认。之后再扩展双向调度、跨核等待、弹性内存和 AArch64。五个产品仓库只更新 Runtime 引用，现有用户运行路径保持不变。
