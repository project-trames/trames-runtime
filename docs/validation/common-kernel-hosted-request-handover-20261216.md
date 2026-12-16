# 通用内核请求交接与共享文件系统初始化

[通用内核计划](../roadmap/trames-kernel-tramix-20261213.md#guest-内核同步与互斥锁) · 2026-12-16

代码提交 `59eaff20`，第 367 批。

## 生产调用

- [FileResult](../../crates/trames-linux/src/direct/file.rs) 保留已接收的文件操作、取消状态和延迟释放额度。完成时一起移出结果和通知链，随后再处理 FUSE 释放、回调和就绪通知。通知节点在进入临界区前准备，追加和取出整条队列只改链表指针。两种部署都在恢复前订阅并复查。Hosted 额外唤醒原宿主线程。
- 已接收的文件输入、套接字路径请求、Unix 消息缺页、AIO 资源上下文、初始本地通道、Binder 映射、FUSE 单页与批量读取回包、通知重试及终端输出共用对象级所有权转移。AIO 只在临界区内保留来源引用，离开后再进入原资源域。写回完成先发布结果再唤醒。
- [exec 重试](../../crates/trames-session/src/process_exec.rs) 使用 [RetrySlot](../../crates/trames-shared/src/state.rs)。保留等待对象后，在锁外查询外部资源。回来时只领取同一次登记的请求，另一个执行者已取走或重新提交时放弃本次领取。最终 CPU 映像用独立分配的对象交接，短锁内只移动指针。
- [SharedRamFs](../../crates/trames-vfs/src/mounts.rs) 用于 fusectl、debugfs 及 IPC 命名空间的 mqueue。每个共享文件系统仅预留一次设备编号。并发建树或首次构建失败后重试复用此编号，仅发布一个根。独立 ramfs 挂载仍各自分配。未改变原队列限额与设备编号范围。

## 验证

- Mac、Linux 各通过重试竞争 1 项、Linux 调用层 251 项、Binder、Unix IPC 与 FUSE 431 项。保留已有的手动订阅开销对比跳过项。文件完成新增回归覆盖延迟释放、重复取消、8 个按顺序执行的通知及回调内再注册。
- 统一设备编号预留后，两端分别定向复验 329 项挂载、命名空间、消息队列及 FUSE 用例，含注入初始化失败后 8 个线程同时建树。两组有重叠，不累加报告。
- Mac、Linux 的 Hosted Session 检查通过，仍有原有的 `run_queue::Epoch<C>: Sync` 编译器递归深度警告。Mac 的 kernel-conformance 通过 17 项，涵盖脚本和动态加载器等待、取消映像、终端部分输出、AIO 退出。Windows x86_64 MSVC 交叉检查 VFS、Linux 调用层通过。执行边界检查通过。
- 两个 [裸目标探针](../../tests/abi/kernel-link/src/main.rs) 链接通过。ARM64 检查 541,176 条指令，x86_64 检查 556,617 条，只有测试退出进入 Linux。分别在 ARM64 Linux 和 Windows Dev WSL2 执行通过。探针验证重试期间恢复本地抢占、重入替换、未就绪保留和单次取回，未运行完整 Guest。

## 仍在 P1

两个裸目标 VFS 的直接编译诊断各从 76 条降到 48 个文件的 73 条，消除的是 ipc.rs 两处和 fuse/control.rs 一处 std 依赖。原地迁移的内核仍未完整链接。需要跨资源查询或访存的 FileWork、FileCheckpoint、输出复制游标等还保留旧锁，不能直接放在禁止抢占的临界区。Guest 的短锁仍需评估持锁 vCPU 被抢占时的竞争。此批没有新增 Guest 语义分支，原有独立 Guest 文件对象仍待同一 VFS 实际接管后删除。
