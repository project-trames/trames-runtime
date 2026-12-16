# 通用网络栈的裸目标构建与外部端点

[通用内核计划](../roadmap/trames-kernel-tramix-20261213.md#guest-内核同步与互斥锁) · 2026-12-16

代码提交 `953eb481`，第 341 批。

## 实现

- [外部网络接口](../../crates/trames-net/src/native/egress.rs)按端点提供非阻塞创建、连接、监听、接受、收发、选项、错误、就绪和释放。Guest 端点持有原始资源额度和本地通知对象，最后一个引用释放设备句柄。未安装外部设备时，创建外部端点返回 ENETDOWN。网络接口快照走同一设备。
- [宿主适配](../../crates/trames-net/src/native/egress/host.rs)复用原有描述符实现，每个会话独立管理资源，查表取得强引用后释放表锁。句柄不取宿主 fd 值，跨会话、过期和关闭后的请求不会操作复用的描述符。普通 Hosted 继续直连原端点。
- 复用原网络命名空间、地址策略、连接状态、DNS 及包处理。UDP 错误队列能力随实际端点，ICMP 回包过滤、标识恢复、头部和校验共用。两种部署共用[等待源选择](../../crates/trames-net/src/wait.rs)，覆盖直连、混合、链路、DNS 和虚拟网关。Guest 协议驱动订阅本地通知。
- Mac 的回环测试发现同一 UDP 描述符重复出现时，首项漏掉可读事件。设备对重复句柄合并读写掩码，一次采样后按原请求顺序和掩码返回，失效项单独返回 POLLNVAL。

## 验证

- 对 x86_64-unknown-none 和 aarch64-unknown-none-softfloat 执行 trames-net 的 cargo check 和 cargo build，两个目标都生成 rlib。上一批的七条错误已消除，仍有两处未使用的 same 方法和已有的 smoltcp 警告。
- macOS 41 项、Linux 42 项不同的定向测试通过。修正重复句柄后只重跑相关用例并补齐被中断的测试。覆盖[设备客户端与真实宿主端点](../../crates/trames-net/src/native/egress/tests.rs)、原始网络端点、混合网络、协议驱动、DNS 等待、连接跟踪并发删除、双栈网关和 TCP 紧急数据。ICMP 设备空队列测试允许宿主拒绝创建 ICMP 套接字的环境跳过接收断言。
- Windows MSVC 交叉检查通过，包括 trames-linux 和 trames-net。执行边界检查通过，1112 个文件的可移植标准库引用为零。审计发现的连接跟踪测试时钟导入已切到公用接口。

## 范围

设备接口的 Rust 借用仅在各自镜像内有效。回环测试在同一宿主进程连接两侧，手动转交实际观察器的事件。还需把设备请求、缓冲区范围、取消、背压与通知接到虚拟机传输层，接入 Guest 启动和调度路径，再验证外网 DNS、HTTPS、并发和性能。没有进行完整 Guest 启动、Windows 实机网络、浏览器或全量 gVisor 验收。保留现有协议栈，网络栈 V2 另行实施。
