# amd64 异常现场与真实 guest 信号返回

日期：2026-12-04。分支 `research/amd64-kvm`，前一提交 `6c30ba37`。
本批把 KVM 用户异常接回完整状态和 Runtime 信号原语。生产 session/backend
仍未完成；当前只有 amd64 on amd64 KVM 与现有 AArch64 on AArch64 执行路线。

## 异常出口

有界 shim 为 0–31 向量生成入口，按硬件是否压入 error code 统一栈布局。
入口在修改 scratch 寄存器前保存用户 GPR，保留 CPU 压入的 RIP/RSP/RFLAGS/CS/SS，
并记录 vector、error code、CR2 和 DR6。NMI/#DF/#MC 使用私有 IST 栈。
FP/TLS 继续使用前批完整 checkpoint 路径。

CPU 报告的 fault PC 与 trap resume PC 原样保留，不把 RIP 固定减 2 或减 4。
pending OUT 完成后才能取得用户 checkpoint。host 接受恢复时走共用 IRETQ 返回；
未接受恢复时异常出口保持 HLT。中途进入或返回 shim 的现场不被当成用户状态。

特权层内部异常走单独的 host-error doorbell，不能覆盖用户 mailbox，也不能产生
普通 guest 信号。本批实际在 ring 0 执行 UD2，验证 checkpoint/restore 均拒绝该出口，
先前用户寄存器 mailbox 保持不变。

last trap/error/CR2 随任务保存恢复，并在 syscall checkpoint 中保留，避免由 vCPU
把前一任务的 CR2 带入下一任务。

## 同机 native Linux 对照

`amd64-kvm-exceptions` 在同一台 PVE 上先逐个启动短生命周期 native child，
捕获 Linux SA_SIGINFO/ucontext，再与 KVM 用户指令的完整异常现场比较：

| 指令/条件 | 向量 | 验证 |
| --- | --- | --- |
| 整数除零 | #DE | SIGFPE/FPE_INTDIV，fault PC |
| 带 0x66 前缀的 UD2 | #UD | SIGILL/ILL_ILLOPN，精确变长指令起点 |
| CLI | #GP | error=0，SIGSEGV/SI_KERNEL，si_addr=0 |
| INT3 | #BP | trap 后 RIP，SIGTRAP/SI_KERNEL |
| TF + NOP | #DB | DR6.BS，TRAP_TRACE 与 trap 后 RIP |
| null read | #PF | error=4，MAPERR，精确地址 |
| 写只读用户代码页 | #PF | error=7，ACCERR，精确地址 |
| 无效 SS selector | #GP | 非零 error=0x7ff8，GPR 不丢失 |
| 从用户 RW/NX 页取指 | #PF | error=21，ACCERR，fault RIP=目标地址 |

9 个 native child、9 个完整 KVM 异常 checkpoint 全部通过。逐项校验 GPR、
FP、FS/GS、用户栈和 DF/IF/TF；每项随后改到明确的恢复入口，真实执行到下一次
SYSCALL，共 9 次恢复。native 的 PC/si_addr 由其自身汇编和 ucontext 独立核对，
不拿另一个 ABI 转换函数充当 oracle。UAPI C 检查覆盖 raw sigaction、siginfo 和
ucontext offset；信号 handler 只执行 async-signal-safe write/_exit。

## Runtime 信号闭环

前批 ELF 的 mprotect 后 store 仍产生 error=7、RIP=0x11300、CR2=0x20308，
数据页保持只读且整页未改变。之后不再直接终止 fixture，而是：

1. 用原 Memory 的访问结果确认永久 Permission 错误。
2. 由共享 Signals 的原线程 inbox 接收、选择并取走同步 SIGSEGV。
3. 用现有 `prepare_x86_64` 分阶段复制信号帧到同一 canonical stack，并提交状态。
4. 真正的 ring-3 handler 检查 siginfo、trap/error/CR2，修改 ucontext 中的 RIP，
   破坏自身 R12/R15/XMM15，然后 RET 进入 restorer。
5. 真实执行 amd64 syscall 15；原 `x86_64::Return` 恢复帧，核对 FP 与 GPR，
   从修改后的 RIP 继续，最终通过 Runtime Linux syscall 60 正常退出。

父、子 Memory 各完成一轮，总计 14 次 Linux dispatcher 调用和 2 次 Kernel
rt_sigreturn。信号 mask/frames 恢复为 0，文件 I/O、stdout、COW、dirty publication、
只读 backing 与 worker 销毁后的 Memory 存续继续通过。
handler disposition 由测试宿主预置；尚未通过生产 session 注册/调度 handler。

## 原权限权威与编译期 ABI

新增纯数据 `x86_64::classify_exception`：直接异常提供 Linux 信号信息；#PF 返回
原始地址与 Access，让 backend 回原 Memory 处理导出、缺页或永久错误。
不能仅按硬件 P 位决定 MAPERR/ACCERR：PROT_NONE、未绑定 alias、pending page 都可能
没有 present PTE。[Linux v6.14 的 VMA 访问错误路径](https://github.com/torvalds/linux/blob/v6.14/arch/x86/mm/fault.c#L818-L853)
同样区分 VMA 访问权限。新测试用同一个 error=4 证明 hole 为 MAPERR、PROT_NONE 为 ACCERR。
RSVD 页表错误和不支持的异常不会伪装成 guest SIGSEGV。

Fault inbox 的地址处理新增静态 `queue_for<A>` / `force_fault_for<A>`：
ARM 保持原 top-byte 去标记；amd64 保留全部 64 位。默认 ARM API 继续存在，
优化 consumer 中与显式 ARM 实例成为同一个 LLVM alias，不含 x86 状态或动态架构标签。

## 检查与剩余工作

- Signal 子系统 116 项通过，包含新增的页面错误策略、高地址和 DR6 cause 检查。
- 真正 ARM interpreter 驱动的 session 同步异常/信号回归 4 项通过。
- Apple execution/kernel/Linux/session all-targets、Linux ARM 对应前三个 crate
  all-targets、Linux amd64 严格 Clippy 通过。vendor 既有警告保留。
- KVM/native 程序全部在开发机交叉编译，PVE 串行执行；沿用一核 quota、896 MiB
  MemoryMax、禁测试 swap、60s 总时限。未安装软件或在 PVE 编译。
- 最终 PVE 包约 234ms、CPU 191ms、峰值约 3 MiB、测试 swap=0；宿主 running，
  memory PSI averages=0、约 1218 MiB available。SHA256、首次及最终日志、源码摘要见 [验证记录](amd64-kvm-exceptions-20261204/)。

仍为固定低地址、固定 CS/SS 与零 FS/GS selector 的单 worker fixture。x87/SSE 异常
信号编码、更多异常类别、动态映射、阻塞/restart、任意位置抢占、生产 task/exec/scheduler
与多 worker 迁移尚未完成。handler/rt_sigreturn 的实际执行不等于生产 session 已接入。
