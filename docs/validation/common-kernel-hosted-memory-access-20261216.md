# 复用原内核的用户内存访问与隔离宿主映射

[通用内核计划](../roadmap/trames-kernel-tramix-20261213.md#guest-内核同步与互斥锁) · 2026-12-16

## 原有代码与接线

| 范围 | 迁移与删除 |
| --- | --- |
| [原 Memory 读写](../../crates/trames-memory/src/raw.rs) | 生产实现移动到 [shared::memory::raw](../../crates/trames-shared/src/memory/raw.rs)。原调用点继续使用相同入口，保留原平台的保护页测试。普通复制、重叠移动、定长访问、16/32/64 位发布字都可独立裸链接 |
| [AArch64](../../guest/aarch64/memory.rs) 和 [amd64](../../guest/amd64/user.rs) | 删除 ARM 逐字节复制和 x86 独立复制汇编。用户读写、控制台、futex 读字与 TID 写回使用原始字节实现。保留页级授权、固定与别名、COW、部分成功和错误传播。比较交换保持原子操作 |
| [固定页](https://github.com/project-trames/trames-runtime/blob/829a37fa9dd5ed0467e5d172e63924bed7150bec/guest/aarch64/memory/address/pin.rs) 与 [环](https://github.com/project-trames/trames-runtime/blob/829a37fa9dd5ed0467e5d172e63924bed7150bec/guest/aarch64/memory/address/ring.rs) | 删除固定页的普通 Rust 内存复制以及 SQE 结构体直接读取。读写通过原始指针完成。两个部署从 [通用环布局](../../crates/trames-kernel-files/src/uring.rs) 选择发布字的顺序，只有 SQ tail、CQ head 读和 SQ head、CQ tail 写需要 acquire 或 release |
| [映射与权限](../../crates/trames-memory/src/mmu/mod.rs) | 普通层只传读写权限。Unix 适配持有 mprotect、可恢复的 CPU 别名和[原生操作数](../../crates/trames-memory/src/native_code/host.rs)。Windows 的三份适配合入[硬件执行时的检查路径](../../crates/trames-memory/src/mmu/checked.rs)，Windows 保留 VirtualAlloc，裸目标按单页对齐、清零和释放。文件别名导入仅在 Unix 与 Windows 提供，原页固定和硬件导出保留 |

整数镜像不触碰用户向量寄存器。AArch64 用通用寄存器成对搬运，amd64 大段用正向字符串指令。允许内核使用 SIMD 的目标延续 Hosted 的 NEON 或 SSE2 分块复制。重叠区间按地址方向处理，不建立并发用户内存的 Rust 引用。没有新增线程、锁、普通字节屏障或逐次服务调用。没有做吞吐对比。

## 实测

- macOS 与 Linux 的原 Memory、ELF、内核文件、VFS 和 Linux io_uring 定向回归分别通过 663 和 675 项，各忽略 6 项。Mac 首次 6 项套接字测试被环境拒绝，原生环境只重跑失败项并通过。Clippy 指出的负载与压力计数写法一并调整，两端各复核 18 项，相关库严格 Clippy 通过。
- 启用 native-code 的 Memory 和 ELF 交叉检查覆盖 Windows amd64、Linux amd64、Android ARM64 与 iOS ARM64。Windows 原有 native-code 配置访问了没有实现的 Unix 操作数方法。本批限定了 Unix 专有的 NativeOperand 和 NativeCodeFixups，未注册故障恢复的部署拒绝相应借用，保留硬件执行路径。未实跑 WHPX。
- [裸机检查](../../tests/abi/kernel-link/src/bytes.rs)分别在 ARM64 Linux 和 amd64 WSL2 执行。覆盖 0 至 257 字节、错位、前后重叠、同地址、保护邻字节、定长访问和发布字。原始复制不分配。直接编入硬件 RAM 适配验证 4 KiB 对齐、独立清零与持有引用期间的可用性。检查程序的单调分配器不复用释放后的地址。最终 ELF 分别检查 125255 和 141878 条指令。
- ARM64 HVF、嵌套 Linux KVM 每端通过整数与 SIMD 镜像共 22 个线程和多核场景。两端又分别通过 33 个[环与固定页场景](../../tests/abi/guest/arm_ring_pages.py)，覆盖整数、SIMD、主动覆盖向量寄存器后恢复的镜像。amd64 Linux KVM 的整数和 SSE 镜像均通过 parallel.py 和 smp.py。远端临时文件已清理。

## 当前边界

[依赖审计](../../tests/abi/kernel-std/src/graph.rs)增加了独立的 ELF 到 Memory 依赖检查。扫描器 11 项单测通过，1065 份通用源文件没有遗留已知可机械替换的 std 路径。两种裸目标的实际正常依赖为 trames-elf、trames-memory、trames-execution、trames-shared 和 hashbrown。

用 cargo check 单独检查上述生产 ELF 图，两端均进入原 Memory 并各报 92 条诊断。锁、OnceLock、Readiness、Custody 和 Admission 仍未迁移完，另有类型推导与借用错误需要复核。上面的裸链接只证明已经移入的访问原语和单独编入的 RAM 适配。整套 Memory 的页状态、地址空间和生命周期尚未在 Guest 中接通，Session 的设备依赖仍在。未重跑完整 gVisor 或应用验收。
