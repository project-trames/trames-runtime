# 套接字创建与连接状态

[通用内核计划](../roadmap/trames-kernel-tramix-20261213.md#guest-内核同步与互斥锁) · 2026-12-16

本批从现有实现提取 Linux 套接字创建规则及连接状态。VFS 和常驻 Unix 入口共用类型、标志和协议校验，SOCK_RAW 在创建两端前统一为数据报。保留命名空间内 CAP_NET_RAW 校验及 ping 组范围。旧 AF_INET/SOCK_PACKET 先走包套接字权限检查。Native 和 Virtual 共用连接枚举。Native 的原子连接状态、可消费 SO_ERROR、网络策略、接口信息与链路统计进入无标准库模块，宿主 socket2 创建留在端点适配代码。

## 验证

- macOS 通过 77 项，Linux ARM64 通过 78 项，覆盖现有网络、内核网络及 VFS 相关测试。随后单独复查权限顺序和 Unix 创建。Windows MSVC 网络交叉检查、x86_64 Guest 内核检查、ARM64 常驻镜像及执行边界检查通过。
- Debian glibc 的 28 组 Unix 场景在原生 Linux、HVF 和 KVM 上通过。扩展 basics 覆盖两端 SO_TYPE、消息截断、标志和无效参数。
- Linux ARM64 的普通用户 1,020 组、特权用户 1,088 组参数各调用 socket 和 socketpair。离线比对共用创建规则与权限模型，按参数组计算，分别有 14 和 47 组差异。这里假设 ping 权限允许，并将非 Unix 创建成功后的 socketpair 结果建模为 EOPNOTSUPP。此对照只检查创建决策，未运行完整 VFS 或虚拟机数据路径。
- 61 组差异包含旧 SOCK_PACKET 23 组、流协议号 256 和 262 共 16 组、Netlink 协议号 2 和 16 共 12 组、其他原始协议 10 组。对应传输实现仍缺失，保留明确错误。

## 未完成项

常驻入口仍受现有端点能力约束。外网、原生 I/O 适配、同步和设备接线还需继续迁移。完整 trames-net 的裸机编译仍有错误。本批没有验证浏览器、WHPX 或多 vCPU 吞吐。
