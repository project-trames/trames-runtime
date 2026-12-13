# amd64 信号帧与跨页恢复

[通用内核计划](../roadmap/trames-kernel-tramix-20261213.md#6-任务与系统调用) · 代码 `80392033`

异常分类使用执行层已有的访问类型。通用内核负责备用栈选择、red zone 和对齐、通用寄存器、浮点与 AVX 布局、分段写出和分阶段 sigreturn。Hosted 仍提供实际用户访存、错误与等待对象、原任务唤醒和系统调用接入。寄存器与信号屏蔽字的提交遵循原有阶段，晚到的等待不会重做此前阶段。浮点和 AVX 寄存器整组解码后才替换。

## 跨页输入

一次调用的输入片段与永久错误由通用对象持有。检查内存压力等条件时，恢复后的视图可能允许同步访问。在地址 4094 开始读取四字节，第二页暂停，切到同步视图。修复前测试看到下一次访问又从 4094 开始。修复后从 4096 继续并保留前两个字节。空缓存和无异步来源仍走直接路径。

另用计数分配器对照 `685256dd` 原 Copies::read 和本批 Inputs::read。直接提取两版读取代码，以可暂停的内存桩填充 512 字节，预热后重复命中 4,096 次。macOS 和 Linux ARM64 结果一致。页内地址 4096 的旧版分配 4,096 次，跨页地址 3840 分配 8,192 次。新版均为零。只计命中时的分配，首次读入、信号帧和任务保存仍需要存储。

## 独立执行

在静态 ELF 中用内存数组模拟用户栈。写帧时在 0x2000 暂停，修改首段后继续，检查不覆盖首段。恢复时让 AVX 高位读取暂停，检查通用寄存器和屏蔽字已生效，浮点仍属处理器上下文。修改已接受的浮点前缀，再次执行时仅允许读取剩余 256 字节。核对原浮点数据、全部高位、返回地址、返回值和帧计数。

ARM64 Linux 原生和 QEMU 用户态 amd64 均通过。指令检查分别覆盖 22,296 和 24,883 条指令。测试使用合成暂停，两种架构都处理 amd64 的内存格式。未执行硬件 SIMD 上下文切换、真实特权陷阱或 WHPX 工作负载。

```sh
cargo test --offline --locked -p trames-kernel --lib --no-default-features -- signal:: user_access:: copy_tests::
cargo test --offline --locked -p trames-kernel --lib -- signal:: user_access:: copy_tests::
cargo test --offline --locked -p trames-kernel --lib --features guest-amd64 -- signal:: user_access:: copy_tests::
python3 scripts/check-execution-boundaries.py --freestanding --instructions
```

macOS 和 Linux ARM64 各通过 15 项无默认特性、136 项默认 Hosted 和 116 项 amd64 Guest ABI 定向测试，另各通过 100 项解释器集成测试。按名称和次数核对。格式、执行边界、两套 ABI 的内核库 Clippy、iOS ARM64、Android ARM64 两种配置及特性检查通过。
