# 信号帧恢复与取消

[通用内核计划](../roadmap/trames-kernel-tramix-20261213.md#6-任务与系统调用) · 代码 `fae27b16`

原恢复路径在任务帧锁内调用用户内存、rseq 和寄存器恢复。撤销操作在解锁后另行清除标志，替换帧的发布可能被旧操作清除。新 FrameSlot 在对象自己的短锁下取出 Box，退出临界区后推进操作，最后在锁内按原代际决定归还或完成。首次同步执行仍由原任务串行负责，无需分配和获取帧锁。首次等待在锁外装箱。只有有过等待的恢复才需要两次短临界区。

代际奇数表示已暂停或正在恢复，偶数表示空闲。锁外的宽松读取给调度器提供提示，锁内统一修改代际并发布内容。撤销使旧结果失效，避免再次阻塞或提交旧寄存器。内存已完成的读写和已发布的部分状态保持原行为。调度器仍负责同一任务执行槽的独占和首次执行与退出间的顺序。

双线程测试交错 1,024 次。一个线程在锁外保留原操作，另一线程尝试重复领取、取消并安装替换帧。旧结果在完成与再次等待间交替，每次都只可取得替换帧。另用析构回调获取短锁，覆盖撤销、完成和过时结果的释放。Hosted 通过 rseq 内存回调在重复缺页时直接撤销本任务的帧，确认缺页完成后没有复活。

独立程序用本地借用检查器验证再暂停、取消、替换与完成，Linux ARM64 原生和 QEMU 用户态 amd64 执行通过，指令检查分别覆盖 28,086 和 30,290 条指令。此处未测特权 Guest 的自旋与抢占开销。

```sh
cargo test --offline --locked -p trames-kernel --lib --no-default-features -- signal:: user_access:: copy_tests::
cargo test --offline --locked -p trames-kernel --lib -- signal:: user_access:: copy_tests::
cargo test --offline --locked -p trames-kernel --lib --features guest-amd64 -- signal:: user_access:: copy_tests::
python3 scripts/check-execution-boundaries.py --freestanding --instructions
```

macOS 和 Linux ARM64 各通过 19 项无默认特性、141 项默认 Hosted、121 项 amd64 Guest ABI 内核定向测试，另各通过 100 项解释器集成。逐项核对名称与次数。格式、边界、两种 ABI 的内核库 Clippy、iOS ARM64、Android ARM64 两种配置与特性检查通过。
