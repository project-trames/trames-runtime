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
amd64 提供 216 字节 PRSTATUS 和 512 字节 baseline FXSAVE PRFPREG。GPR 逐 word
安装，后续无效字段或用户拷贝失败保留已完成的前缀；FP 只接受完整、MXCSR 有效的
图像。ptrace 和信号入口使用所选 UserAbi 包装原 CpuMemory，amd64 指针不剥 ARM tag。

本阶段仍使用硬件后端既有的 LP64/x87/SSE2、固定 CS/SS、零 TLS selector profile。
compat-mode、非零 descriptor selector、NT、XSAVE/AVX regset 和旧 GETREGS 等请求
尚未扩展；这里不声称已完成任意 amd64 debugger 兼容。
ARM 专有的 syscall-completion step 和 pending-step API 不编入 amd64 profile；
后续 Session 必须接 amd64 原有的硬件单步语义。

当前 `trames-session` 仍有 ARM 依赖，不能直接给 ARM Session 打开 `guest-amd64`。
接入方必须在 syscall frontend、执行器和整个 task graph 使用同一个 ABI；类型不匹配
应由编译器拒绝。下一步把共享 Session 的 dispatch/retained syscall/exec 与这些边界
连接起来，再做真实多任务、阻塞 syscall、clone/exec 和 debugger 验收。
