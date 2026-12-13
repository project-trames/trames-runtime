# clone、clone3 与任务名额

2026-12-13 · Runtime `f57a4627` · [通用内核 M3](../roadmap/trames-kernel-tramix-20261213.md#8-开发顺序)

## 创建之前

[入口解码](../../crates/trames-kernel/src/clone.rs)按编译期 ABI 区分传统 clone 的 TLS 与 child_tid 参数位置，amd64 的 fork、vfork 忽略未使用寄存器。clone3 先检查长度，64 至 88 字节使用补零的 88 字节栈缓冲区。更长的输入最多分配 4 KiB，拒绝非零扩展。部署端按用户地址规则读取一次，后续判断都使用这份快照。seccomp 和 ptrace 仍看到原始入口。

[创建条件](../../crates/trames-kernel/src/clone/admission.rs)覆盖线程组和地址空间关系、信号处理表、命名空间、退出信号与 TLS。普通 fork 跳过调用者的 PID 命名空间、init 和能力查询。创建计划持有子寄存器改动、共享与重置选择、pidfd 和 TID 地址。未请求写回与请求写到地址零分别表示，pidfd 写失败仍返回 EFAULT。父子 TID 在任务发布后写回，沿用原有的故障处理。

[Session](../../crates/trames-session/src/process_birth.rs)直接执行这份计划。它仍解析目标 cgroup 描述符，预留名额，分配 PID，复制或共享内存及文件表，安装命名空间并发布子任务。解码和准入均无宿主锁，资源操作沿用原有同步。暂未支持非空 set_tid 数组和线程 pidfd，未测量创建吞吐、VM 退出次数或浏览器帧率。

## 名额与回收

[任务上限](../../crates/trames-kernel-files/src/pid/limit.rs)和[名额所有权](../../crates/trames-kernel/src/task.rs)可在无标准库构建使用。VFS 的 threads-max、初始配置和内核准入仍指向同一个原子上限。下调上限保留存量任务，直到占用低于新上限才能继续创建。预留后放弃构造会归还名额，创建成功则转给任务。僵尸仍占名额，回收只归还一次，即使目录仍保留可见性句柄。

## Linux 对照

在 ARM64 Linux 7.0.0-44-generic 虚拟机中以普通用户和 root 分别执行 [linux-clone3.c](../../tests/abi/linux-clone3.c)。每轮 27 项中 8 项成功，检查子进程正常退出以及请求的 pidfd、父 TID 写回。两轮只有 CLONE_NEWIPC 与 CLONE_SYSVSEM 同用的结果不同。缺少本地 CAP_SYS_ADMIN 时先返回 EPERM，有权限时因组合冲突返回 EINVAL。原实现统一返回 EINVAL。

[独立测试](../../crates/trames-kernel/tests/clone-admission.rs)对两种 ABI 分别检查两组预期，共 108 次判断。原生对照来自 ARM64，amd64 在相同输入上验证通用规则。Session 另在名额耗尽时验证上述错误优先于 EAGAIN，失败不消耗 PID。这一项检查 Trames 内部顺序，原生程序没有耗尽 Linux 的任务名额。

## 验证范围

| 检查 | 结果 |
|---|---|
| macOS、Linux ARM64 上的 Hosted 内核单元测试 | 两端分别通过默认配置 278 项、guest-amd64 配置 261 项。另通过架构不匹配的编译失败测试 |
| macOS、Linux 上的无标准库内核 | 任务名额、并发回收和 ID 耗尽共 4 项。两种配置分别通过 3 项创建测试 |
| 任务上限 | 两端都通过 VFS 的 sysctl 共享测试和发行版配置、命令行绑定测试 |
| Session | 两端通过相同的 54 项，含并行创建、失败清理、pidfd、vfork 和线程退出。依赖外部 AArch64 编解码样本的流式 fork 测试按原配置跳过 |
| 移动端 | iOS arm64、Android arm64 解释器和 JIT 编译通过，Android 特性选择检查通过。未做真机验收 |
| 构建边界 | 两端 Session 的默认和 guest-amd64 编译通过。格式检查、内核与 Session 的 Clippy、aarch64-unknown-none-softfloat 和 x86_64-unknown-none 检查通过 |

## 寄存器代码对照

在 Apple Silicon 上分别编译两个 ABI 的示例，优化级别 3，输出 LLVM IR 和汇编。[检查脚本](../../tests/abi/check-task-codegen.py)确认 ARM 子任务初始化与直接修改寄存器合并为同一实现，amd64 的 TLS 范围检查内联。两种传统 clone 的 TLS 参数分别取下标 3 和 4。

这次 LLVM 还合并了 amd64 寄存器角色访问器和直接访问基线。原检查器只识别两段独立汇编。现在只有 IR 和汇编同时指向同一实现时才接受别名，独立实现仍逐段对比。在临时样本上验证了错误目标、缺少 IR 别名和单边多一条指令都会失败。这项检查针对当前宿主编译的 ABI 访问器，不代表 x86 硬件上的实测延迟。
