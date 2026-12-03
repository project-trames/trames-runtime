# 原生 task graph：信号续体与 ptrace 状态

2026-12-04，`research/amd64-kvm`，基于 `518d825c`。

`trames-kernel/guest-amd64` 在编译期选择 GuestAbi/GuestState。IoTask 的信号续体、
ptrace stop/override/resume 现在保存真正 amd64 状态；mask、队列、wait、取消、
唤醒仍走同一资源实现。ARM profile 默认保持，SME 恢复代码独立保留。
见 [接口与边界](../architecture/guest-task-profile.md)。完整 amd64 Session 尚未接通。

新增行为：

- handler frame、rseq 修正、sigreturn 可以在原 task 中挂起，保留已拷贝片段和
  已完成的恢复；exec 丢弃原续体。mask 在后续 FP 页面等待前就发布给原任务。
- ptrace syscall-info 使用原生 audit arch、PC/SP、raw syscall identity 和六参数。
  amd64 PRSTATUS 为 216 字节、PRFPREG 为 512 字节；GPR 后续字段失败保留前缀，
  FP 要求完整且 MXCSR 有效。修改经原 tracee 的 CONT/update 路径返回 worker。
- selected user view 防止 amd64 的信号/ptrace/rseq 地址套用 ARM TBI；同步 fault
  也使用所选地址策略。没有新增 ISA tag、动态分派、全局锁或执行服务线程。

原生语义核对依据为 Linux v6.14 的
[ptrace](https://github.com/torvalds/linux/blob/v6.14/arch/x86/kernel/ptrace.c)、
[FPU regset](https://github.com/torvalds/linux/blob/v6.14/arch/x86/kernel/fpu/regset.c) 和
[sigreturn](https://github.com/torvalds/linux/blob/v6.14/arch/x86/kernel/signal_64.c)。
核对时修正了新续体的坏 sigreturn 返回值：保留已恢复现场，RAX 写 0，
强制 SI_KERNEL SIGSEGV。真实 Linux 对照分别验证初始坏栈与后续 FP 恢复失败，
包括 orig_rax 只有在 sigcontext 导入后才变为 -1。

验证：

- Apple ARM：默认 kernel 229 项单元、3 项 task-signals 集成通过；默认 Session
  检查通过。amd64 纯 ABI/task 单元 206 项通过，后加 rseq 地址边界项单独通过。
- PVE：第一包 206 项通过，另运行 1 项原生 ptrace oracle。修正错误返回值并补充
  oracle 后只重跑受影响的 4 项信号续体、1 项 rseq 和 2 项原生 Linux oracle，均通过。
  两项 oracle 仅 fork/trace/kill/reap 自有子进程，不读取或修改其他服务。
- Apple 两种 kernel profile、Linux amd64 profile 的 all-targets 严格 Clippy 通过；
  Linux ARM musl 的 kernel/Session all-targets 检查通过。vendor 原有警告保留。
- 两份优化 consumer 不包含另一 ISA 的 state，参数读取与直接寄存器访问生成相同
  指令。ARM state/commit/progress 为 816/896/928 字节，amd64 为 720/784/816。
  这证明所检查状态/访问器的静态分离，不替代应用吞吐测试。
- PVE 第一服务 1.073s、CPU 1.055s、峰值 4MiB；最终受影响项 156ms、CPU 152ms、
  峰值 2.4MiB，测试 swap 均为 0。沿用串行、单核 quota、896MiB、60s 上限。
  结束后宿主 running、memory PSI averages 为 0、available 约 1205MiB。

产物摘要、代码生成和日志见 [记录目录](amd64-task-profile-20261204/)。
源码未变化的 JIT、网络、图形和基础硬件回归复用既有结果。
独立 Linux 研究分支随后接入同一精确 Runtime pin，使用真实 KVM ELF 验证此 task 路径。
