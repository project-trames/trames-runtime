# 编译期 CPU 状态、特性与异常边界

日期：2026-12-04。分支 `research/amd64-kvm`，前一提交 `8e812597`。
本批拆开原来固定为 ARM 的执行接口；仍未将生产 session 泛化为 amd64。
执行目标限于 **amd64 on amd64、AArch64 on AArch64**。交叉编译和纯数据 ABI 测试
不表示跨 ISA 执行；amd64 不增加解释器或软件 fallback。

## 接口变化

- `ExecutionArchitecture` 在编译期绑定用户状态、特性和异常载荷。
  `Cpu<Aarch64Abi>` 保持原 ARM 状态；`Cpu<X86_64Abi>` 使用完整的
  `X86_64UserState`，不要求实现 ARM 的 `Registers::x()`。
- `ArchitecturalState` 提供 PC/SP/TLS、原始 syscall capture、返回值和 restart
  操作。restart 保留原始 64 位编号、六个参数与实际指令 PC，不猜测 x86 指令长度。
  FP、TLS、非参数寄存器保持原样。
- `CpuFault<A>` / `SliceOutcome<A>` 与 CPU 使用同一个静态架构类型。
  x86 异常携带 vector、error code、地址和信号，不伪装成一个 ARM opcode；
  host transport 错误仍不进入 guest 信号。
- 当前 session/native continuation 依赖 ARM 的位置改为显式 `Aarch64Cpu`
  约束；它是无字段、无转发方法的 marker。此处没有给 x86 接上一个伪 ARM session。
- `ProcessAbi` 复用同一架构特性类型；旧 `image::X86_64Features` 路径继续 reexport。

没有新增运行时架构 tag、动态分派、全局锁或服务线程。
任务状态仍可移动；worker engine 仍允许具有线程亲和性。

## ARM 开销检查与修正

初版将所有架构的异常放在同一个非泛型 enum，实测导致 ARM `CpuFault` 从 32 增至
48 字节，`SliceOutcome` 从 40 增至 48 字节，因此没有保留该实现。
最终由关联类型选择异常载荷；ARM 的新增载荷为不可构造的 `Infallible`，原有异常
继续使用原字段。最终大小恢复 **32 / 40 字节**，`Aarch64State` 仍为 816 字节。

优化后的真实 ARM interpreter consumer 中，以下三对函数成为同一个 LLVM alias：

1. `Cpu<Aarch64Abi>` checkpoint 与 interpreter 原直接 checkpoint。
2. `ArchitecturalState` 返回值写入与直接写 `registers[0]`。
3. 通用 single-step 分类与原 ARM trap pattern。

consumer 不包含 x86 状态；检查由 `tests/abi/check-cpu-architecture-codegen.py`
执行。为消除原有跨 crate 薄转发差异，interpreter 的 snapshot/restore 转发方法
补了 `#[inline]`，没有修改执行算法。这些是指定接口的代码生成证据，
不是完整应用性能测量。

## 验证

- execution 8 项、engine 3 项单元测试，以及 3 项编译失败 doctest 通过。
  架构混用在编译期拒绝；contract fixture 不执行 guest 指令。
- Apple ARM：execution/engine/interpreter/session/JIT 的 all-targets 检查通过。
  真正 ARM interpreter 驱动的 session 回归通过：Birth 4 项、FD 继承 1 项、
  同步异常与信号 4 项。
- Linux amd64：execution/engine/Linux all-targets 检查通过。
  Linux ARM：上述三个 crate 加 interpreter 的 all-targets 检查通过。
  execution/engine/Linux 严格 Clippy 通过，vendor 原有警告保留。
  本机缺 Linux C sysroot，未声称通过 Linux 全 session 链接。
- PVE amd64：前批 KVM transport 与 canonical Memory/ELF/Linux 接入回归通过。
  12 次真实 Runtime syscall、文件往返、COW、mprotect、dirty publication 和
  worker 销毁后的 Memory 存续均正常。单 vCPU，最终产物约 193ms，CPU 155ms，峰值
  2.7 MiB，测试 swap 为 0；宿主最终为 running，memory PSI averages 为 0。
  复用已批准的 1 核 quota、896 MiB 上限和 60s 时限，无远端构建或安装。

日志、LLVM 结果、产物摘要见 [验证记录](amd64-cpu-contract-20261204/)。
前批未受影响的 279 项基础验证直接复用，不因本批记录重复运行完整矩阵。

## 剩余接入

完整 amd64 backend 还需要真实 GP/FP/TLS 保存恢复、异常/抢占安全点和任意任务切换；
session 的 task/syscall、signal、ptrace/seccomp、exec/阻塞调度仍需逐步接入。
本批接口和有界 KVM 回归不能替代这些运行证据，产品 pins 保持不变。
