# 普通 Guest 程序的自动抢占

[通用内核计划](../roadmap/trames-kernel-tramix-20261213.md#guest-内核同步与互斥锁) · 2026-12-14

## 调度变化

普通静态程序在 clone 或唤醒产生竞争后，由当前 vCPU 启动一次本地 APIC 倒计时。就绪队列短锁已释放，已启动的倒计时不会因后续唤醒或主动交接而推迟。中断从用户态进入 IST1，保存完整用户现场，在主内核栈交接。交接后仍有就绪竞争者才续订定时器。竞争消失后已发出的单次中断仍可到达一次，不再周期触发。

复用 `trames_kernel::placement::FAIR_QUANTUM_NS` 的 250 μs。WHPX 从分区属性取得中断频率，本机为 200 MHz。KVM 试验启动器按 1 GHz 的本地 APIC 配置提供频率。通过只读启动记录传入，在除数 1 下分别写入 50,000 和 250,000。启动器没有处理用户线程调度的循环。记录的是一次 vCPU 运行调用，不能据此断言底层硬件没有退出到虚拟化层。

## 纯计算线程

同一 Linux ELF 先在原生 Linux 验证结果，再分别由两个 Guest 构建运行。两个线程各完成 32 次交接，交接期间不调用系统调用，不主动让出 CPU。若中断只触发一次，程序无法完成。每轮检查保留的 XMM 数据，AVX 版也检查 YMM 高半部。用户程序无探针调用，主线程检查完成计数后输出两个线程的进度。A 为整数内核，B 为 SSE2 内核。

| 后端 | 用户向量 | A 总运行中位数（ms） | B 总运行中位数（ms） |
|---|---|---:|---:|
| KVM | SSE2 | 16.457 | 16.480 |
| WHPX | SSE2 | 16.172 | 16.162 |
| WHPX | AVX | 16.199 | 16.195 |

每格 5 次，30 次均记录到 63 次时间片中断，最后一次退出由子线程的 exit 交回父线程。63 个名义时间片合计 15.75 ms。表中另包含映像启动、线程建立、用户计算、中断与退出开销，不能用总时间直接估算单次上下文切换成本。两台机器硬件不同。

## 同步回归

[多线程压力程序](common-kernel-guest-tasks-20261214.md)保留确定调度对照，并新增默认抢占下的 1,024 轮。每轮 15 个子线程，6 种组合均完整回收 15,360 个子线程，未释放堆占用为零。普通抢占路径可以在发布就绪计数与登记等待之间被打断，部分子线程直接观察到门已打开，广播数可以低于协作对照。计数不要求每次运行一致。

| 后端和用户向量 | 内核 | 定时中断 | 首批唤醒 | 广播唤醒 | 分配和释放各自次数 | 堆峰值（字节） |
|---|---|---:|---:|---:|---:|---:|
| KVM SSE2 | A | 218 | 5120 | 10231 | 59844 | 23072 |
| KVM SSE2 | B | 271 | 5120 | 10221 | 59907 | 23072 |
| WHPX SSE2 | A | 114 | 5120 | 10237 | 59663 | 22048 |
| WHPX SSE2 | B | 127 | 5120 | 10233 | 59670 | 23072 |
| WHPX AVX | A | 127 | 5120 | 10234 | 59652 | 23072 |
| WHPX AVX | B | 141 | 5120 | 10227 | 59670 | 23072 |

抢占时堆峰值明显高于协作对照的 9,760 字节。等待发生在哪个子线程的 TID 字上会随调度变化，当前统计没有单独归因各分配点。双线程堆复用测试和批量唤醒的确定调度测试通过启动记录显式关闭自动抢占。寄存器探针仍使用自己的精确中断点。普通 ELF 默认开启自动抢占。

## 复现

按上批说明重编启动器，更新同目录的 timing.h。复用原生 Linux 入口时宿主可并行运行用户线程，只核对进度。Windows 将启动器换为 whpx.exe 并去掉原生参数，AVX 版本在构建时加 `--avx`，使用 release/avx 下的产物。

```sh
for workload in preempt threads; do
    python3 -B tests/abi/guest/build.py --"$workload"
    python3 -B tests/abi/guest/build.py --"$workload" --simd
done
a=target/x86_64-unknown-none/release
b=target/guest-sse/release
cmp "$a/guest-preempt" "$b/guest-preempt"
python3 -B tests/abi/guest/preempt.py --native "$a/guest-preempt" ./kvm "$a/preempt.ram" "$b/preempt.ram"
python3 -B tests/abi/guest/threads.py --native "$a/guest-threads" ./kvm "$a/threads.ram" "$b/threads.ram"
```

实现提交 `0621c168` 另通过 KVM、WHPX 的 init、定时抢占探针、嵌套故障、栈保护和损坏寄存器负例，以及 WHPX、WSL2 KVM 的 AVX 回归，共 52 次启动。两台机器各通过内存程序 8 次权限负例和 10 次交错计时。WHPX 的 A/B 双线程 futex 往返中位数分别为 1,287 和 1,489 ns。当前仍限单 vCPU、固定内存和静态程序。时间片抢占不处理 futex 等待超时，也未接入产品。
