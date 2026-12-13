# 通用内核独立链接与执行

[通用内核计划](../roadmap/trames-kernel-tramix-20261213.md#8-开发顺序) · 代码 `5860771b`

## 复现

在 Runtime 根目录安装两个 Rust 目标。附加指令检查使用工具链的 llvm-tools-preview。已有边界检查加上 `--freestanding` 就会构建最终 ELF，普通依赖检查仍然无需交叉编译工具。

```sh
rustup target add aarch64-unknown-none-softfloat x86_64-unknown-none
rustup component add llvm-tools-preview
python3 scripts/check-execution-boundaries.py --freestanding --instructions
```

同架构 Linux 可追加 `--run-native`。也可以把这次生成的两份 ELF 带到 ARM64 Linux 执行。

```sh
target/aarch64-unknown-none-softfloat/release/trames-kernel-link
qemu-x86_64 -strace target/x86_64-unknown-none/release/trames-kernel-link
```

[链接检查](../../tests/abi/kernel-link/check.py)使用当前锁文件、Cargo 报告的实际构建产物和 ThinLTO，限制依赖闭包为 execution、kernel、kernel-files 和 kernel-net。核对 ELF 架构、静态链接、入口所在段和段权限。指令筛查覆盖最终链接的代码和编译器内建函数，检查未解析符号、可识别的浮点和向量寄存器、未知指令和额外的宿主调用。两个架构各用 5 组修改后的 ELF 头或段表、3 组构造的异常反汇编验证拒绝路径。

## 单次事务

[测试入口](../../tests/abi/kernel-link/src/main.rs)使用 128 KiB 一次性内存池、调用方提供的栈和单线程借用检查。分配任务身份和文件描述符，向 Unix 通道发送字节与一个整数标记。模拟互斥锁竞争，登记等待、确认睡眠、交接一次并恢复读取。检查短读只交付一次标记、剩余字节和编号释放。amd64 附加 FS 基址设置、跨页标量写入、模拟缺页和恢复，等待期间改变基址后仍须写回原值。

| 目标 | 执行环境 | 结果 | 反汇编筛查指令数 |
|---|---|---:|---:|
| aarch64-unknown-none-softfloat | Linux ARM64 原生 | 25/25 | 8,688 |
| x86_64-unknown-none | Linux ARM64 上的 QEMU 用户态 | 25/25 | 11,805 |

macOS 构建与 Linux 执行文件 SHA-256 一致。两个目标均未发现筛查范围内的浮点或向量指令。原生 strace 与 QEMU 系统调用跟踪均只看到程序通过 exit(0) 报告结果。此批只改验证工具，复用上一批未变的产品行为与移动端构建结果。

测试没有创建特权地址空间、启动真实调度器、执行并发 vCPU、安装真实描述符或接入产品资源。单线程借用检查不能替代 Guest 的短锁与抢占控制。反汇编筛查不能证明任何未来链接映像都安全。M3 仍需完成宿主资源解耦和产品行为验收。
