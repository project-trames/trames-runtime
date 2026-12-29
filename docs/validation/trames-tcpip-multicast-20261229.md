# Trames TCP/IP 0.11 双栈组播验证

[独立栈 7578199](https://github.com/project-trames/trames-tcpip/commit/7578199238c71f656463c00e3e44d55ba1d07c68)
为每条链路维护 IGMPv1/v2/v3 和 MLDv1/v2 的主机状态。Runtime 使用同一套
状态机和 UDP 分发代码，按 Linux 套接字及虚拟接口维护订阅。测试分三层进行，
分别检查线上报告、应用看到的返回值、跨实例收发。复现命令见
[独立栈验证记录](../../vendor/trames-tcpip/validation/0.11/README.md)
和 [Runtime 测试说明](../../tests/network/README.md)。

## 链路上的报告

Linux 的隔离 TAP 对端分别丢弃六个组的首份入组报告，六组都通过重传恢复。
三轮各收到预期的 14 个 UDP 回包，没有重复交付。对端检查了 IPv4 和 IPv6
的 mDNS、SSDP 端口、分片、指定源、离开后重新加入，以及旧版查询触发的兼容报告。
查询由测试程序构造。Linux 内核负责原生套接字和自身的组播报告。

Runtime 在两个虚拟网络之间使用 AF_PACKET 读取报告。两个套接字订阅相同来源时，
关闭一个仍保留订阅，关闭最后一个才撤回。测试还检查了 IPv4 地址替换、链路恢复、
无效 MLD 查询、静态地址的请求节点组、TUN 上的双栈报告及双向 UDP。
静态虚拟链路从首个 IPv6 订阅或有效 MLD 查询开始通告请求节点组。
原有的邻居发现机制在此前即可处理邻居请求。

## 同一份程序的系统调用结果

在 arm64 Linux 7.0 的网络命名空间内编译并运行
[静态程序](../../tests/network/multicast/listeners.c)，再用相同二进制在
Hosted 和 Guest 上运行。程序 SHA-256 为
`db78f34a841cba32feeeeaa7ad5802465e9c528d98c8e9ab208fc0d9916b10b8`。
下表每格都从行首的独立状态开始，0 表示成功，其余是 Linux errno。
四行共 24 项结果一致。

| 初始状态 | 加入组 | 离开组 | 加入指定源 | 离开指定源 | 屏蔽源 | 解除屏蔽 |
| --- | ---: | ---: | ---: | ---: | ---: | ---: |
| 未加入 | 0 | 99 | 0 | 22 | 22 | 22 |
| 接受所有源 | 98 | 0 | 0 | 99 | 0 | 99 |
| 仅接收该源 | 98 | 0 | 99 | 0 | 22 | 22 |
| 已屏蔽该源 | 98 | 0 | 22 | 22 | 99 | 0 |

另七项包括 IPv4 的 `IP_MSFILTER`，两种地址族各自的共享端口分发和屏蔽、
`MCAST_MSFILTER` 的更新与回读，以及本地回环、零跳和离开。还检查了源的顺序、
容量不足时的总数、无效更新不改变旧过滤器和空 INCLUDE 撤销订阅。

Linux 和 macOS 分别运行 Hosted 与 Guest，四个组合的 31 项全部匹配。
macOS 使用带签名的本地运行器，在临时环境的独立网络命名空间内创建网桥。
Guest 使用两个虚拟 CPU、1024 MiB 内存和本次构建的 Session 镜像。
下面的三实例测试在 Linux 上运行。

## 两个发送端和六个接收套接字

原生 Linux 使用独立网桥连接三个网络命名空间，关闭桥的组播侦听。
Trames 使用同一私有网段内的一个 Hosted 和一个 Guest 发送端，
由 Hosted、Guest 分别担任第三个实例。每种地址族各有三个套接字。

- 发现组的第一个套接字接收两个发送端。
- 同一组同一端口的第二个套接字只接收节点 3。
- 指定源组的第三个套接字只接收节点 4。

每轮收到八份跳数为 1 的数据，逐份检查来源地址、端口对应的内容、
`IP_TTL` 或 `IPV6_HOPLIMIT` 辅助数据，未出现重复投递或误收。
两个地址族分别使用 `224.0.0.251`、`ff02::c` 及 `232.1.2.3`、`ff3e::1234`。

### 零跳数据的差异

发送端组合切换本机订阅和回环，每列在每种地址族最多有四次远端投递。
下表是接收端实际收到且辅助数据确认跳数为 0 的份数。

| 接收端 | 未加入、回环关 | 未加入、回环开 | 已加入、回环关 | 已加入、回环开 |
| --- | ---: | ---: | ---: | ---: |
| Linux 7.0 IPv4 | 4 | 4 | 0 | 0 |
| Linux 7.0 IPv6 | 4 | 4 | 4 | 0 |
| Hosted 双栈 | 0 | 0 | 0 | 0 |
| Guest 双栈 | 0 | 0 | 0 | 0 |

Trames 保留零跳数据只在本机投递的既有语义。表中 Linux 行限于本次内核、
路由和网桥设置。相关处理可查 Linux 7.0 的
[IPv4 输出](https://github.com/torvalds/linux/blob/v7.0/net/ipv4/ip_output.c#L343-L403)
和 [IPv6 输出](https://github.com/torvalds/linux/blob/v7.0/net/ipv6/ip6_output.c#L70-L109)。

## 回归与编译

| 检查 | 本轮结果 |
| --- | --- |
| 独立栈全特性测试 | macOS 与 Linux 各通过 224 项，各忽略 11 项需单独启用的用例 |
| `trames-net` 全特性测试 | macOS 385 项、Linux 387 项通过，各忽略 1 项 |
| `trames-linux` 网络系统调用 | 19 项通过 |
| Linux OCI 端口映射 | 两种地址族与两个执行后端共 4 组，HTTP、UDP、重复申请和端口复用通过 |
| Linux OCI 私有网段 | 两种地址族与 4 种双端组合共 8 组，DNS、TCP、UDP、隔离与重新加入通过 |
| `trames-net` 交叉检查 | arm64 与 amd64 裸机、arm64 iOS、arm64 Android 和 amd64 Windows |

交叉检查仅覆盖编译。Linux 运行器使用
[trames-run 07980d4](https://github.com/project-trames/trames-run/commit/07980d4bf3f13419e8eba3bedd4d3b71284cbb01)
的前端和本次 Runtime 代码，重新构建了 Guest 镜像。
独立栈的测试在两种系统上分别运行。上述结果不依赖 GitHub 的 Apple 队列。

## 范围

覆盖虚拟网络的组播主机行为。原生宿主套接字和同时使用原生与虚拟后端的
通配套接字不提供这套订阅管理。mDNS 和 SSDP 只验证 UDP 传输。
组播路由、PIM、交换机侦听、查询器选举和应用层服务发现未纳入本轮验证。
