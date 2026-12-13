# futex 唤醒交付

[通用内核计划](../roadmap/trames-kernel-tramix-20261213.md#6-任务与系统调用) · 代码 `2ce52f42`

内核在选中等待者、释放桶锁后，将 waitv 成员还原为原始票据，取得最新目标并释放票据锁，再按目标首次出现的顺序通知。计数使用已选中的等待者和移动数。单次唤醒直接通知，广播复用原列表存放第一组，其余目标按 Arc 分配地址索引。各组内部保留原顺序。过期、未绑定和未接收的原始票据交由执行器重新放入就绪路径。Hosted 仅连接执行器与就绪通知。

定向测试覆盖 128 张同目标票据复用原缓冲、通知内重新绑定，以及 32 个值相同但身份不同的执行器、过期、拒绝和未绑定目标。独立程序验证 16 人广播只回调一次且交付不消耗测试堆，waitv 第二成员获胜后拒绝交付时只返回原始票据。Linux ARM64 原生和 QEMU 用户态 amd64 执行通过，指令检查分别覆盖 43,943 和 52,455 条指令。

取 `4528d042` 与本次的队列和 Hosted 交付代码，用优化构建、无分配的接收回调和计数分配器，对比选中之后到回调完成的 alloc 和 realloc 次数。等待注册和唤醒选择不计入。每轮从新票据开始。macOS 预热列在计数前对每张票据做一次交付目标查询。

| 票据数 | 执行器数 | Linux ARM64 | macOS ARM64 首次 | macOS ARM64 预热 |
|---:|---:|---:|---:|---:|
| 1 | 1 | 0 → 0 | 1 → 1 | 0 → 0 |
| 16 | 1 | 5 → 0 | 21 → 16 | 5 → 0 |
| 128 | 1 | 8 → 0 | 136 → 128 | 8 → 0 |
| 1024 | 1 | 11 → 0 | 1035 → 1024 | 11 → 0 |
| 128 | 2 | 13 → 7 | 141 → 135 | 13 → 7 |
| 128 | 32 | 68 → 40 | 196 → 168 | 68 → 40 |

macOS 在 128 个新建标准库 Mutex 上逐个加锁，首次 128 次分配，第二次 0 次。结果只覆盖本机工具链与交付阶段，未包含真实调度耗时或浏览器负载。

```sh
cargo test --offline --locked -p trames-kernel --lib --no-default-features -- futex:: sync::
cargo test --offline --locked -p trames-kernel --lib -- futex:: sync::
cargo test --offline --locked -p trames-kernel --lib --features guest-amd64 -- futex:: sync::
python3 scripts/check-execution-boundaries.py --freestanding --instructions
```

macOS 和 Linux ARM64 各通过 18 项无默认特性、18 项默认 Hosted、18 项 amd64 Guest ABI 内核定向测试，另各通过 76 项解释器集成。逐项核对名称与次数。格式、边界、两种 ABI 的内核库 Clippy、iOS ARM64、Android ARM64 两种配置与特性检查通过。
