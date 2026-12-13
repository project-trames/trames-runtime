# 信号处置表与 exec

[通用内核计划](../roadmap/trames-kernel-tramix-20261213.md#6-任务与系统调用) · 代码 `55c456dd`

Linux ARM64 进程用 rt_sigaction 设置 10 号信号为忽略、12 号信号为自定义处理器，执行自身后查询。信号仅设置和查询，不触发。第一次使用 flags 0x10000000 和 mask 0x10，第二次设置如下。两次 exec 后均只保留忽略语义。

| 信号 | exec 前 handler / flags / restorer / mask，十六进制 | exec 后 |
|---|---|---|
| 10 | 1 / 14000000 / 1000 / 10 | 1 / 0 / 0 / 0 |
| 12 | 4000 / 14000000 / 1000 / 10 | 0 / 0 / 0 / 0 |

旧版回归测试中 17 号信号保留了 flags 0x80000000、restorer 0x1000 和 mask 2。修复后新映像清除三者，同时保留原表及共享它的其他任务。未执行原生 amd64 内核对照。

Sighand 通过对象级 Lock 管理同一处置表。共享者使用原表，fork 在原锁内取得快照，解锁后分配新表。一次性处理器只在实际取得记录后重置。四个共享者争用两条实时信号，只有一个取得处理器，剩余记录仍可读取。构造信号帧失败时，在处置表锁内完成必要的屏蔽字更新，释放任务上下文再入队，所有这些锁释放后通知。Hosted 继续处理用户地址和就绪回调。

```sh
cargo test --offline --locked -p trames-kernel --lib --no-default-features -- signal::
cargo test --offline --locked -p trames-kernel --lib -- signal::
cargo test --offline --locked -p trames-kernel --lib --features guest-amd64 -- signal::
python3 scripts/check-execution-boundaries.py --freestanding --instructions
```

macOS、Linux ARM64 各通过 14 项无默认特性、135 项默认 Hosted、115 项 amd64 Guest ABI 的信号测试和 82 项解释器集成测试。格式、依赖边界、相关库 Clippy、iOS ARM64、Android ARM64 两种配置及特性检查通过。独立 ELF 加入共享、fork、一次性处理器领取及 exec，ARM64 原生和 QEMU 用户态 amd64 执行通过。指令检查分别覆盖 14,263 和 17,721 条指令。尚未验证 VM 内特权入口和调度。
