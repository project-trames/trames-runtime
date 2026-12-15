# 默认运行预算与通用内核诊断

[通用内核计划](../roadmap/trames-kernel-tramix-20261213.md#guest-内核同步与互斥锁) · 2026-12-16

## 改动位置

| 原调用 | 唯一实现与部署 | 结果 |
|---|---|---|
| Session 默认值、执行轮次、worker 领取和归还额度 | [通用执行预算](../../crates/trames-kernel/src/execution/budget.rs) 与 [Session 控制](../../crates/trames-session/src/execution_control.rs) | `99464b05` 独立修正默认值。未指定指令数时跳过共享计数，恢复后继续不限额。有限预算仍按原子操作分摊。时间片、停止通知、性能采样、单步与原有硬件精确计数限制保留 |
| Session 的原系统调用记录及其测试 | [通用跟踪](../../crates/trames-kernel/src/syscall_trace.rs) 与 [CPU 适配](../../crates/trames-session/src/syscall_trace.rs) | `ae7698d6` 保留原请求、首次结果、观察、挂起和显式输出时机。Session 保留寄存器读写和 amd64 重启操作 |
| 机器扫描的 41 处 eprintln 宏与一处跟踪输出 | [共享诊断接口](../../crates/trames-shared/src/diagnostics.rs) 与[迁移工具](../../tests/abi/kernel-std/src/main.rs) | Hosted 继续调用标准宏，跟踪每行只锁定一次 stderr。裸内核在独立内存里保存诊断，按序号提取。不会写用户终端、进程 fd 2 或 /dev/kmsg |

裸目标的调试历史保留 64 条，每条 384 字节。格式化在申请槽之前完成，槽冲突直接放弃，覆盖和放弃计入丢失数，截断标记保留完整 UTF-8 前缀。提取回调在释放槽后执行。缓冲区容量只影响调试历史。通用调度器与完整 Guest 产品尚未接通，本轮以裸链接事务验证公共接口。

## 默认行为对照

用同一份 AArch64 静态 `tests/fixtures/cpu-memory.S` 运行一百万次循环，共约一千三百万条指令。原生 Linux 输出 `cpu-memory-ok` 并退出 0。旧版 `a1fd5c61` 的 trames-run 默认返回 125 并报告超出一千万条，显式指定一千五百万条成功。新版在 1、4、12 个执行槽分别检查默认、有显式上限、关闭跟踪的结果。默认和显式一千五百万条均退出 0，启用跟踪时 stdout 和 stderr 与旧版成功运行逐字节一致。显式一千万条仍返回 125。未开跟踪时 stderr 为空。对无限循环，调用方应按自身需求选择外部超时或精确预算。

## 验证

- Apple 和 Linux 的九库主测试分别通过 3,294 和 3,333 项，各忽略 9 项。剔除独立子进程重复打印的汇总。解释器兼容性通过 638 项，忽略 7 项。原 Session 跟踪测试随源码移到 kernel 库，已在两端执行。未重跑全套 gVisor。
- 机械工具 8 项通过。扫描 1,048 个文件，显式 std 从 2,354 降至 2,316 处。Linux amd64 编译图对应的普通库候选从 734 降至 722 处，含 561 处同步。stderr、标准宏和 Write 留在 Hosted 适配器。执行边界、格式和裸 shared 的 Clippy 通过。
- [链接事务](../../tests/abi/kernel-link/src/main.rs)核对无限额、挂起只写一次、唤醒后保留原调用、负返回值、延迟输出和普通格式化宏。AArch64 和 x86-64 分别检查 122,382 和 138,248 条指令，仅退出测试时调用 Linux，分别在 Linux ARM64 和 WSL2 x86-64 执行通过。裸 shared 单测 20 项通过，含并发计数、冲突、递归及 UTF-8 截断。
- Hosted HVF 撤销 1 项，KVM 硬件与撤销 9 项通过。Linux x86-64 的 11 库与测试编译通过。shared、memory、elf 另做 Windows、iOS、Android 交叉检查。Windows Dev 仅执行裸验证程序，未在 Windows 原生重编整套 Runtime，未复测 WHPX。
- 本批没有测量端到端性能，不能据此推断浏览器响应或 VM exit 改善。仍待处理 ELF 读取路径的 256 MiB 文件上限。Linux 可执行带有 32 GiB 稀疏尾部的 memfd，旧版 Hosted 的 execveat 返回 EFBIG。
