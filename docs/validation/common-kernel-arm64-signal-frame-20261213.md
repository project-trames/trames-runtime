# ARM64 信号帧与标量恢复

[通用内核计划](../roadmap/trames-kernel-tramix-20261213.md#6-任务与系统调用) · 代码 `9373d1c2`

通用内核为 AArch64 构造信号帧，携带备用栈、保存的屏蔽字、通用寄存器、FPSIMD、TPIDR2、流式 SVE、ZA 和 ZT。小记录留在固定帧，超出空间时保留 EXTRA 描述符和连续扩展区。先按配置和活动状态计算最终大小，检查栈边界，再把记录写入同一块清零的帧缓冲区。省去了原扩展记录 Vec 的增长和最后一次整块复制。仅支持既有 SME 配置的 16、32、64 字节向量长度。

分别提取上一批的扩展记录构造函数和本批的布局写入逻辑。交叉组合三种向量长度、四种 SVCR 活动状态、两种 SME2 配置和 256 组寄存器内容。macOS 和 Linux ARM64 各 6,144 组扩展记录逐字节相同，最大记录区 6,432 字节。这里没有比较完整应用耗时。

标量恢复保留原始帧地址、下一项编号和永久错误状态。屏蔽字成功导入后立即发布。普通寄存器永久读取失败时写零并继续其余项，遇到分页等待时保留该项重试。Hosted 适配实际用户内存、任务掩码与失败结果。

独立测试生成 7,600 字节的活动 SME2 帧，核对 ZA 和 ZT 区末尾内容、入口 PC 和 TPIDR2。恢复 x2 时注入等待并修改已读的 x1 字节，继续时禁止读取早先字段，核对只发布一次屏蔽字并恢复原 PC、SP 和 x1。Linux ARM64 原生和 QEMU 用户态 amd64 各执行通过，指令检查分别覆盖 23,959 和 26,120 条指令。使用数组模拟用户栈，未执行硬件 SME 指令，扩展寄存器的恢复仍在 Hosted。

```sh
cargo test --offline --locked -p trames-kernel --lib --no-default-features -- signal:: user_access:: copy_tests::
cargo test --offline --locked -p trames-kernel --lib -- signal:: user_access:: copy_tests::
cargo test --offline --locked -p trames-kernel --lib --features guest-amd64 -- signal:: user_access:: copy_tests::
python3 scripts/check-execution-boundaries.py --freestanding --instructions
```

macOS 和 Linux ARM64 各通过 15 项无默认特性、136 项默认 Hosted、116 项 amd64 Guest ABI 内核定向测试，另各通过 100 项解释器集成。逐项核对名称与次数。格式、边界、两种 ABI 的内核库 Clippy、iOS ARM64、Android ARM64 两种配置与特性检查通过。
