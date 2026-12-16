# 原生套接字传输适配

[通用内核计划](../roadmap/trames-kernel-tramix-20261213.md#guest-内核同步与互斥锁) · 2026-12-16

代码提交 `b13a71fb`，第 331 批。

## 迁移边界

- 原 `trames-net` 的 Network、Socket 和 DirectControl 继续持有原命名空间、权限策略、连接状态及 DNS 行为。普通和直接 TCP 使用同一个 Endpoint，借用能力的生命周期、传输额度、非阻塞连接完成和 SO_ERROR 只消费一次的规则沿用原实现。
- `native/endpoint.rs` 管理宿主资源，`host_io.rs` 承接原生收发、监听与接受、地址、排队长度、轮询、错误转换，`host_options.rs` 承接选项、辅助数据开关和 TCP_INFO。保留 Windows Echo、ECN、Apple 紧急数据和 Linux 错误队列。Hosted 字节路径仍为静态调用。
- Hybrid 与直接控制共用 OptionHistory。新值和槽位在修改前尝试分配，失败返回 ENOBUFS。成功后按最后设置顺序重放，移除两处 128 项上限。原生与虚拟两端同时设置时仍可能部分成功，记录只在整体成功后更新。
- 选项记录在分支解析后获取对象写锁，操作可跨端点调用，不能套用短自旋锁。连接完成、接收控制位与原生开关保持对象级互斥。网卡快照只在 Slot 中复制或发布，枚举与时间采样都在锁外。缓存空结果，过期刷新不能覆盖后发样本。

## 验证

- macOS 88 项库测试，Linux ARM64 89 项库测试，全部通过。两端各跳过原有标为 ignored 的 WAN 基准。新增 257 个选项的重放、更新失败和嵌套网卡刷新回归。
- 两端各通过 3 项集成测试，覆盖 IPv4/IPv6 TCP、UDP 双向网关、紧急数据、DNS 和拒绝连接。命令为 `cargo test --locked --offline -p trames-net --lib --no-fail-fast -- native:: hybrid:: shared_network_tests:: direct_dns:: host_wait:: root_routing_tests:: gateway managed_network_tests::` 和 `cargo test --locked --offline -p trames-net --test virtual -- gateway dns_internal`。
- Windows x86_64 MSVC 的 trames-net、trames-linux 交叉检查及执行边界检查通过。未做 Windows 实机或吞吐验收。

## 尚未切换的部分

`cargo check --locked --offline -p trames-net --target x86_64-unknown-none` 仍失败，报告 78 条诊断，含类型推断连带错误。裸目标还需要外部端点、网卡地址和就绪来源，以及可跨分配和回调的对象同步。Guest 尚未从实际入口使用这里的网络对象，本批没有删除仍在使用的 Guest 网络代码，也没有完成虚拟机上网验收。
