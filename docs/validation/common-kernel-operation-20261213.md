# 操作等待与挂载就绪

[通用内核计划](../roadmap/trames-kernel-tramix-20261213.md#8-开发顺序) · 代码 `a52207b9`

## 可恢复操作

通用内核的 `sync::operation` 让一份工作依次进入 Pending、Running 和 Complete。执行器在同一把对象锁下检查就绪提示并取得所有权，释放锁后再尝试资源操作。遇到竞争，尝试者交回原工作。完成只能取走一次。命名空间操作和 seccomp 安装都接入该路径，过滤器重试复用首次等待时分配的工作。

执行期间若更换唤醒目标，只保存最新目标。重新挂起时先订阅再复查，把操作放回 Pending 后再释放锁并通知。被替换的订阅在锁外释放。Hosted 使用每操作一把互斥锁，无标准库构建通过通用锁接口编译，尚未接入 Guest 调度器。

## 挂载就绪回归

基线 `01bf6264` 的 `Admin::ready` 用 try_lock 探测，拿到的瞬时守卫能让另一个观察者误以为挂载事务繁忙。探测结束时没有真实租约负责唤醒。将 `idle_admin_observers_cannot_block_each_other` 单独放回基线，四线程同时各执行 16,384 次查询。无挂载事务时，65,536 次查询中 macOS 和 Linux 分别出现 56,749 次和 55,293 次误忙。次数取决于调度，不能推算实际丢唤醒概率。

改用已有的 parking_lot 互斥锁和只读 is_locked 提示。两端误忙均为零，真实租约占用及释放后的断言通过。实际操作仍由 try_lock 或 lock 仲裁，释放后用 notify_atomic 与订阅握手。该事务锁在持有者 panic 后不再自动中毒。

## 验证

macOS 和 Linux ARM64 各通过 Hosted、无默认特性两组同步测试各 9 项，VFS 挂载、命名空间和就绪测试 121 项，解释器命名空间和策略集成测试 69 项。各组按测试名称核对。同步和 VFS 测试在 Runtime 根目录运行。

```sh
cargo test --offline --locked -p trames-kernel --lib -- sync::
cargo test --offline --locked -p trames-kernel --lib --no-default-features -- sync::
cargo test --offline --locked -p trames-vfs --lib -- mounts:: task_namespace:: namespace_work:: topology_tests:: mount_fd_tests:: readiness::
python3 scripts/check-execution-boundaries.py --freestanding --instructions
```

格式、受影响库 Clippy、两种无标准库目标链接与指令检查、iOS ARM64 及 Android ARM64 两种特性构建检查通过。未在 WHPX 或真实应用中测量延迟。
