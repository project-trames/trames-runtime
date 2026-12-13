# ARM64 向量和矩阵恢复

[通用内核计划](../roadmap/trames-kernel-tramix-20261213.md#6-任务与系统调用) · 代码 `e8418a55`

通用内核的 VectorRestore 处理 FPSIMD、SVE、TPIDR2、ZA 与 ZT。扫描器保存当前偏移、范围、扩展位置和识别到的记录地址。读第二个 32 位字段遇到等待时，保留第一个字段的值或永久错误。即使第一项读取失败也要尝试第二项，保持既有错误顺序。恢复时直接从当前字段继续，消除了从头遍历已缓存记录的开销。

测试在含 8,192 条 ESR 记录的扩展区注入 128 次等待，逐字段检查已完成读取的次数。另一项在第一字段出错后令第二字段暂停再恢复，检查永久错误不丢失。

独立程序在 0x1fa0 开始恢复 4,096 字节 ZA，读完前 96 字节后在 0x2000 暂停。修改已读前缀并禁止重读前面的地址，恢复后逐字节检查 ZA、64 字节 ZT 并核对 TPIDR2 和 SVCR。Linux ARM64 原生和 QEMU 用户态 amd64 各执行通过，指令检查分别覆盖 27,512 和 29,849 条指令。用户栈由数组模拟，未执行硬件 SME 指令或进入特权 Guest。

```sh
cargo test --offline --locked -p trames-kernel --lib --no-default-features -- signal:: user_access:: copy_tests::
cargo test --offline --locked -p trames-kernel --lib -- signal:: user_access:: copy_tests::
cargo test --offline --locked -p trames-kernel --lib --features guest-amd64 -- signal:: user_access:: copy_tests::
python3 scripts/check-execution-boundaries.py --freestanding --instructions
```

macOS 和 Linux ARM64 各通过 17 项无默认特性、138 项默认 Hosted、118 项 amd64 Guest ABI 内核定向测试，另各通过 100 项解释器集成。逐项核对名称与次数。格式、边界、两种 ABI 的内核库 Clippy、iOS ARM64、Android ARM64 两种配置与特性检查通过。
