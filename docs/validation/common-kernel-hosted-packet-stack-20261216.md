# 原 TCP/IP 协议栈的无标准库执行

[通用内核计划](../roadmap/trames-kernel-tramix-20261213.md#guest-内核同步与互斥锁) · 2026-12-16

## 迁移范围

实现提交 `8d0b343b`。保留现有 smoltcp 及 Trames 已有的协议扩展。

| 原始实现与调用 | 通用逻辑 | 部署适配与删除 |
| --- | --- | --- |
| trames-net 的 virtualnet 与 vendor/smoltcp | IPv4、IPv6、TCP、UDP、ICMP、原始套接字、接收过滤、错误队列、超长数据报和按字节时间戳都使用 alloc | 移除生产配置的 std 特性。释放、重组和协议超时保留原代码 |
| trames-shared 的 time 与 packet_socket、virtualnet | 统一 Unix 纳秒取样。接口创建时注入接收时钟，直投原始包时传入同一时钟的值 | Hosted 读取系统时间，裸目标使用内核时钟。协议定时器继续按单调时间推进 |
| kernel-link 的 packet | 链接工作区实际依赖并核对特性与构建产物，复用原有内存预算、分配和符号检查 | 测试使用内存回环。Guest 旧端点、路由与文件对象仍有调用者，在统一网络对象和调度等待接通后再删 |

## 验证

- 两个裸目标构建同一协议栈，最终镜像分别检查 413515 和 441077 条指令。Linux ARM64 与 Windows Dev WSL2 x86_64 用户态执行通过。过滤器丢弃一包、截短另一包，UDP 预读及消费保留同一到达时间。IPv6 TCP 完成握手和收发，消费后移除相应时间记录。
- macOS 和 Linux ARM64 各通过 21 项单元和 5 项集成测试，覆盖时间戳、接收过滤、错误分发、组播、分片、重组和丢包重传。macOS 本地套接字绑定起初被拒，允许后仅补跑受影响和未执行的部分。
- Windows MSVC 和 Linux GNU x86_64 交叉检查协议栈通过。通用源码审计 1086 个文件无未隔离引用。Clippy 完成，原有 vendor 警告及共享 I/O 测试的 unwrap_err 警告仍在。

这一步没有把 trames-net 整体切入特权 Guest。宿主接口发现、DNS、原生套接字与网关、外部链路和阻塞等待仍需隔离。未测真实窗口性能。
