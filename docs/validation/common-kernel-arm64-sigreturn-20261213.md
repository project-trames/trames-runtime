# ARM64 信号返回

[通用内核计划](../roadmap/trames-kernel-tramix-20261213.md#6-任务与系统调用) · 代码 `3c200296`

ARM64 返回统一为标量、向量、备用栈和完成四个阶段。同步返回和可暂停返回都保留原始用户帧地址，用于 SP 已恢复后的读操作。Hosted 继续用内存提供方的定长读取接口恢复 8 字节寄存器，发布已接受的屏蔽字，并把页等待转交原执行器。备用栈使用 24 字节内联缓冲和分页游标，移除通用的读写回放缓存。读失败时保留已恢复状态，完整读入时沿用既有备用栈更新规则，只在最后一次成功时减少帧深度。

针对跨页备用栈，将用户帧移到 0x1ff60，读取 0x1fff0 起始的前 16 字节后在 0x20000 暂停。此时 PC 和 SP 已恢复，帧深度仍为 1。覆盖前 16 字节再继续，记录到唯一一次对 0x20000 的读取，备用栈与原值一致，帧深度为 0。

独立程序连续在 x2、ZA 第二页和备用栈暂停，同一返回操作验证屏蔽字只发布一次、已读前缀不回退、寄存器与矩阵完整。Linux ARM64 原生和 QEMU 用户态 amd64 两端执行通过。指令检查分别覆盖 32,059 和 34,694 条指令。合成内存与普通用户态执行未覆盖硬件陷阱入口。

```sh
cargo test --offline --locked -p trames-kernel --lib --no-default-features -- signal:: user_access:: copy_tests::
cargo test --offline --locked -p trames-kernel --lib -- signal:: user_access:: copy_tests::
cargo test --offline --locked -p trames-kernel --lib --features guest-amd64 -- signal:: user_access:: copy_tests::
python3 scripts/check-execution-boundaries.py --freestanding --instructions
```

macOS 和 Linux ARM64 各通过 19 项无默认特性、142 项默认 Hosted、121 项 amd64 Guest ABI 内核定向测试，另各通过 100 项解释器集成。逐项核对名称与次数。格式、边界、两种 ABI 的内核库 Clippy、iOS ARM64、Android ARM64 两种配置与特性检查通过。
