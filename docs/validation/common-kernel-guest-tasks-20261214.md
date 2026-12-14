# Guest 堆回收与多线程任务队列

[通用内核计划](../roadmap/trames-kernel-tramix-20261213.md#guest-内核同步与互斥锁) · 2026-12-14

## 范围

固定 4 MiB 的 amd64 试验映像仍只有一个 vCPU、一个进程和一套地址空间。现可同时容纳主线程和 15 个子线程。普通 clone 在任务槽已满时返回 EAGAIN，且不改写 TID 字。空闲位图分配任务槽，递增 TID 区分同一槽位的历任线程。只有就绪线程进入 FIFO，等待者无需逐项轮询。短锁保护队列和状态变更，寄存器、FS、用户栈、FP 现场的切换在锁外完成。

futex 复用通用内核的选票和提交结果，释放队列借用后直接向本 CPU 的任务投递，核对任务身份和原始票据。可睡眠互斥锁同样按对象的等待记录唤醒。未接入外部或定时唤醒，所有剩余任务都阻塞时测试映像仍会报告 0xbad6。

## 内核堆

Guest 采用独立的 128 KiB 伙伴分配器，最小块 16 字节，支持至 4 KiB 对齐。元数据驻留在池外，利用单 CPU 不重入约束，不依赖宿主锁。短锁期间分配或释放立即报错。正常退出释放等待表、描述符和调度状态，检查分配与释放相等、占用为零且合并为整池后输出统计。峰值按实际块大小统计，未计入元数据、内核栈、静态任务现场或用户页。

macOS 和 Linux 分别通过两项独立分配器测试，覆盖 8,192 个小块的交错释放、完全合并和 20,000 次混合大小及对齐操作。KVM 和 WHPX 分别在整数内核 A 与 SSE2 内核 B 验证双线程 futex 往返，32、4,096、65,536 轮分别分配和释放 212、24,596、393,236 次，三种规模的峰值都是 6,720 字节。

## 同一份 Linux 多线程程序

静态 ELF 使用 mmap 为每个子线程准备独立栈和 TLS。父线程等待 15 个子线程就绪，先唤醒至多 5 个，再广播，最终通过 clear_child_tid 加共享 futex 回收。子线程让出 CPU 后检查 FS、TID、代次和向量寄存器。普通用户 ELF 的 SHA-256 为 `a2c68bfbc67864c484c14f4a7e2f84cfd2adf1709376da0635334defcdada7e5`。原生 Linux 跑通默认 64 轮，并接受了额外的第 16 个子线程。原生并发允许线程在登记等待前观察到门已打开，因此只约束唤醒上限和每个线程的完成结果。

下表每行均在 KVM、WHPX 的 A/B 两版复现。WHPX 另跑了带 YMM 高半部检查的两版。脚本仅更改镜像中测试程序的数据字段。

| 轮数 | 拒绝额外 clone | 首批唤醒 | 广播唤醒 | 分配及释放各自次数 | 堆峰值（字节） |
|---:|---:|---:|---:|---:|---:|
| 1 | 1 | 5 | 10 | 68 | 8,704 |
| 2 | 2 | 10 | 20 | 126 | 9,760 |
| 64 | 64 | 320 | 640 | 3,722 | 9,760 |
| 1,024 | 1,024 | 5,120 | 10,240 | 59,402 | 9,760 |
| 15 个等待者未唤醒就退出 | 1 | 0 | 0 | 56 | 9,152 |

首轮的广播发生在父线程首次 join 之前，第二轮已包含父线程的唤醒目标和 join 使用的 futex 桶。测试同时保留首轮结果并检查第二轮以后的峰值。相同 1,024 轮负载先用通用跨执行器分组投递，分配 78,858 次，峰值 10,240 字节。单 CPU 按原票据顺序投递后每轮节省 19 次分配。该对照只说明堆压力变化。

## 复现

沿用[内存测试](common-kernel-guest-memory-20261214.md)的工具链和启动器。Windows 使用 whpx.exe 并去掉原生 Linux 参数。带 AVX 的构建追加 `--avx`，产物位于对应 release/avx 目录。

```sh
rustc --edition=2021 --test -Dwarnings guest/common/arena.rs -o target/arena-test
target/arena-test
for workload in memory threads; do
    python3 -B tests/abi/guest/build.py --"$workload"
    python3 -B tests/abi/guest/build.py --"$workload" --simd
done
a=target/x86_64-unknown-none/release
b=target/guest-sse/release
cmp "$a/guest-threads" "$b/guest-threads"
python3 -B tests/abi/guest/reuse.py ./kvm "$a/memory.ram" "$b/memory.ram"
python3 -B tests/abi/guest/threads.py --native "$a/guest-threads" ./kvm "$a/threads.ram" "$b/threads.ram"
```

## 回归

在实现提交 `d84cf66b`，KVM 和 WHPX 各通过普通 init、栈溢出、向量故意损坏、定时抢占与嵌套异常共 15 次启动。WHPX 和 WSL2 内的 KVM 另通过 13 和 9 次 AVX 启动，包含预期失败对照。普通内存测试各通过 8 次权限负例和 10 次交错计时。按前批 32 次 futex 往返的单次平均数取五次启动中位数，WHPX A/B 为 1,301/1,483 ns，KVM A/B 为 2,690/3,183 ns。两端为不同机器。以上均为单核试验，产品执行路径尚未切换。
