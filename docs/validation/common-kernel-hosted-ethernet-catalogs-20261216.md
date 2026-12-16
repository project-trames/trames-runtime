# 网桥、邻居队列与 IP 重组

[通用内核计划](../roadmap/trames-kernel-tramix-20261213.md#guest-内核同步与互斥锁) · 2026-12-16

代码提交 `9c65b400`，第 338 批。

## 实现

- 原持久化区间索引支持可排序的复合键，保留 u64 接口。Hosted 沿用有序树，Guest 对变更路径做写时复制。转发表命中仅更新时间，删除私有 8192 项上限。永久邻居独立于动态回收。
- 动态邻居按地址族管理探测、失败和回收，目的地址分别排队，超过预算先丢最旧的等待包。默认值参考 [Linux 邻居表](https://github.com/torvalds/linux/blob/master/net/core/neighbour.c#L476-L490) 和 [未解析队列](https://github.com/torvalds/linux/blob/master/net/core/neighbour.c#L1189-L1201)。Linux ARM64 实测回收阈值为 128、512、1024，未解析预算为 212992 字节。这里按 Rust 缓冲区容量和条目尺寸计费，和 skb 的实际内存占用会有差异。
- IPv4、IPv6 分开维护稀疏片段和最早到期时间，按入口隔离，首片保留标记。上限和默认时间来自 Linux ARM64 新网络命名空间，每族 4 MiB，分别为 30 和 60 秒。IPv6 沿用所属命名空间的超时设置。网桥、过滤端口及网关将最早期限纳入原网络调度，空闲时可回收。
- 继续使用现有网络栈、转发和协议处理。没有新增 Guest TCP/IP 实现。

## 验证

- macOS 和 Linux ARM64 分别通过 59 项去重定向测试，包括共享索引和内存映射、9000 个网桥地址、1100 个永久邻居、并发应答、重试、乱序与重叠、缓存压力和空闲到期、跨网络 TCP 与分片 UDP 传输。定时器变更后各复核 33 项网络单测、2 项集成测试。
- 关闭 Hosted 的共享索引与状态测试通过 8 项。临时独立测试工程直接引用生产 neighbor.rs，关闭 trames-shared 默认特性，复用邻居条目定义。ARM64 softfloat 和 x86-64 裸目标编译通过。Mac Mach-O 无法直接链接 Guest ELF 本地存储段，在 Linux ARM64 用测试时钟和线程本地抢占状态运行同一组邻居测试，4 项通过。
- 两个裸目标检查 trames-shared、trames-memory、trames-kernel-net 通过。Windows x86-64 MSVC 检查 trames-net、trames-linux 通过。执行边界检查通过，审计范围 1104 个文件。

## 剩余工作

整个 trames-net 的 x86-64 裸目标仍有 25 条编译诊断，涉及拓扑与规则、套接字同步、原生端点和就绪通知等。邻居队列变更没有消除其他传输队列的单独限制。尚未验证整机 Guest 上网、多 vCPU 网络负载或图形性能。
