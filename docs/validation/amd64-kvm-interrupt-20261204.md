# amd64 异步中断与完整用户状态恢复

日期：2026-12-04。分支 `research/amd64-kvm`，基线 `0102b7bb`。
这批完成共享边界识别和 KVM 实验中的安全状态取回，仍未接通生产 backend/session。
目标保持 amd64 on amd64、AArch64 on AArch64；没有 amd64 解释器或运行时 ISA 标签。

## 状态边界

Runtime [checkpoint 模块](../../crates/trames-x86_64/src/checkpoint.rs) 复用同一个
monitor 布局，按停止时的 CS/RIP 区分：

| 停止位置 | 可用状态与处理 |
| --- | --- |
| 用户态 | 实际 GP、FP、FS/GS；旧 mailbox 的 GP 不是当前状态 |
| IRETQ 返回途中 | mailbox 仍完整；放弃部分 kernel 栈/寄存器，从完整状态重建返回 |
| syscall/异常保存途中 | 两份状态都可能不完整；保留原物理绑定，先走到可信 OUT |
| 已完成用户异常 OUT | 完整异常 mailbox，仍区分异常与调度 Yield |
| kernel 故障或未知 CS/RIP | Host error，不能变成用户态或 Linux signal |

KVM transport 在保存途中只继续可信直线路径，不执行下一条用户指令。
终点验证 OUT 方向、宽度、端口、数量、ring 0、结果字节与固定 continuation RIP，
完成 pending I/O 后再读取完整状态。`Syscall`/`Exception` 不被改成 `Yield`，
避免丢弃或重复提交已经到达的 syscall。

返回前仍重新加载 CR3。表代际编辑现在还要求先把停止在用户态的 CPU 规范化到
该返回路径；否则拒绝编辑，避免保留旧 TLB 后直接继续执行。异步取回若确实停在
用户态，则可以确认此前入口的 flush 并回收 retired 控制页。

FP 仍由前批验证的 host XSAVE ioctl 读取，只把选定的 x87/SSE2 legacy 状态暴露
给 Runtime；GP 使用实时 KVM 寄存器布局转换，FS/GS 和 CR2 使用当前 special state。
共享 `restorable` 集中原固定 LP64 profile 的冷路径校验，不叠加普通访存策略。

monitor 增加保存完成后跳到固定 OUT 的直接分支，跳过布局用 NOP；它不是轮询。
KVM 句柄、信号和计时器都未进入平台无关的 x86 crate。现有 ARM 实现未改变。

## PVE 实测

新增 `amd64-kvm-interrupt`，由本机交叉编译后上传同一 PVE：

- 宿主单步首先找出实际可达指令；宿主硬件执行断点再逐点暂停，避免改变任务 TF
  和 SYSCALL 保存的 R11。合计覆盖 **115 个** return/syscall-save/UD2-save 暂停点。
- **69 个**暂停点位于保存途中；继续到可信 OUT 后的完整状态与不中断执行逐字段
  一致。返回途中快照与原任务状态一致，重建返回后仍得到同一个最终结果。
- 两套任务交替执行不发 syscall 的无限循环，定时器 **8 次**取回真实运行状态。
  GP/栈、x87、全部 XMM、MXCSR、DF、FS/GS 与原 trap/error/CR2 保持各自身份；
  XMM0 与计数器的变化还验证确实继续执行了 guest 指令。
- 实际跨线程 `pthread_kill` 请求打断 KVM_RUN；该线程仅作测试刺激。
  定时抢占使用 Linux thread-directed timer，没有新增生产 timer/service 线程。
- 进入 KVM 前已设置 immediate_exit 时，没有执行用户工作，取回状态完整一致。
- pending OUT 拒绝快照；注入尚未进入 monitor 的硬件 #UD 后，快照和切换任务
  均被拒绝，避免丢失/转交未决事件；未规范化的用户态停止点拒绝改页表。

最终包五项全部通过：基础 syscall/隔离、双上下文 FP/TLS、中断、9 组 native Linux
异常对照、真实 Runtime ELF/syscall/mmap/signal。原 Runtime 验证仍为 24 次 Linux
syscall、2 次 rt_sigreturn、14 次 demand fault、13 个 canonical 页和 COW 隔离。

最终 transient service 用时 **374 ms**，CPU **296 ms**，峰值 **3.2 MiB**，测试
swap=0。限额仍为一核、896 MiB、60 秒，串行运行，不在 PVE 编译。
结束后宿主 `running`，memory PSI 三档均为 0，available 约 1229 MiB，
无遗留运行中的 `trames-amd64-*` 测试 unit。

Apple 与 Linux ARM 的受影响 all-targets check、Linux amd64 all-targets 严格
Clippy 通过；未变的页表、signal 和 ARM session 功能结果直接复用。
源码哈希、包 SHA256、构建记录、最终运行和诊断日志见[原始记录](amd64-kvm-interrupt-20261204/)。

## 明确未完成的依赖

`KVM_GET_VCPU_EVENTS` 显示未决硬件异常、IRQ/NMI/SMI 或 interrupt shadow 时，
当前实验返回 Host error；后续 backend 必须先把相应事件推进到可移植的边界，
不能把拒绝路径当作完整抢占支持。测试中的人工硬件 #UD 覆盖该拒绝边界。
KVM 不报告软件异常的完整迁移事件，而保留原 RIP 以便重新执行；人工注入 #BP
不能作为可观察未决硬件异常的负例，最终使用 #UD。
依据为 [KVM events API](https://docs.kernel.org/virt/kvm/api.html#kvm-get-vcpu-events)
和 [Linux v6.14 GET/SET events 实现](https://github.com/torvalds/linux/blob/v6.14/arch/x86/kvm/x86.c)。

精确暂停的测试初版还修正了两个 oracle 问题：SYSCALL/异常入口清 TF 后需先用
硬件断点定位保存入口；单步 OUT 后需关闭宿主单步，再完成 pending I/O。
正常执行和异步取回不启用这些调试设置。

尚需接入生产 KVM storage/import、`Cpu<X86_64Abi>`、任务/调度/阻塞等待、完整
clone/exec，以及动态用户空间。生产 Linux 原有 retained timer/kick 与句柄退休
机制尚未接到 x86 backend；本次独立测试信号驱动不能替代它。
这批不是完整产品抢占、多个 worker 撤销或 Windows/WHP 验收。
