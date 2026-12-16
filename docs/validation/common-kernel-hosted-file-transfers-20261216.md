# 文件传输、路径恢复与 Overlay 复制

[通用内核计划](../roadmap/trames-kernel-tramix-20261213.md#guest-内核同步与互斥锁) · 2026-12-16

代码提交 `604abc53`，第 359 批。

## 实现

- copy_file_range、sendfile、splice、tee 从 Linux 入口到通用 VFS 使用唯一拥有的传输状态。FileCommand 不再实现 Clone，两个传输变体从共享互斥锁改为 Box。FUSE 写回只保存可延迟的读、写和分配参数。外部 Rust 调用方如果直接构造这些变体，也需要更新构造方式。
- 传输取消沿用原有已写字节、管道预留和文件偏移结算逻辑。仍有守护进程请求时，由原请求持有取消资源直到终态。普通完成无需另建一份取消记录的堆分配。
- 路径解析、打开、截断、命名空间、扩展属性及 FUSE 重试共用短锁交接已准备的操作。捕获路径、分配内存、登记描述符和释放旧资源在锁外进行。
- Overlay 复制进度仍按原 inode 共享。只在首次登记时捕获调用方资源，登记竞争失败者不执行文件操作。Guest 竞争者用原来的资源等待协议保留进度并交还执行槽。成功安装与标脏同时发布，取消与完成校验原对象身份。检查点只清除已处理的标记，保留准备清单后出现的并发写入。

## 验证

- macOS 和 ARM64 Linux 各 335 项通过，包括 133 项文件、路径与 Overlay 测试，160 项 FUSE 相关补充测试及 42 项 Linux 调用测试。按测试名去重。覆盖 fd 复用、短写、取消、管道前缀、布局等待、设备背压、共享复制与延迟写回。Windows x86_64 MSVC 的 trames-vfs 和 trames-linux 交叉检查通过。
- 无标准库探针直接链接 Overlay 生产登记逻辑，用固定交错覆盖竞争、迟到撤销、重试与提交期间的新变更。ARM64 Linux 返回 arm-probe-result=0，Windows Dev WSL2 返回 x86-link-ok。分别检查 507715 与 525664 条指令，只有测试出口进入 Linux。工程边界检查通过。
- 两架构无标准库 VFS 编译从 67 个文件 129 条错误降到 64 个文件 119 条。file_work、file_ops、open_ops、path_queries 和 overlay/copy_up 共消除 10 处直接 std 依赖。

## 范围

完整无标准库 VFS 尚未编通。Overlay 目录元数据、inode 借用及同步宿主入口仍有迁移工作。独立探针未运行完整文件系统或多 vCPU 工作负载。Hosted 构建保留既有 IoTask 的 Sync 递归推导警告。
