# 原 Session 通过共用网关访问 Alpine 官方仓库

[通用内核计划](../roadmap/hosted-kernel-nostd-20261216.md) · 第 391 批 · 2026-12-17 · 代码提交 `ad170739`

## 部署边界

在[第 390 批](common-kernel-session-stream-net-20261217.md)的以太网设备上，Guest 仍由原 Session 和 trames-net 处理用户进程的 Linux socket、IP、传输层和等待。宿主[以太网端点](../../crates/trames-net/src/virtualnet/endpoint.rs)复用原有网关、原生套接字、域名解析和端口发布。跨边界传递的是以太网帧，宿主不需要读取 Guest 文件描述符或套接字表。未引入网络栈 v2。

- 一个端点独占一个 Fabric。普通 Hosted 节点仍按套接字登记判断流的归属。设备授权只对独立节点生效，关闭端点会释放其命名空间。只接受授权的源 MAC 与 IP 发起的外发 IP 流量，过滤宿主回环、链路本地、IPv4 映射地址及同网段其他节点。对外放行仍受原有网络模式控制，不能据此推断所有局域网地址均被隔离。
- 只有 Full 可以发布入站端口，绑定端口 0 时返回实际地址。验证程序显式指定 Outbound。原生等待同时处理设备、DNS、套接字、截止时间和关闭事件。设备阻塞时只保留一批待发送数据，后续丢弃计入统计。
- [验证网关](../../crates/trames-net/examples/session_gateway.rs)只供受信开发环境使用。HVF 和 WHPX 使用本机回环流，首次连接即占用端点，无身份认证。KVM 通过 vhost-net、[临时独立网桥](../../tests/abi/guest/session_taps.py)与非阻塞 TAP 连接。网桥不接宿主物理接口。网关在原网络命名空间访问外部服务。

## 实测发现与修正

1. ARM64 嵌套 KVM 首轮能够单查 A 记录，wget 却报域名错误。Linux 宿主的 AAAA 查询返回 EAI_NODATA，原网关按 SERVFAIL 回复，musl 丢掉有效的 IPv4 结果。修正[宿主解析](../../crates/trames-net/src/dns/host.rs)后，缺少该地址族返回 NOERROR 空回答，名称不存在和临时故障仍分别返回 NXDOMAIN 和 SERVFAIL。相同 Guest 镜像重试通过。
2. 发布端口只收到一条 UDP 回复时，旧的处理顺序会让数据等到下次事件。TCP 建连遭拒也可能留住半开连接。共用网关先处理本轮已入队的包，再检查发布端口与连接状态。待处理的 UDP 数据和 ICMP 到期时间参与下次唤醒计算。
3. [端点回归](../../crates/trames-net/src/virtualnet/endpoint/tests.rs)覆盖上述生命周期、普通节点隔离、地址过滤、乱序分片、端口释放、流截断及 Linux 非 TAP 设备拒绝。

## 四核联网验收

[验收脚本](../../tests/abi/guest/session_wan.py)将 Alpine 3.22.6 minirootfs 放入 512 MiB 的内存根环境，执行 /bin/sh、nslookup、wget、sha256sum 和 apk。每个架构共用同一份四核内核。检查 gateway.trames 的 A 与 AAAA 实际回答、dl-cdn.alpinelinux.org 的 A 回答、HTTPS 下载的 v3.22/main 仓库索引与宿主独立下载的 SHA-256，以及使用发行版默认密钥的 `apk --no-cache update` 成功退出。未禁用签名校验。修改已有输出中的三个 DNS 回答、摘要行标志、可用包数标志和最终完成标志，六个反例均被脚本拒绝。

| 后端 | 网关 packets | dropped / rejected | 可用软件包 | Session 退出码 |
| --- | ---: | ---: | ---: | ---: |
| ARM64 HVF | 733 | 0 / 0 | 5,678 | 0 |
| ARM64 嵌套 KVM | 752 | 0 / 0 | 5,678 | 0 |
| amd64 KVM | 732 | 0 / 0 | 5,659 | 0 |
| amd64 WHPX | 729 | 0 / 0 | 5,659 | 0 |

当次 APKINDEX.tar.gz 的 SHA-256 如下。仓库滚动更新，复验时须重新独立取样。

- aarch64 为 `053908505896d02d0e2879aef03acfdcbbf44e405bb670dc48cab7051fc1a97b`。
- x86_64 为 `8b6c6497d59a1a58d86aaf5c4ffce21f9060651bf9a6d8c5d7ab1930c3066f99`。

KVM 初测有额外丢弃。关闭测试网桥和端口的自动 IPv6 地址生成后，两端仍各有四帧。单独启动同样的网桥，未接入 VM，TAP 收到两帧 IGMPv3 与两帧 MLDv2 成员报告。关闭临时双端口桥的多播侦听后，空载对照与两端 KVM 完整验收均归零。未改变网关过滤规则。

## 构建与回归

- 裸目标 release 构建通过。ARM64 检查 3,580,687 条指令，未发现 hypercall。amd64 检查 3,892,288 条指令，未发现 Linux 系统调用指令。
- trames-net 网络、协议、DNS、包套接字、设备和等待相关测试在 macOS 通过 158 项，Linux 通过 159 项。两端各忽略一项原有的 WAN 性能基准。Windows 原生端点测试通过 5 项。trames-shared 的有序映射快照与双向遍历对照通过。
- trames-net 与 trames-shared 格式检查通过。trames-net 库和示例通过 Clippy（no-deps、拒绝警告）及 Windows MSVC 目标检查。第三方依赖已有警告。

## 验收边界

四端通过宿主当前网络环境访问公开 HTTPS 服务，外部域名在当地代理环境中解析到 198.18.60.146。未验证独立公网 IPv6 路由、绕过代理直连、持续吞吐、尾延迟和丢包恢复性能。仍需在正式产品启动路径接入设备授权、持久根文件系统和会话回收，评估 WHPX 浏览器体验并追查第 390 批的偶发副核退出。未切换产品默认执行路径，未新增 gVisor 计数，也未复测 JIT 高地址直通。
