# rseq 注册、抢占和跨页恢复

2026-12-13 · Runtime `77e8ab95` · [通用内核 M3](../roadmap/trames-kernel-tramix-20261213.md#8-开发顺序)

[每线程注册](../../crates/trames-kernel/src/rseq.rs)通过对象短锁保护地址、长度和签名。未注册时返回用户态只读一个原子地址。接受一次恢复后，新的抢占留给下一次返回。fork 复制注册并请求重新发布，exec 清空原注册。用户内存读写期间不持有短锁。

[恢复进度](../../crates/trames-kernel/src/rseq/resume.rs)按页保存描述符和签名字节。清除临界区指针后立即保留修正后的 PC，随后逐项写 CPU 编号等字段。[注销](../../crates/trames-kernel/src/rseq/call.rs)在四项写入全部完成后才解除注册。调度器必须将未完成操作交还原任务。[Hosted 适配](../../crates/trames-kernel/src/rseq/hosted.rs)沿用原有的内存访问、页依赖和错误类型。

## 分配对照

macOS arm64 上用同一进程分别编译 `31fa58bf` 和本次实现，测试入口以 rustc opt-level=3 编译，依赖复用 debug 产物。用 System 的全局分配器包装器计数 alloc。两个已映射可读写页，异步缺页关闭，每项预热 100 次后执行 10,000 次。每轮检查返回 PC 或注册结果。

| 操作 | 原分配次数 | 本次分配次数 |
|---|---:|---:|
| 同一 CPU，无事件 | 0 | 0 |
| 抢占后恢复，临界区指针为空 | 70,000 | 0 |
| 抢占后中止临界区 | 70,000 | 0 |
| 注销并重新注册 | 10,000 | 0 |

本次测量中 Call 从 192 降到 48 字节，Resume 从 160 降到 80 字节。这组数据只覆盖同步内存上的内核操作。未测量缺页后端的分配、VM 退出次数和应用帧率。

## 行为核对

- [Linux 探针](../../tests/abi/linux-rseq.c)在 Linux ARM64 7.0.0-44-generic 运行，使用 `GLIBC_TUNABLES=glibc.pthread.rseq=0` 关闭 libc 的自动注册。核对了 12 次注册与注销结果、绑到 6 个 CPU 后的两个 CPU 字段及注销后的四个字段。只验证现有 ABI，未接入新内核的扩展注册标志。
- [通用协议测试](../../crates/trames-kernel/src/rseq/protocol_tests.rs)在描述符、签名、标志、指针清除与各输出字段前分别暂停，修改已完成的片段再恢复，验证不重读、不重写。另测等待期间再次抢占、注销中断、重复完成、继承和清空。
- macOS 和 Linux ARM64 上，无标准库默认及 guest-amd64 各 51 项通过，Hosted 分别 288 和 271 项通过。两端各 31 项 Session 定向测试通过，包含等待描述符页面和后续信号帧写入失败时保留中止 PC。
- 格式、Clippy、裸机依赖边界、iOS arm64 及 Android arm64 解释器和 JIT 编译通过。未运行移动端真机。
