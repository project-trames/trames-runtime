# VFS 与 Linux 兼容层共享初始化

[通用内核计划](../roadmap/trames-kernel-tramix-20261213.md#guest-内核同步与互斥锁) · 2026-12-16

代码提交 `651a33b0`，第 344 批。

## 实现

- 将 VFS 与 trames-linux 中全部 218 处 OnceLock 引用统一迁入 trames-shared 的 Published。保留单线程的 OnceCell。Hosted 使用标准库的初始化协议。Guest 在关抢占区外准备候选值，只在短临界区发布。新接口区分本次是否成功安装，也支持独占修改与克隆快照。
- OFD 字节范围锁随实际打开描述关闭。flock 的进程内键绑定到稳定的 Arc 租约，未发布的候选项不会释放生效的锁。FUSE 先发布可等待结果，仅由成功安装者提交同步作业。缓存填充依据真正的发布结果更新页面。io_uring 使用原等待表的锁保护首次创建，避免重复析构撤销等待。
- Unix 数据报目标与 SCM_RIGHTS 发送快照统一使用同一接口。exec 通过通用 CpuMemory 方法读取参数指针和字符串，修正 Windows 原生检查发现的 amd64 视图编译错误。

## 验证

- macOS 与 Linux 各通过 4 项 Hosted 和 5 项无默认特性发布测试、429 项 VFS 测试、265 项 Linux 兼容层测试。包含八路发布竞争、落选锁对象释放和并发 FUSE 回写共用一个任务。原有手动订阅成本基准各忽略 1 项。
- macOS、Linux、Windows 原生 Session 检查通过，Windows 使用 guest-amd64，另通过 370 项 VFS 定向测试，覆盖上批显示和设备实现。Session 的自动 trait 递归深度仍有编译器警告。执行边界检查通过。
- 两个裸目标分别剩 294 条 VFS 编译错误。错误数只反映编译阶段，无法用于估算完整度。共享对象发布可以独立测试，完整 Guest 仍需迁移存储、设备及对象锁。
