# Trames TCP/IP 协议与互操作验证

## 0.2.0 路径变化与连接回收

独立栈 [15222d6](https://github.com/project-trames/trames-tcpip/commit/15222d6f136c26aa53f6cf68e48a5d95ea50bb24)
的 wire、core、测试与清单同步到 Runtime。TCP 在虚拟接口上使用已有的单调协议时钟协商时间戳。
启用时间戳的普通 IPv4 流在 1500 字节 MTU 下仍宣告 1460 字节 MSS，
带时间戳的 TCP 数据段最多携带 1448 字节。GSO 测试同时核对链路头长度和实际数据段大小。

- 旧版独立栈在模拟失联一小时后仍处于 ESTABLISHED，收到 IPv4 或 IPv6
  的 1280 字节 MTU 反馈后仍重传 1500 字节报文。新增的确定性回归覆盖
  失联、保持响应的零窗口、ACK 恢复、数据和 FIN 超时、保活参数、
  PAWS 回绕和老化、引用过期序号、ICMP 错误与分片扩展头。
- 独立栈在 macOS ARM64 和 Linux ARM64 上分别通过 55 项测试及一个文档示例。
  在 Linux 隔离网络命名空间中，运行
  `tests/linux-interop.py <ip_echo> --loss --concurrent --pmtu`。
  真实 Linux TCP 与独立栈双向建连，在 Rust 发往 Linux 的方向由夹具模拟
  1500 到 1280 字节的 MTU 缩减。两种地址族都恢复，另外连续丢弃的四个
  TCP 段也成功恢复，八轮并发共 192 条连接通过内容和半关闭校验。
- Runtime 的 `trames-net` 在 macOS ARM64 通过 333 项，Linux ARM64 通过 335 项，
  两端各有一项默认忽略。两项网关测试在改用时间戳后的实际载荷大小重新断言后单独复测。
  Clippy 以警告为错误通过。另检查了 aarch64-apple-ios、aarch64-unknown-none-softfloat
  和 x86_64-unknown-none 的 `trames-net` 构建。
- 验证范围包括 UDP 的远端 EMSGSIZE、错误队列引用与 MTU 信息、主动探测模式、
  TCP 监听继承和在线保活调整、带扩展头的 IPv6 分片经链路重组。
  已学习的 MTU 由 TCP 流及 UDP 套接字保留，UDP 仅缓存最近一个目的地址。
  这轮未覆盖完整公网路由变化、移动设备或物理网卡。
