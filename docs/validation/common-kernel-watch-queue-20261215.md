# 通用内核通知管道与密钥订阅

[通用内核计划](../roadmap/trames-kernel-tramix-20261213.md#guest-内核同步与互斥锁) · 2026-12-15

在[按用户计费与跨环移动](common-kernel-keyring-quota-20261215.md)基础上，`2ff037bf` 将通知管道、订阅和事件编码放入 [no_std 管道](../../crates/trames-kernel-files/src/pipe/watch.rs)与[密钥对象](../../crates/trames-kernel-files/src/keyrings/watch.rs)。Hosted 和 ARM64 Guest 共用上述实现。

## 容量与所有权

- `pipe2(O_NOTIFICATION_PIPE)` 创建专用队列。任一端可配置大小和过滤器。请求 1 至 512 条，按每页 32 条向上取整，设置一次。页额度沿用创建管道的真实 UID，扩容失败可重试。这个范围取自 [Linux 队列配置](https://github.com/torvalds/linux/blob/master/kernel/watch_queue.c#L220-L365)。
- `KEYCTL_WATCH_KEY` 要求 VIEW 权限。标签范围 0 至 255，传 -1 撤销。每对密钥和队列只能订阅一次。订阅按真实 UID 计数，受调用者当前 RLIMIT_NOFILE 约束。队列通过动态表持有订阅和额度，密钥只持有弱引用。最后一个打开端释放时归还额度，索引按使用量回收失效项。参见 [Linux 订阅计数](https://github.com/torvalds/linux/blob/master/kernel/watch_queue.c#L431-L455)。
- `KEYCTL_CAPABILITIES` 返回两个字节，报告已支持的能力，长输出逐页清零。[Guest 等待与恢复](../../guest/aarch64/files/wait.rs)和 [Hosted 用户内存复制](../../crates/trames-memory/src/user_copy.rs)均无需按用户要求的长度分配零缓冲区。参见 [Linux 能力位](https://github.com/torvalds/linux/blob/v7.0/include/uapi/linux/keyctl.h#L112-L122)。

## 事件与读取

- 密钥更新、权限变更、撤销、失效，以及密钥环链接、移除、清空均产生事件。跨环移动先通知源环，再通知目标环。支持类型、子类型和信息掩码过滤。显式退订和对象销毁使用不同长度的移除记录。参见 [Linux 通知格式](https://github.com/torvalds/linux/blob/master/include/uapi/linux/watch_queue.h#L8-L94)。
- 首条记录放不下返回 ENOBUFS。写入返回 EXDEV，对通知管道调用 F_SETPIPE_SZ 返回 EBUSY。Hosted 拒绝向通知队列执行 splice 和 tee。过滤器导入遇到缺页时，Hosted 保留已接受的头部和原始文件，即使 fd 被重新使用也不会改动新队列。
- 实测修正了溢出时的读取顺序。连续丢失合并为一条记录。最后一条正常消息读完后，末尾的丢失标记留给下次读取，单独存在时不计入 FIONREAD，也不报告 POLLIN。参见 [Linux 管道读取](https://github.com/torvalds/linux/blob/v7.0/fs/pipe.c#L272-L348)。
- Guest 在本地唤醒读者。Hosted 写入记录后，等本线程最外层密钥锁释放再调用就绪回调，回调可以立即查询同一密钥和读取管道。

## 验证

- [探针](../../tests/abi/guest/arm_watch.h)和[运行器](../../tests/abi/guest/arm_keys.py)在 ARM64 Linux 以 `--native --native-watch` 验证 18 项，其中 8 项针对通知。仅在启用 CONFIG_KEY_NOTIFICATIONS 的原生内核上指定后一个开关。
- ARM64 HVF 和 KVM 每端覆盖标量、SIMD、SIMD 寄存器覆写三种镜像。每端密钥与通知 78 次、普通管道 57 次、FIFO 111 次，共 246 次。Hosted 1 核和 4 核各运行 21 个静态探针场景。
- 额外的 I 场景在 Guest 和 Hosted 的私有 UID 上设置 1 页队列、600 个订阅。第 601 个返回 EAGAIN。退订后可重新占用，将软限额降为 1 后，原有订阅继续计费，最后一个端关闭后新队列可重新订阅。
- 共享文件层 115 项，内核一致性 26 项。macOS 和 Linux 各通过 221 项定向测试以及 44 项会话测试，两端均检查了 amd64 会话构建。macOS 上的 3 项 VFS 通知测试另重复 100 轮。AArch64、x86_64 裸目标检查、链接与指令检查，六种 ARM64 镜像布局检查及共享文件层 Clippy 通过。

## 范围

密钥事件覆盖当前支持的 keyring、user 和 logon 操作。密钥所有者变更、超时、异步构造、LSM 钩子及 Linux 后台垃圾回收时序未覆盖。动态 ARM64 Guest 此处仍使用单执行槽。Guest io_uring 425、426、427 尚未开放。本批没有测量 WHPX 桌面性能。
