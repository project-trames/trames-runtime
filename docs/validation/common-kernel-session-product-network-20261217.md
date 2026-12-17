# 第 407 批 · 桌面 Guest 的出站网络与离线隔离

接续[第 406 批](common-kernel-session-product-systemd-20261217.md)的 `1ccdef8a`。首次把原有的以太网网关直接接入 macOS 和 Windows 产品监视器。默认仍使用 Hosted。显式选择 Guest 时，前台和常驻启动都必须在 `--outbound` 和 `--offline` 中选一项。

```sh
trames env run work --kernel guest --outbound --cpus 4 --memory-mib 1024 -- /bin/sh -c 'ip addr; nslookup gateway.trames'
trames env start work --kernel guest --outbound --cpus 4 --memory-mib 1024
trames env restart work --kernel guest --offline --cpus 4 --memory-mib 1024
trames env stop work
```

## 授权与数据路径

- [启动入口](../../crates/trames-distro/src/resident.rs)只允许 network.mode 为 host 的实例选择出站访问。none 和 bridge 都不能通过此选项获得外网。保留已有解析器配置，缺失时通过原 VFS 补入 169.254.0.53。联网授权只走启动者和监视器的私有管道，位于完整启动记录和可选终端授权之后。镜像、argv、环境变量和用户输入都不能指定宿主端点。
- 沿用原 Session、Linux socket、trames-net 和 Guest 的 virtio 队列。宿主[设备循环](../../tests/abi/guest/session_gateway.h)直接调用[原网关](../../crates/trames-net/src/virtualnet/endpoint.rs)。只给网关 Outbound 权限，沿用源地址校验和目的地址策略。没有新增宿主网关监听端口、转发进程或轮询线程。测试板独立使用的 stream 和 TAP 入口仍保留。
- 每轮按环容量批量处理，满环时重新通知，给终端和停机事件留出处理机会。队列深度 256 决定在途描述符数量。虚拟机不再提供接收缓冲区时设备丢包。监视器沿用描述符范围和长度校验，从已验证的固定槽复制发送包，再交给 Rust。Rust 网关只持有宿主数据。停机释放网关、连接及解析请求。
- [设备等待](../../crates/trames-net/src/virtualnet/endpoint.rs)把原生流、域名解析、传输计时器和设备事件放在一次等待中。HVF 使用原 kqueue，WHPX 使用原门铃、控制台事件和主 vCPU 线程句柄。无设备活动时没有固定频率的网络唤醒。

## 离线设备

首次 HVF 从联网切为离线后，外发 DNS 返回拒绝，但 `ip addr`、路由表和 /proc/net/dev 仍显示 eth0。原因是虚拟网络初始化时无条件给节点配置了外部接口和默认路由。现由[通用网络层](../../crates/trames-net/src/lib.rs)按模式初始化设备拓扑，同步更新节点的路由视图。Loopback 只配置 lo 和本地地址。原有策略仍控制 socket 权限。再次联网能重用节点编号并恢复双栈网络。

## 验证

[桌面回归](../../tests/abi/guest/session_product_network.py)要求专用且已停止的 Alpine 3.22 实例。它会重启和停止该实例，用临时目录指定 Alpine 官方 main 仓库并保留系统证书与 APK 签名验证。开发包需要包含与 CPU、内存参数相符的 Session 镜像和本批监视器。

```sh
python3 -B tests/abi/guest/session_product_network.py "$runner" "$name" --cpus 4 --memory-mib 1024
```

| 环境 | 结果 |
| --- | --- |
| Apple 与 Linux | 两端各通过 4 项显式启动参数和授权测试。Linux 另验证监视器静态库构建。 |
| macOS ARM64 HVF | 4 vCPU、1024 MiB、Alpine 3.22.6。前台命令和常驻实例通过 A、AAAA 网关地址及公网域名查询。HTTPS 下载成功，apk 验证官方索引并列出 5678 个软件包。常驻重启切换出站、离线、再出站，最终停机后再次离线运行。两次离线均检查 lo、eth0、/proc/net/dev、IPv4 与 IPv6 默认路由以及无法查询网关。Debian 精简镜像的 systemd 服务另通过在线启动、离线重启和两次 /proc/net/dev 核对。 |
| Windows Dev x86_64 WHPX | 4 vCPU、1024 MiB、Alpine 3.22。通过前台 DNS、常驻 HTTPS 和 APK 签名验证，索引列出 5659 个软件包。两次重启依次切为离线和出站，停机后前台再次验证离线。使用同样的命令和预期输出在 PowerShell 中检查。临时实例和测试目录已清理。 |
| 双架构镜像 | arm64 静态检查 3,588,700 条指令，无 hypercall。x86_64 检查 4,021,024 条指令，无 Linux 系统调用。 |

## 并发复测与边界

- 早期在多 vCPU 上看到拓扑竞争，随后用四个并行 shell 分别执行 20 轮地址和路由查询，复现 Netlink 共享状态竞争。同一个网络命名空间内，不同 socket 的操作各自获得准入，端口登记、监听者、组播接收队列和关闭仍会相互影响。
- [拓扑变更](../../crates/trames-net/src/netlink.rs)在 Guest 复用当前虚拟网络的事务，从修改到释放拓扑写锁统一排序。端口、监听者分别同步，投递前先释放监听表。队列和过滤器按 socket 同步，可恢复读取继续订阅原队列。Hosted 保留标准库锁。最终两个桌面端均完成四路并发的 160 次查询。
- Apple 和 Linux 各通过 7 项 Guest 同步测试。网络相关单测分别通过 53 和 54 项，另各通过 4 项集成测试。最后调整登记和关闭路径后，两端各复测 17 项 Netlink 与 nftables 测试，覆盖并发登记、组播和最后关闭再利用。各次筛选有重合。
- HVF 同时启动四个 HTTPS 下载，0.471 秒内返回相同的 SHA-256。另观察空闲监视器 5 秒，进程 CPU 累计值两次均为 0.56 秒，采样分辨率 0.01 秒。这是一次现场观测，不能推出持续吞吐或 WHPX 性能。
- 本批覆盖显式出站访问和离线切换。桥接、入站映射、完整 Debian 桌面、浏览器交互和 WHPX 性能仍需独立验收。另用 Debian Firefox ESR 做本地页面截图，同卷 Hosted 在 35 秒内未完成，一次 Guest 运行在 Unix 文件描述符传递的所有权图上遇到锁竞争。最终镜像上用全新测试卷在 HVF 离线重测，34 秒仍未生成已验证截图，随后停机。超时和竞争尚不能归为同一原因。网络回归没有用 Firefox 作为通过条件。
