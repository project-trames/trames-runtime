# FD 表、编号复用与原对象身份

2026-12-13 · Runtime `14c803a9` · [通用内核 M3](../roadmap/trames-kernel-tramix-20261213.md#8-开发顺序)

## 部署边界

Hosted 的 trames-kernel 依赖 trames-vfs，VFS 不能反向依赖内核。两者现在直接依赖同一个[文件表模块](../../crates/trames-kernel-files/src/lib.rs)。该模块只使用 core 和 alloc，内核通过 `trames_kernel::files` 导出。[构建检查](../../scripts/check-execution-boundaries.py)要求这个模块无其他依赖，且两个裸机目标的内核普通与构建依赖图仅含内核、执行契约和文件表三个包。

每张表各自管理稀疏区间和已发布的槽位。一次预留可包含一个或两个编号，容量不足时不占用任何编号。等待期间保留原表引用和不可复制的预留凭据，完成或撤销时才重新取得表锁。fork 复制可见槽位，沿用原打开文件描述，独立保存 FD_CLOEXEC 和槽位身份。子表看不到父表尚未发布的预留。

[Hosted 适配](../../crates/trames-vfs/src/fd_table.rs)继续负责原有表锁、持有者计数和文件资源。接收 SCM_RIGHTS 时，先准备文件对象，再在同一临界区选取并安装可容纳的前缀。未接收的对象在解锁后释放。执行时关闭先在表内摘下选中的对象，再解锁处理记录锁和关闭回调。表操作可能分配内存，Guest 接入时不能直接套用禁止缺页的短锁。

## 修改前已复现的四项回归

| 操作交错 | 旧行为 | 新行为 |
|---|---|---|
| 管道预留 3、4，随后 close_all 和 dup | dup 返回 3，撞上未发布的管道 | dup 返回 5，原管道发布后仍可收发 |
| io_uring 在私有视图操作时，另一执行者打开 eventfd | 两边都返回 4，后发布的覆盖先前文件 | 先预留原表的编号，两边读取各自的计数 7 和 9 |
| 接收者已释放最后一个表引用，迟到的 Unix 消息携带 FD | 仍安装 FD 0 | 返回空列表并报告截断 |
| 图像适配器在文件表退休后发布图像 | 仍安装 FD 0 | 返回 EBADF，释放未安装的图像 |

回归见[文件表用例](../../crates/trames-vfs/src/fd_table.rs)和[图像用例](../../crates/trames-vfs/src/native_images.rs)。另外，Session 的阻塞 FIFO 恢复与取消现在持有原 FifoOpen。用例在等待期间关闭 FD 并装入 eventfd，随后无论完成还是取消，替代文件均保持可读。[通用层用例](../../crates/trames-kernel-files/src/tests.rs)也覆盖了同一打开文件描述重新装回原编号的情况，旧槽位的清理不能移除新槽位。

## 验证

| ARM64 宿主 | 独立文件表 | VFS 默认配置 | VFS amd64 配置定向 | Session 不重复用例 |
|---|---:|---:|---:|---:|
| macOS | 7 | 1,296 | 149 | 86 |
| Linux | 7 | 1,296 | 149 | 86 |

两边的 VFS 默认配置另有两项默认忽略的 iOS 数据生成器。amd64 列在 ARM64 上验证用户 ABI。Linux 关闭 Hosted 的内核两种 ABI 各通过 38 项。格式、文件表与 VFS、Session 的 Clippy、两个裸机目标构建和桌面及 iOS 产品依赖边界检查均通过。

**Session 首轮各有一项失败。** 通过名单包含复测结果。下列复测沿用原测试二进制和断言，没有修改失败测试。对照使用上一批的二进制，未能稳定复现，原因仍未确定。

- macOS 的 `complete_task_proc_memory_family_and_uring_use_original_resources_without_host_statistics` 完成了读写和队列检查，最后报告 1 次 VM 检查点，预期 0。单独复测当前版本 60 次、旧版 40 次通过。四进程并发对照中新旧各 48 次通过。
- Linux 的 `entropy_fd_controls_preserve_access_and_policy_without_owner_fallback` 有一个任务停在复制返回值的指令前，x0 已为预期的 -25，x19 仍为 0。单独复测当前版本 30 次通过，四进程并发对照中新旧各 24 次通过。

新增本地依赖使 Cargo.lock 变更，旧 Guest CLI 来源校验随之失效。用项目脚本按两种架构重新生成并校验开发缓存。iOS ARM64 以及 Android ARM64 的 JIT 与解释器构建检查通过，Android 特性选择检查通过。没有替换用户环境，也没有测量 WHPX 与浏览器性能。
