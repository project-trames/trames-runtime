# 信号处理程序入口与 rseq

[通用内核计划](../roadmap/trames-kernel-tramix-20261213.md#6-任务与系统调用) · 代码 `9310c63e`

HandlerEntry 拥有已选信号、原始布局上限、rseq 进度、已修正的中断位置和预构造结果。rseq 完成后才报告布局错误或开始写用户帧。完成后交回原帧，等待后从已完成的页边界继续。Hosted 将当前用户内存视图、部分 PC 和最终寄存器状态接回原执行槽。

ARM64 从栈顶检查减法再向下对齐，amd64 已校验完整帧范围。共用写帧循环只推进成功的片段，等待对象无需可复制。默认返回跳板取自接受信号时的地址空间布局。测试在帧写入暂停后替换视图上限，验证 x30 仍指向原跳板。

独立程序注册 rseq 后，在 0x1000 暂停读取跨页描述符并修改已读前缀。随后在 0x404 暂停线程本地存储，检查 PC 已从 0x4012 修正为 0x1080，帧仍未写入。最后在 0x2000 暂停帧写入，验证已写的 TLS 和帧前缀不会被重复写入。通过 amd64 信号返回核对恢复后的 RIP、屏蔽字与向量。Linux ARM64 原生和 QEMU 用户态 amd64 执行通过，指令检查分别覆盖 33,173 和 35,588 条指令。用户地址由测试数组提供。

```sh
cargo test --offline --locked -p trames-kernel --lib --no-default-features -- signal:: rseq:: user_access:: copy_tests::
cargo test --offline --locked -p trames-kernel --lib -- signal:: rseq:: user_access:: copy_tests::
cargo test --offline --locked -p trames-kernel --lib --features guest-amd64 -- signal:: rseq:: user_access:: copy_tests::
python3 scripts/check-execution-boundaries.py --freestanding --instructions
```

macOS 和 Linux ARM64 各通过 23 项无默认特性、152 项默认 Hosted、131 项 amd64 Guest ABI 内核定向测试，另各通过 100 项解释器集成。逐项核对名称与次数。格式、边界、两种 ABI 的内核库 Clippy、iOS ARM64、Android ARM64 两种配置与特性检查通过。
