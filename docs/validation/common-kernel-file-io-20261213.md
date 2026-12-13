# 文件范围、复制限额和短写恢复

2026-12-13 · Runtime `ce2be5e2` · [通用内核 M3](../roadmap/trames-kernel-tramix-20261213.md#8-开发顺序)

## Linux 原生对照

在 Linux ARM64 7.0.0-44-generic 上运行 `python3 tests/abi/linux-file-range.py`。[脚本](../../tests/abi/linux-file-range.py)只调整自身的软限制，使用两个临时文件，记录返回值和收到的 SIGXFSZ 次数。源文件为 1 MiB 加 4 KiB，目标从空文件开始，RLIMIT_FSIZE 设为 1 MiB。

| 调用 | 原生结果 | SIGXFSZ |
|---|---|---:|
| pread 从 INT64_MAX − 2 读取 8 字节 | EINVAL | 0 |
| copy_file_range 请求全部数据 | 1,048,576 字节，两端偏移均为 1,048,576 | 0 |
| 从当前位置再复制 1 字节 | EFBIG | 1 |
| 目标位于上限，源位于 EOF，分别请求 0 和 2 字节 | 均为 EFBIG | 各 1 |
| 同一文件请求 6 字节，目标仅剩 2 字节，截短后不再重叠 | 2 字节 | 0 |
| 同一文件截短后仍有重叠 | EINVAL | 0 |
| sendfile 从头请求全部数据 | 1,048,576 字节 | 1 |

最后一行只记录此内核和文件系统上的观测。sendfile 可能经过多次内部传输，脚本不把该信号次数当成所有文件系统的固定要求。

## 迁移与回归

[通用文件模块](../../crates/trames-kernel-files/src/io.rs)处理有符号读写范围、复制时两端无符号加法溢出、目标可写长度和同文件重叠。copy_file_range 在分块前应用目标限额，再按源 EOF 缩短，最后检查有效区间。追加目标对 copy_file_range 返回 EBADF，对 sendfile 和 splice 返回 EINVAL。标志、权限和偏移都使用 Runtime 已转换的值。

- [复制测试](../../crates/trames-vfs/src/file_work_tests.rs)在改动前复现了两处偏差。复制恰好写满 1 MiB 内部块时，下一次内部写错误触发信号。源已到 EOF 时则漏报目标超限。新用例也覆盖同文件截短后解除重叠、显式偏移和共享偏移。
- [磁盘读测试](../../crates/trames-vfs/src/storage_tests.rs)在改动前复现了错误的 EOF 快速返回。现在显式和隐式读取先检查请求范围，再决定是否预留偏移。[FUSE](../../crates/trames-vfs/src/fuse/mount/file.rs)也在限制单次传输长度之前检查原请求。
- [系统调用测试](../../crates/trames-linux/src/file_calls.rs)检查目标处于上限时的信号、错误时不回写用户偏移，以及零长度复制仍需有读写权限。

[可恢复写入](../../crates/trames-vfs/src/file_work/write.rs)保留原始范围、开始时的大小限制和已经确认的字节数。首次追加采用后端实际报告的终点，恢复后只提交剩余字节。中断或后续数据错误保留成功前缀。同步写进入持久化阶段后，只有同步成功才推进原 OFD 偏移。通用状态不持有宿主锁、文件句柄、栈借用或用户指针。Hosted 适配仍管理缓冲区、文件事务、唤醒和信号投递。

## 验证

| ARM64 宿主 | 通用文件模块 | VFS 默认 | VFS amd64 定向 | trames-linux 默认定向 | trames-linux amd64 定向 | Session 去重后 |
|---|---:|---:|---:|---:|---:|---:|
| Linux | 16 | 1,301 | 560 | 44 | 46 | 10 |
| macOS | 16 | 1,301 | 559 | 44 | 46 | 10 |

两端系统调用测试的通过名单逐项一致，覆盖原始请求溢出、EOF、复制错误后用户指针与文件偏移、阻塞后恢复和短读写。VFS 默认配置各有一项平台专属测试，Linux 检查已关闭 inode 的原生 FD，macOS 检查时钟事件。amd64 的定向过滤条件包含前者。默认配置和定向配置分别忽略两个和一个 iOS 数据生成器。Session 覆盖进程限额、文件布局等待、原对象生命周期及管道背压。

通用文件模块、VFS、trames-linux 和 Session 通过 Clippy，格式与执行依赖边界检查通过。`aarch64-unknown-none-softfloat` 与 `x86_64-unknown-none` 库构建通过。iOS ARM64 编译检查通过。Android ARM64 的解释器、JIT 编译和特性选择检查通过。

amd64 列在 ARM64 上测试用户 ABI。本批未在 amd64 硬件上运行 Guest 内核，也没有测量 WHPX 和浏览器性能。
