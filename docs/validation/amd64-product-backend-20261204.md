# Linux 产品 Cpu<X86_64Abi> 接入检查点

日期：2026-12-04。Runtime 代码基线 `0b72eb8c`。
Linux 配套研究分支提交为
[`b3fe8ce9ec7c65c94ac3217c53c38d29f16d4e90`](https://github.com/project-trames/trames-linux/commit/b3fe8ce9ec7c65c94ac3217c53c38d29f16d4e90)，
其 Runtime gitlink 精确固定为 `0b72eb8cdd14d7c595da051d76671e0e0b3141d9`。
本 Runtime 提交只登记进展；没有改变该已测试实现，也不要求因文档变化重跑硬件矩阵。

后端入口为 `trames_kvm::x86_64::{Cpu, Engine}`，直接实现现有编译期
`Cpu<X86_64Abi>` 契约。vCPU、页表、信号计时器在 worker，任务只携带 x86 状态；
不实现 ARM `Registers::x()`，没有运行时 ISA 标签或 amd64 解释器。
Runtime 的 monitor/页表与 Linux 句柄继续分离，为未来 WHP 保留同一中立实现。

与前批实验不同，现在使用 Linux 产品原来的 canonical memfd arena、retained-file
import 接口、回收、host byte lease/HardwareWait 和写入发布。元数据匹配时直接
更新原物理页的权限；丢失身份的叶撤销后再走原 Memory admission/COW/等待。
硬件时间片和 kick 复用原 retained timer，没有新增资源服务线程。

未决硬件 #UD/#PF/#DB 先进入完整 monitor 异常边界，不能交给另一任务。
GET events 隐藏的软件断点在恢复时清理，原任务从保留 RIP 重放；真实跨任务
用例通过。去掉清理的负向二进制在同机复现旧断点污染，正式源码和产物已恢复且
SHA256 与正向验证相同。前批独立实验的拒绝行为保留为其原有有界检查，不作为
新产品后端的完成证明。

PVE 通过 6 项后端硬件检查、2 项原存储检查、9 项 timer/kick 检查。
新的产品示例以实际 `Cpu` 执行原 Runtime ELF，完成 24 次真实 Linux syscall、
2 次 rt_sigreturn，以及 mprotect/handler、稀疏 mmap/remap、COW 与 Memory 存续。
最后一次受影响后端加 ELF 检查用时 405 ms、CPU 293 ms、峰值 3.1 MiB；
仍为本机编译后上传、一核/896 MiB/60 秒边界，PVE 健康且无遗留测试 unit。
Apple、Linux ARM/musl all-targets 与 Linux amd64 严格 Clippy 通过。
详尽边界、构建入口、失败修复过程、正反测试和源码/产物哈希见
[Linux 原始验证记录](https://github.com/project-trames/trames-linux/blob/b3fe8ce9ec7c65c94ac3217c53c38d29f16d4e90/docs/validation/amd64-backend-20261204.md)。

尚未达成完整 amd64 Session/产品运行：

- `trames-session` 仍使用 ARM task、寄存器和 native-call 约束，正常 Linux CLI/
  doctor/probe 仍走 ARM 入口。不能直接把后端类型替换后宣称完成。
- 后续继续静态泛化 task/session 的 syscall、信号、clone/exec、ptrace/seccomp
  与异步等待，保持 AArch64 类型/执行路径，不添加运行时 ISA 分支。
- 动态用户空间/rootfs、allocator 指针导入、graphics/provider、多 worker 完整
  验收与扩展 xstate 未完成；interrupt shadow 和虚拟 IRQ/NMI/SMI 仍明确不支持。
- 当前同 ISA 硬件范围仍为 amd64 on amd64、AArch64 on AArch64。Windows/WHP
  尚未实现，两个仓库的 main 与正常产品 pin 均未在本批切换。
