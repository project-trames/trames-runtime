# 编译期 syscall 寄存器角色和原始编号

2026-12-04，`research/amd64-kvm`，基于 `f03c9eff`。目标仍为同 ISA 硬件执行，
amd64 没有解释器。本批为共享 task/session 接入准备寄存器边界，完整 amd64 Session 尚未接通。

`SyscallRegisters<A>` 按编译期 ABI 提供编号、六个参数和结果。ARM 直接复用原
`Registers` 的 x8/x0..x5/x0；amd64 使用 RDI/RSI/RDX/R10/R8/R9，结果为 RAX，
原始编号单独保存在 `orig_rax`。后端只借用 GP bank 和编号，无需复制 FP/TLS 全现场，
也不为 x86 引入假的 x0/x8 API。共享 Session 的参数搬运、trace、结构性调用和
fork 返回值已采用角色接口；其余路径仍显式依赖 ARM。

monitor 在接受 SYSCALL 时保存完整 64 位编号；非 syscall 异常保存 -1。
返回途中切换保留编号，实时用户态中断清除上次 syscall 身份；写回结果不覆盖编号。
sigreturn 导入 sigcontext 后将编号设为 -1，即使后续 FP 恢复等待或失败也保持该效果，
对应 [Linux v6.14 restore_sigcontext](https://github.com/torvalds/linux/blob/v6.14/arch/x86/kernel/signal_64.c)。
重启状态恢复同时保留原始编号。没有新增架构 tag、动态分派、锁或服务线程。

验证结果：

- Apple ARM：execution 10 项、kernel 229 项通过；Session/Engine 检查通过。
  Linux ARM musl：共享 Session 检查通过，使用本地 ARM musl 头文件交叉编译。
  Execution/Engine/Kernel 的 lib/tests 严格 Clippy 通过，vendor 原有警告保留。
- 优化后的真实 ARM interpreter consumer：寄存器角色操作与原直接操作为同一
  LLVM alias；既有 checkpoint/result/step 的三个 alias 保持。
- amd64 状态的角色操作与直接寄存器编辑生成逐条相同的本机 ARM 指令；两个任务
  consumer 均无另一 ABI。这是指定访问器的静态代码生成证据，不是应用吞吐测量。
  构建使用 `CARGO_PROFILE_RELEASE_LTO=false` 和 `--emit=llvm-ir,asm`。
- PVE：本地编译后上传，单 vCPU 的 smoke/context/interruption/exceptions/Runtime
  五组通过。包含 117 个精确 monitor 停点、71 次补完保存、8 次用户态计时让出、
  9 个原生 Linux 异常对照，以及 canonical Memory/ELF 的 24 次 syscall、2 次
  sigreturn、COW、稀疏映射和 worker 销毁后的内存存续。
  361ms，CPU 293ms，峰值 3.1MiB，测试 swap 0。串行服务沿用 1 核 quota、
  896MiB 上限、60s 时限；结束时宿主 running，memory PSI averages 为 0。

日志、构建摘要和代码生成检查见 [记录目录](amd64-syscall-roles-20261204/)。
未改动的完整应用、网络和图形验收复用既有结果。
