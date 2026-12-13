# 文件锁、等待图和重复恢复

2026-12-13 · Runtime `684070f3` · [通用内核 M3](../roadmap/trames-kernel-tramix-20261213.md#8-开发顺序)

## 两个与恢复有关的错误

执行器的多个快照可能持有同一份等待。旧实现只在最后一个快照销毁时移除等待关系。请求已经成功，随后释放锁并由其他进程取得时，仍存活的旧快照会把新持有者算成阻塞者。

[回归测试](../../crates/trames-vfs/src/lock_wait_tests.rs)改动前分别观察到反向等待误报 EDEADLK、重复恢复旧请求返回 EAGAIN。现在[同一个请求](../../crates/trames-kernel-files/src/locks/wait.rs)共享一份完成状态。在原 inode 的互斥范围内复查结果，成功和终止错误都只提交一次。发生冲突时仍可重试。已完成的请求不再提供等待边，重复恢复只返回已有结果。最后一个快照释放时移除弱引用。

## 三个范围错误

在 Linux ARM64 7.0.0-44-generic 上运行 [原生对照脚本](../../tests/abi/linux-lock-ranges.py)。同一临时文件打开两次，第一次通过 F_OFD_SETLK 加写锁，第二次通过 F_GETLK 查询冲突。文件长 10 字节，M 为 INT64_MAX。

| 请求 | 原生 Linux 与修复后结果 | 修复前 |
|---|---|---|
| 从 −4 开始，长度为 1 | EINVAL | EOVERFLOW |
| 相对文件末尾偏移 M − 9，长度为 −1 | EOVERFLOW | 接受了溢出的起点 |
| 从 M 开始，长度为 1 | 长度 0，表示直到 EOF，PID 为 −1 | 内部保留了有限终点 |

原生对照还覆盖从 M − 1 开始锁两字节、从 M 开始锁两字节溢出和从 1 开始向前锁一字节。[系统调用测试](../../crates/trames-linux/src/record_locks.rs)检查了 F_GETLK 与 F_OFD_GETLK 的用户内存回写。等待快照是执行器内部行为，单独用 VFS 测试复现。

## 同步边界

- [通用文件模块](../../crates/trames-kernel-files/src/locks.rs)使用 core 与 alloc。字节区间按所有者和起点排序，二分定位要替换的部分，最多保留两个旧片段。跨所有者冲突检查和数组搬移最坏仍需线性时间。超过现有 1,024 段限制时先返回 ENOLCK，原区间保持不变。
- [Hosted 适配](../../crates/trames-vfs/src/locks.rs)保留原 OFD、按 inode 互斥及解锁后通知。普通加锁不访问全局等待图。POSIX 阻塞请求把查环与登记放进同一事务，检查时一次只访问一个 inode。OFD 等待不入图。[flock](../../crates/trames-vfs/src/flock.rs)转换失败也可能已经释放旧锁，需通知其他等待者。
- [模型测试](../../crates/trames-kernel-files/src/locks/tests.rs)以四个所有者的逐字节记录对照 12,000 次操作，逐次检查冲突、拆分、合并和唤醒条件。并发登记测试验证两个相互等待的 POSIX 请求中一个进入等待，另一个得到 EDEADLK。

## 验证

| ARM64 宿主 | 通用文件模块 | VFS 默认 | VFS amd64 定向 | trames-linux 默认定向 | trames-linux amd64 定向 | Session 去重后 |
|---|---:|---:|---:|---:|---:|---:|
| Linux | 21 | 1,306 | 69 | 11 | 13 | 14 |
| macOS | 21 | 1,306 | 69 | 11 | 13 | 14 |

逐项比较通过名单。VFS 默认测试各有一项平台专属检查，Linux 覆盖已关闭 inode 的原生 FD，macOS 覆盖时钟事件。两端均忽略两个 iOS 测试数据生成器。其余各列的名单在两端一致。Session 覆盖阻塞时交还执行槽、FD 复用、任务退出、跨 worker 的 POSIX 死锁和 seccomp 检查等。

格式、执行依赖边界、通用文件模块、VFS、trames-linux 与 Session 的 Clippy 检查通过。两个无标准库目标 `aarch64-unknown-none-softfloat` 和 `x86_64-unknown-none` 通过库构建。iOS ARM64、Android ARM64 解释器与 JIT 编译检查通过，Android 特性选择检查通过。

amd64 列在 ARM64 上验证用户 ABI。Guest 的原生互斥锁与调度器接入安排在 M4，多 vCPU 竞争和唤醒延迟验证安排在 M5。本批未测量 WHPX 或 Firefox 性能。
