# 双核定时等待、任务轮转和迁移中断

[通用内核计划](../roadmap/trames-kernel-tramix-20261213.md#guest-内核同步与互斥锁) · 2026-12-14

## 执行与所有权

- 第二颗核直接处理 clock_gettime、nanosleep、clock_nanosleep 和定时 futex。访问匿名页时逐页检查当前叶项，通过内核别名复制。中断关闭期间对端无法完成失效确认并回收这些页。跨页访问逐段处理，不把用户指针或借用留到切换之后。
- 每个执行槽携带一次等待的绝对截止时间和类型。启动核收回寄存器现场后才登记到唯一的定时器表。如果显式唤醒先到，直接交付结果，丢弃旧截止时间。完成后优先复用空闲的第二颗核，否则入就绪队列。
- 时间片耗尽与主动让出分别处理。队列积压时启动核通过向量 66 请求对端让出，从就绪队列中按顺序挑选可迁移任务。转交的系统调用、拒绝的缺页和控制台操作保留在启动核。仅剩一个可运行对端时避免为短调用来回迁移。分配任务前释放守卫，迁移时恢复通用寄存器、TLS 和浮点状态。
- 内存映射修改、定时器编程、描述符和就绪队列仍归启动核。当前只对两个 vCPU 和 16 个任务槽做了验证。

## 中断遗漏的复现

在专用镜像中关闭自动时间片，子线程在第二颗核执行 dup，转到启动核时通过 int 64 进入定时器门。子线程返回后先写 ready，再等待父线程写 reply，期间不发起系统调用。修复前，QEMU 系统模式下约 5 秒后仍能看到 ready=1、reply=0、done=0、定时中断待处理位为 1。迁移后的调用在调度器内部完成，绕过了入口汇编的返回检查。

现在仅在迁移调用正常返回时检查本核待处理的定时和重调度事件。等待、退出等已有调度动作保留，重新选任务前统一处理到期事件。故障注入只在 --deferred 构建启用。修复后 64 次硬件运行都得到 REMOTE 2 1 2 0、BALANCE 0 0 1，自动时间片和硬件定时触发计数均为零。每颗核各调用一次 KVM_RUN 或 WHvRunVirtualProcessor。该计数不包含虚拟化平台内部处理的退出。

## 验证结果

以 1c281fb6 为准。Linux KVM SSE2、Windows WHPX SSE2、WHPX AVX、WSL2 KVM AVX 分别运行纯整数和 SSE2 内核。AVX 指用户上下文。以下是本轮汇总，竞争顺序可变。

| 用例 | 结果 |
|---|---|
| 双向定时等待 40 次启动 | 10,240 次等待中 5,878 次超时，4,362 次显式唤醒。逐次校验返回值和截止时间，包含单调时钟和实时时钟。每次启动只有一次转交调用 |
| 提前唤醒后再次休眠 40 次启动 | 40 次都选中提前唤醒。随后 50 ms 等待最短 50.029 ms，未受前一次 40 ms 定时器影响 |
| 16 个任务分批唤醒 | 2,560 轮共 38,400 个子线程，37,777 次从已有就绪队列向第二颗核分配任务。允许晚到的线程观察到条件已改变 |
| 16 个并发截止时间 | 64 轮共 1,024 次到期，无悬挂等待。另有 16 次在线程组退出时取消定时或无限期等待 |
| 用户态忙循环 | 1,920 次按序交接。发出 2,891 次重调度请求，实际抢占返回 2,801 次。对端可在中断到达前主动归还执行槽 |
| 已有回归 | 103,424 次跨核 futex 交接、48 次持锁者暂停、72 次双核映射与启动检查。另覆盖单核定时、抢占、页表和错误路径 |

固定计算负载按单核与双核耗时中位数相比，KVM 为 1.81–2.00 倍，WHPX 为 1.91–1.95 倍，WSL2 KVM 为 1.96–1.99 倍。不同机器之间不比较绝对性能。尚未接入 Firefox、图形和实际应用的文件映射路径。

原生 amd64 Linux 和 Guest 都对跨越不可访问页的 nanosleep 时间参数返回 EFAULT。本地 Lima 的 qemu-x86_64 用户模式在初版同一用户用例返回 EINVAL，程序以 99 退出。保留 Linux 断言，单独记录该模拟器差异。macOS 上的 QEMU 系统模式与用户模式分开验证。

## 复现

在 Runtime 目录构建。原生对照要求 amd64 Linux，KVM 测试需要可用的 /dev/kvm。

```sh
for workload in --deadlines --threads --sleep --deferred
do
    python3 -B tests/abi/guest/build.py --smp "$workload"
    python3 -B tests/abi/guest/build.py --smp "$workload" --simd
done
a=target/x86_64-unknown-none/release/smp
b=target/guest-sse/release/smp
cc -pthread -std=gnu11 -Wall -Wextra -Werror -O2 tests/abi/guest/kvm.c -o target/kvm
python3 -B tests/abi/guest/deadlines.py --native "$a/guest-deadlines" target/kvm "$a/deadlines.ram" "$b/deadlines.ram"
python3 -B tests/abi/guest/balance.py --native "$a/guest-threads" target/kvm "$a/threads.ram" "$b/threads.ram"
python3 -B tests/abi/guest/sleep.py --native "$a/guest-sleep" target/kvm "$a/sleep.ram" "$b/sleep.ram"
python3 -B tests/abi/guest/deferred.py --native "$a/deferred/guest-deferred" target/kvm "$a/deferred/deferred.ram" "$b/deferred/deferred.ram"
```

验证 YMM 上半部时，两组构建都加 --avx，目录改为 release/avx/smp。Windows 上用 cl /O2 /W4 /WX tests\abi\guest\whpx.c WinHvPlatform.lib 编译运行器，替换脚本的运行器路径并去掉 --native 及对应 ELF 参数。
