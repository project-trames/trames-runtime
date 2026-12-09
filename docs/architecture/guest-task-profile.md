# 编译期 guest task profile

`trames-kernel` 的一张任务/资源图使用一个编译期 guest ABI。默认 profile 为
AArch64；`guest-amd64` 选择 Linux LP64 amd64。`GuestAbi` 和 `GuestState` 是
类型别名，signal continuation、ptrace stop、override 和 resume 均只保存所选现场，
没有双架构 enum、运行时 ISA tag 或每次调度的架构分支。

profile 独立于 Rust 编译宿主。Mac ARM 可以交叉编译 amd64 产物，并运行纯 ABI
数据测试；执行 guest 指令仍严格要求 amd64 on amd64 或 AArch64 on AArch64。
amd64 没有解释器或软件回退。生产 task 状态没有 Linux KVM fd/ioctl 等宿主类型，
未来 Windows transport 可以复用同一任务现场。

信号所有权、mask、altstack、原队列与资源唤醒仍共享。ARM 的 SME/GPR/FP 恢复保持
原分阶段语义；amd64 的 `IoTask` 保存原 `PreparedFrame` 或 staged `Return`，
成功的输入/输出片段在 page wait 后不重做。rseq 修正进入保存的 RIP，exec 丢弃续体。
`FrameCommit` 和 `FrameProgress` 同样由 profile 选择现场；AMD 构建不含 SME 字段。
`Signals::enter_pending` / `return_pending` 负责接受一次、挂起、恢复和发布部分结果。
坏 amd64 信号帧保留已完成的恢复，RAX 写 0，并强制 SI_KERNEL SIGSEGV。

ptrace 继续在原 tracee worker 停止，原 tracer 通过既有 wait 事件观察，修改留在
原 tracee 的 override 中，CONT 后传回原任务。共享 syscall-info 根据 profile 输出
audit arch、PC/SP、原始编号、六参数和结果。amd64 `orig_rax` 不与返回值 RAX 混淆。

regset 编解码在编译期选择不同模块。ARM 的 PRSTATUS/TLS/FPSIMD 保持原布局；
amd64 提供 216 字节 PRSTATUS 和 512 字节 baseline FXSAVE PRFPREG。支持 AVX 的
后端另提供 832 字节标准 NT_X86_XSTATE（x87/SSE/YMM，XCR0=7），保留原 FXSAVE
前缀；512 字节 PRFPREG 写入不会改变 YMM 上半部。GPR 逐 word
安装，后续无效字段或用户拷贝失败保留已完成的前缀；FP 只接受完整、MXCSR 有效的
图像。ptrace 和信号入口使用所选 UserAbi 包装原 CpuMemory，amd64 指针不剥 ARM tag。

LP64、固定 CS/SS 与零 TLS selector 约束仍由后端保持。任务现场的可选 AVX bank
表示该执行 profile；WHPX 启用时，信号帧包含标准 XSAVE header、16 个 YMM 上半部
及 Linux magic/size 字段，sigreturn 在既有分阶段恢复和 page wait 中完整验证。
传统 KVM 测试后端保持原 FXSAVE profile，显式拒绝不能保存的 AVX 现场。
compat-mode、非零 descriptor selector、NT 和旧 GETREGS 等请求尚未扩展；这里不声称
已完成任意 amd64 debugger 兼容。
ARM 专有的 syscall-completion step 和 pending-step API 不编入 amd64 profile；
Session 的 amd64 syscall stop 使用通用 trace stop 接口；硬件单步与 debugger
端到端验收仍待补齐。

`trames-session/guest-amd64` 现在同时选择 CPU 约束、ELF/stack/vDSO、异常、信号
控制与整个 task graph。内部资源操作继续复用原处理器编号；amd64 frontend 在入口
之后转换编号和必要的参数顺序，seccomp、ptrace、trace 和 CPU 保存原始身份。
RAX 返回值与 RDI 输入独立，不能用内部操作编号覆盖 `orig_rax`。等待对象保存已接受
的资源参数；普通 retry 不改写 amd64 输入寄存器。job-control 的 restart_syscall
确实改变原始编号，单独由所选 profile 写入。

共享 worker 和 exec 冷路径使用所选 UserAbi；ARM 为原 provider 本身。arch_prctl
的部分 copy/page wait 随原 Process/Job/Done/Continuation 移动，ARM 的该字段为
零大小类型。amd64 vDSO 为原生 SYSCALL stub。exec 使用所选 ELF 校验器并重置 TLS。
见 [Session 接入验收](../validation/amd64-session-20261204.md)。

retained I/O 的 worker resume、挂起 wait 与原任务冷资源绑定同样使用所选用户视图，
不会因返回原 Memory 而恢复 ARM 指针规则。CPU 硬件访存仍使用原 provider；只有
结构操作显式取得 owner。见 [retained I/O 验收](../validation/amd64-retained-io-20261204.md)。

接入方必须在 syscall frontend、执行器和整个 task graph 使用同一个 ABI；类型不匹配
由编译器拒绝。amd64 accelerator trampoline 当前显式拒绝，Linux 产品常规入口、
动态 libc/rootfs、完整 syscall wire 布局和 debugger 验收仍需继续接入。
