# 小包开销、私有 TCP 卸载与 Guest 实测，2026-12-26

[上一轮报告](trames-tcpip-20261226.md)中的 8.15 Gbit/s 来自宿主库跨进程
单流 TCP 的 1,019.37 MB/s。这次另用真实 Guest 内核测量同一台主机两侧的
应用吞吐。**HVF 四流发送达到 7.93 Gbit/s，WHPX 达到 4.63 Gbit/s**。
只有特定方向和并发度接近 8 Gbit/s。Guest 内部、自身网卡地址、跨网关、
回流端口和写文件是五种不同的负载。

[独立栈 64b53f8](https://github.com/project-trames/trames-tcpip/tree/64b53f8d293a9e9431732410662e10dba8609bc3)
和 [Runtime 快照](../../vendor/trames-tcpip/REVISION) 的 41 个文件逐个比对。
[架构说明](../architecture/packet-networking.md#private-tcp-and-packet-visibility)
列出调用方约束、策略回退、统计单位和网卡协商。

## 64 B 案例

在 Apple M6、12 核、macOS 27.0.1、Rust 1.101.0-nightly
`4ebd25825` 上用同一套 release 夹具比较三版。

- `smoltcp` 对应 Runtime `394f0c71`，`base` 对应替换后的 `4ed1f08e`。
- `candidate` 在 `4ed1f08e` 上应用本轮协议栈、网络模块和直接依赖变更，
  隔离并行开发的其他子系统。集成回归和产品镜像另含主线 Session 变更。
- [分配探针](../../tests/fixtures/ethernet-allocations.rs) 使用单线程内部以太网，
  预热 20 次。一次样本包括发送、接收并核对一条 64 B UDP 报文。
  [15 轮原始数据](trames-tcpip-offload-20261226/allocations.csv) 中每一轮结果相同。
  计数包括重新分配，字节数是分配请求量，不代表常驻内存。测速程序去掉探针。

| 每条报文 | smoltcp | 替换后 | 本轮 |
| --- | ---: | ---: | ---: |
| 分配次数 | 47 | 48 | 4 |
| 请求字节 | 4,014 | 4,078 | 376 |

在基线二进制上开启帧指针和调试符号，用 macOS `sample` 按 1 ms 采样。
同时用单独的分配回溯定位调用点。48 次请求中，设备视图复制造成
24 次、476 字节，构建两轮候选路由造成 10 次、2,208 字节。热栈还包括
套接字表索引维护、分配释放和重试时的线程让出。

现在路由直接遍历借用的条目，常见转发动作和单条队列尽量复用存储。
UDP 发送缓存预留头部空间，读取已排队的报文无需重建端点索引。
只有成功入队且达到高水位才在允许的宿主路径上交还执行机会。
队列已满仍保留原有 UDP 丢弃语义。空读提示受事务版本约束。

### Unix 链路的尾延迟

前期六轮短测中，Unix TCP 的 P99 中位数从 66.21 上升至 77.48 µs。
[加长到 12 轮](trames-tcpip-offload-20261226/rtt-before-reuse.csv)后仍有
22.33 到 26.90 µs 的回升。发布版 `Inbound::receive` 的反汇编显示每次
非阻塞 `recv` 前都调用 `bzero` 清空 65,536 字节。改为每条 Wire 在出现
入站连接后初始化一次 64 KiB 暂存区。每个对端仍独立保存未完成的记录。
改后反汇编确认接收循环已没有该清零。

[隔离这一次改动](trames-tcpip-offload-20261226/rtt-reuse.csv)时三版轮换，
每轮每项 15,000 次往返，一共 12 轮。各轮采样点未观测到编译器负载。
下表给出各轮 P99 的中位数，单位为微秒。中间列包含其余网络优化。
不同轮次负载差异很大，不能把跨时段的全部差值归给这一个修改。

| 路径 | 协议 | 基线 | 复用前 | 复用后 |
| --- | --- | ---: | ---: | ---: |
| Unix | UDP | 18.19 | 14.04 | 12.35 |
| Unix | TCP | 18.10 | 15.29 | 13.38 |
| 跨进程 | UDP | 27.06 | 25.23 | 23.81 |
| 跨进程 | TCP | 26.92 | 24.96 | 23.69 |

## 三版交错对照

[完整的 288 条记录](trames-tcpip-offload-20261226/ethernet.csv) 按路径和
测试项交错运行。6 轮覆盖三种程序的全部排列，每个程序在每个位置出现两次。
每轮连续发送 0.75 秒。RTT 每轮 12,500 次。使用系统分配器，表中给出
各轮指标中位数。RTT 是请求加响应全程，吞吐按实收字节和实际秒数计算。
中位数不能描述单次最长停顿，原始记录保留每轮尾延迟和丢包数据。

| 64 B UDP | smoltcp MB/s | 替换后 MB/s | 本轮 MB/s | 三版收包率 |
| --- | ---: | ---: | ---: | ---: |
| 内部以太网 | 19.58 | 17.49 | 36.74 | 75.11% / 72.76% / 100.00% |
| Unix 链路 | 16.43 | 16.29 | 30.29 | 100.00% / 100.00% / 100.00% |
| 跨进程 | 23.48 | 24.00 | 38.01 | 100.00% / 100.00% / 100.00% |

内部以太网 UDP 无控速连发，两个对照版本都出现明显丢包。这组吞吐增长
包含减少丢包的收益，不能用作无损情况下的纯 CPU 加速比。上一轮的
约 5% 差距不能稳定复现。调度会显著改变收发双方拿到的执行时间。

| 64 B RTT，P50 / P99，µs | smoltcp | 替换后 | 本轮 |
| --- | ---: | ---: | ---: |
| 内部 UDP | 20.29 / 114.42 | 18.71 / 114.98 | 7.12 / 18.83 |
| 内部 TCP | 18.44 / 97.38 | 21.21 / 95.65 | 2.23 / 3.88 |
| Unix UDP | 12.58 / 20.04 | 12.71 / 20.08 | 7.40 / 15.63 |
| Unix TCP | 12.62 / 21.38 | 12.52 / 21.08 | 8.00 / 13.58 |
| 跨进程 UDP | 19.44 / 37.73 | 18.62 / 38.79 | 15.42 / 27.06 |
| 跨进程 TCP | 18.67 / 35.02 | 18.38 / 32.81 | 16.00 / 29.29 |

| TCP 64 KiB 写入，接收 MB/s | 流数 | smoltcp | 替换后 | 本轮 |
| --- | ---: | ---: | ---: | ---: |
| 内部以太网 | 1 | 448.94 | 621.65 | 4,931.37 |
| 内部以太网 | 4 | 436.54 | 591.11 | 15,581.63 |
| 内部以太网 | 8 | 416.45 | 581.93 | 22,242.36 |
| Unix 链路 | 1 | 525.81 | 590.98 | 1,245.11 |
| Unix 链路 | 4 | 582.25 | 626.36 | 1,232.18 |
| 跨进程 | 1 | 744.37 | 909.34 | 1,375.36 |
| 跨进程 | 4 | 768.32 | 923.90 | 1,223.08 |

内部 TCP 四流、八流分别达到单流的 3.16 和 4.51 倍。连接建立后，符合
条件的两个端点在每连接独立的锁下驱动原有 TCP 状态。发送数据仍受 MSS、
拥塞窗口、接收窗口和协议定时器约束。单次最多 64 段且 IP 总长最多 65,535
字节。两端同步借用时直接交付有类型的 TCP 数据，无需逐段序列化与软校验。
跨 VM 仍验证聚合包校验和。

控制面、UDP、普通帧转发及有观察者的连接保留 fabric 事务。拓扑、过滤器或
连接状态改变时归还原始套接字。新增 AF_PACKET、BPF 或原始报文观察者时，
在可见边界前按 MSS 重建报文与校验和。Unix 和跨进程路径保留逐帧传输，
表中四流没有出现同样的扩展性。

## Guest 内核和网关

用 [session_net_bench.py](../../tests/abi/guest/session_net_bench.py)
在产品 CLI 上选择 `--kernel guest`，2 个 vCPU、1,024 MiB 内存、Alpine 3.22.6。
Guest 内为 iperf3 3.19.1 和 curl 8.14.1。Mac 是上述 M6，宿主 iperf3
3.19.1。Windows 是 i7-12700K（12 核 20 线程），系统版本 10.0.26300.0，
宿主 iperf3 3.22.1（MSYS2）。对端只绑定宿主回环。

基线用 `4ed1f08e`。新版镜像在 `2bcd573c` 上加入本轮网络实现，包含同期
Session 变更。后续的测试导入、检查脚本和用于独立 Unix 链路的接收暂存区
未参与这次 Guest 传输。两版镜像之间的差额包含内核和运行时的其他变化。
仅在下文的同镜像实验中单独开关虚拟卸载。

每台主机、每个版本各 39 个样本。每项 3 次，TCP 每次 4 秒，按 iperf3
JSON 中接收端的实际字节数和时长计算。核对对端、方向与流数。
Windows 基线的两个宿主方向在相同镜像上补跑。安装依赖、启动和校验文件的
时间均在计时窗口之外。[156 条记录](trames-tcpip-offload-20261226/guest.csv)
全部成功。表内是中位数，单位为十进制 Gbit/s，双数值依次为单流和四流。

| 传输 | HVF 基线 | HVF 本轮 | WHPX 基线 | WHPX 本轮 |
| --- | ---: | ---: | ---: | ---: |
| Guest 回环 | 3.87 / 3.91 | 8.76 / 19.68 | 2.91 / 2.62 | 7.88 / 16.22 |
| Guest 自身 eth0 地址 | 4.10 / 4.12 | 9.12 / 19.85 | 2.81 / 2.71 | 8.11 / 16.44 |
| Guest → 宿主 | 2.71 / 3.58 | 5.05 / 7.93 | 1.38 / 2.37 | 2.14 / 4.63 |
| 宿主 → Guest | 2.93 / 3.87 | 6.34 / 5.79 | 1.50 / 2.18 | 2.11 / 2.21 |
| 经宿主发布端口回到同一 VM | 1.56 / 1.71 | 2.88 / 2.77 | 0.96 / 1.18 | 1.64 / 1.75 |
| HTTP 96 MiB → /dev/null | 2.899 | 4.484 | 0.963 | 1.671 |
| HTTP 96 MiB → Guest 文件 | 0.453 | 0.465 | 0.058 | 0.052 |
| 公网 HTTPS → Guest 文件 | 0.051 | 0.045 | 0.030 | 0.027 |

回环和访问自身 eth0 地址都留在 Guest 里。宿主对端经 `192.0.2.2` 单次穿过
网关。发布端口的路径穿过两次。新版 HVF 四流发送的三次结果为 8.11、7.63、
7.93 Gbit/s，WHPX 为 4.42、4.63、4.71 Gbit/s。接收方向没有相同的扩展性。
宿主 TCP、网关、调度和内存复制都包含在这些结果里，单独的 VM 退出成本尚未分离。

HTTP 来自宿主 Python 文件服务器，按固定内容生成 96 MiB，通过 curl 的
`time_total` 计时。空设备核对接收长度，写入 `/tmp` 的文件另查 SHA-256。
两台机器的文件路径都明显慢于空设备，Windows 在本轮的文件写入中位速度还
略低于基线。写入没有强制 fsync，不能据此直接推算物理盘速度。
公网测试经正常 DNS 和 TLS 获取对应架构的 Alpine 官方 minirootfs，再校验
预置摘要。文件约 4 MB，受握手、CDN 和公网路径影响，只用于验证真实下载。

### 同镜像的卸载对照

HVF 计数版监视器启用 `SESSION_NET_STATS`。关闭组只把
[协商条件](../../tests/abi/guest/session_stream.h)的 `offer` 固定为零，
与 64 KiB 组共用 Guest 镜像和监视器的 Rust 静态库。另构建 16 KiB × 128
描述符的版本，与 64 KiB × 32 保持同样的队列数据区预算。按关闭、16、64、
64、16、关闭的顺序测量，iperf3 每项 3 秒。[全部 30 条记录](trames-tcpip-offload-20261226/hvf-batches.csv)
含协商结果、设备实际收发帧数、聚合次数及其字节数。

| 指标 | 关闭 | 16 KiB | 64 KiB |
| --- | ---: | ---: | ---: |
| 96 MiB 下载接收描述符，两轮 | 69,129 / 69,129 | 7,787 / 7,787 | 3,210 / 3,211 |
| 其中 TCP 批次 | 0 / 0 | 6,142 / 6,142 | 1,547 / 1,545 |
| 四流发送 Gbit/s | 3.67 / 2.13 | 7.25 / 4.32 | 7.59 / 7.58 |
| 四流接收 Gbit/s | 3.88 / 3.46 | 5.26 / 1.93 | 5.98 / 2.42 |

第二轮后半程同时出现高编译负载，采样时两个 rustc 合计约占 9 个核心。
吞吐受影响的程度无法单独确定。两轮都观察到 64 KiB 方案显著减少描述符，
相对关闭组约少 95%。在相同的卸载内存预算下保留了 64 KiB 方案。
相对传统 256 × 2 KiB 双环增加约 3 MiB，仅在至少 512 MiB 的私有出站
Session 申请。新旧监视器与 Guest 交叉配对的六个兼容性样本全部成功，
均使用普通报文。独立 TUN、TAP、vhost 与普通外部以太网没有启用私有协议。

## 回归范围

- 独立栈在 macOS、Linux 各 44 项通过。Linux 隔离网络命名空间中的 TUN
  通过 IPv4、IPv6、半关闭、复位、UDP 和 ICMP，主动丢弃四段 TCP 后恢复，
  8 轮每轮 24 条并发流通过。
- `trames-net --all-features` 在 macOS、Linux、Windows 分别通过 346、348、
  348 项。默认忽略的双向 25 ms 广域网模拟在 Linux 单独通过。用例覆盖
  并发接收与统计、等待者、连接回收、观察者切换、分片校验、跨进程回压、
  不同对端的未完成记录、描述符环回和握手。C 队列测试另以警告视为错误编译。
- iOS、Android、Windows 的网络模块通过交叉编译。Runtime 执行边界检查、
  协议栈和网络模块的格式及 Clippy 检查通过。ARM64 Guest 扫描 4,233,632
  条指令无 hypercall，x86-64 扫描 4,569,018 条指令无 Linux 调用。
- HVF packetdrill 14 个正例通过，1 个负对照按预期失败。另验证了真实 DNS、
  并发路由查询、驻留和前台模式、重启切换离线授权、软件仓库签名。
  这次没有重新跑完整 gVisor 系统调用集。

### 测量产物 SHA-256

| 产物 | SHA-256 |
| --- | --- |
| HVF Guest 模板 | `4de6b21d803b6e725166e2c2751eb0521b8bef4cd9afd9652d596ef6d4a56a1c` |
| HVF 监视器 | `f86e5130ba701624f5c90914a9e10f5e7943c47328faa967367c339d5f0c7296` |
| WHPX Guest 模板 | `36c7f18bb7051d9c55bfc272de0520ff019154d3f6818c447d34f35f3bd3092d` |
| WHPX 监视器 | `ec6f84ba625ae63051c37c48f5bbd85e9917b5a63f84b1cbde7cbbd54d2ee23a` |
| 两平台本机 HTTP 文件 | `72a7984941b0aaaeb8064e237389f032cba0cea9996a77008fc21d6447d65ed4` |

### 合并以太网节点支持后的复查

Runtime [5728c99e](https://github.com/project-trames/trames-runtime/commit/5728c99e85b0d1a4b19f9c277426f60363c1ccc0)
合入可选的网卡节点编号和租用的以太网端点。私有网关用节点 37 验证双向批量传输
和中途添加抓包监听，连接到同一条外部线缆的端点仍只能传递普通帧。
macOS、Linux 网络回归各通过 347、349 项。Windows、iOS 和 Android 重新
交叉编译通过。两种架构的 Guest 模板都重新生成，检查了 4,233,720 条
ARM64 和 4,569,102 条 x86-64 指令。未重跑 WHPX 的完整测速。

[新版 HVF 的 13 个用例](trames-tcpip-offload-20261226/hvf-after-merge.csv)
全部通过。每个 iperf3 用例只跑 2 秒，有并发编译负载，这批结果只核对功能，
不纳入前述三次测速的中位数。

另取相同的 32 MiB 文件在合并版 HVF 上做了[三轮交替下载](trames-tcpip-offload-20261226/hvf-sinks.csv)，
每轮将首个目标移到下一轮的末尾。镜像中 `/dev/shm` 挂载为 tmpfs，`/tmp`
位于根文件系统。按 curl 计时计算的吞吐中位数为 5.64 Gbit/s（`/dev/null`）、
0.50 Gbit/s（`/tmp`）和 5.71 Gbit/s（`/dev/shm`）。两种文件目标均在计时
结束后检查 SHA-256，一共六份文件全部一致。写入内存文件系统时的表现接近
空设备。这台主机上的差距集中在根文件系统写入路径，尚未分离具体的文件系统、
存储及同步成本。WHPX 的这组对照仍待实测。

后续的 [Guest 根盘写入对照](guest-disk-write-20261226.md) 补齐了 WHPX 和
HVF 的三种目标，分开测量文件打开、请求次数、数据同步和对象目录回收。

## 系统分配器和 bomalloc

[宿主](../../crates/trames-host/src/lib.rs) 已链接 `BoGlobalAllocator`。
[Guest](../../guest/common/arena.rs) 的对象分配器使用同一个
`bomalloc-core`，从内核申请内存，每个 CPU 有独立的本地缓存。单页大小或
页对齐的请求按原策略交给内核。以上 Guest 基线和本轮都包含这一配置。
[固定版本](../../vendor/bomalloc/REVISION) 为 0.1.0，提交 `91812eff`。

为单独比较，给[独立网络基准](../../scripts/benchmark-ethernet.py)加上
`--allocator bomalloc`。省略时保持系统分配器，以便复测历史结果。
库本身仍由嵌入程序选择分配器。每对程序都使用本轮网络实现、同一编译参数和
相同的测试数据。跨进程测量时两个进程使用同一个版本。测速时不记录分配。
Mac 单独开启分配计数时，两种分配器的 15 轮结果都是每条 64 B 内部 UDP
报文 4 次请求，共 376 字节。分配请求量不含分配器内部预留空间。进程峰值另行取样。

在 [macOS](trames-tcpip-offload-20261226/allocator-macos.csv)、
[Windows](trames-tcpip-offload-20261226/allocator-windows.csv) 和
[Linux](trames-tcpip-offload-20261226/allocator-linux.csv) 各运行 256 个样本。
Linux 为同一台 Mac 上的 Lima AArch64 虚拟机。每个测试项按 AB、BA、BA、AB
的顺序重复两遍，A 为系统分配器，B 为 bomalloc。每次连发 0.75 秒，
往返测量 12,500 次。先按同一轮计算 `(B / A − 1) × 100%`，再取八轮中位数。
括号中是 bomalloc 更好的轮数，持平不计胜。吞吐上升更好，P99 下降更好。
UDP 和 RTT 的载荷为 64 B，TCP 吞吐使用 64 KiB 写入。

| 指标 | macOS | Windows | Linux |
| --- | ---: | ---: | ---: |
| 内部 UDP 吞吐 | +1.7% (6/8) | +4.7% (8/8) | +0.3% (6/8) |
| 内部 UDP P99 | +18.0% (1/8) | -5.0% (5/8) | +1.0% (3/8) |
| 内部 TCP P99 | -11.5% (7/8) | -19.6% (8/8) | +1.3% (4/8) |
| 内部 TCP 1 流吞吐 | +5.5% (8/8) | +1.1% (8/8) | +1.4% (5/8) |
| 内部 TCP 4 流吞吐 | +5.4% (6/8) | +1.7% (7/8) | -4.4% (3/8) |
| 内部 TCP 8 流吞吐 | +6.6% (6/8) | +5.6% (8/8) | -2.5% (4/8) |
| Unix UDP 吞吐 | +3.1% (5/8) | +4.3% (8/8) | -0.3% (3/8) |
| Unix UDP P99 | -8.5% (5/8) | -1.8% (5/8) | -3.8% (6/8) |
| Unix TCP P99 | -4.5% (6/8) | +0.2% (4/8) | -0.3% (4/8) |
| Unix TCP 1 流吞吐 | +2.7% (7/8) | +11.1% (8/8) | +4.6% (5/8) |
| Unix TCP 4 流吞吐 | +0.9% (5/8) | +12.1% (8/8) | +3.4% (5/8) |
| 跨进程 UDP 吞吐 | -2.1% (2/8) | +3.5% (7/8) | -0.5% (3/8) |
| 跨进程 UDP P99 | -2.6% (5/8) | -1.8% (4/8) | -2.9% (5/8) |
| 跨进程 TCP P99 | +8.1% (3/8) | -1.4% (5/8) | -3.5% (6/8) |
| 跨进程 TCP 1 流吞吐 | +2.8% (7/8) | +13.8% (8/8) | +5.6% (8/8) |
| 跨进程 TCP 4 流吞吐 | +0.5% (6/8) | +10.0% (8/8) | +2.4% (5/8) |

跨进程 TCP 单流在三个环境共 24 轮里有 23 轮提速。Windows 上从 605 提高到
691 MB/s，Mac 从 1,206 到 1,231 MB/s，Linux 从 1,092 到 1,136 MB/s。
这些绝对数值是两列各自的中位数，直接相除与配对变化率会有差异。
Windows 的 UDP 三条路径也有吞吐收益。Linux 内部四流、八流未见稳定加速。
这批 UDP 连发中有一次 Mac 系统分配器的收包率为 99.28%，其余均为 100%。
跨进程收益只能说明宿主库两端的表现，无法据此给 Guest 的实测值再加一次增幅。

第一组 Mac 内部 UDP 的 P99 从 29.79 上升至 36.17 µs，8 轮有 7 轮变慢。
当时有其他编译任务，采样时最高约占 9 个核心。另用同一对程序
[复测内部链路 12 轮](trames-tcpip-offload-20261226/allocator-macos-internal.csv)，
每项连发 1 秒，往返 40,000 次。多数采样点的编译器负载在一个核心以内，
另一个采样点约为 4.8 核。UDP P99 分别为 19.12 和 21.46 µs，逐对变化中位数
为 −1.2%，各胜 6 轮。两组证据不足以确认 UDP P99 稳定改善或退化。UDP
P50 在两组中分别下降 7.4%（7/8）和 8.5%（12/12）。TCP P99 在复测中下降
3.5%（10/12）。单流、四流和八流 TCP 吞吐分别提高 7.9%、6.6%、5.9%，
三项均有 11 轮提速。两批测量都保留所有轮次。

### Mac 进程资源开销

在同一对二进制上用 [mac-resources.py](trames-tcpip-offload-20261226/mac-resources.py)
和 `/usr/bin/time -l` 做了[另外八轮交错测试](trames-tcpip-offload-20261226/allocator-macos-resources.csv)。
64 B RTT 固定 100,000 次，TCP 大包发送 1 秒。每个进程同时运行两端。
CPU 取进程用户态加内核态，包括初始化和预热，按实收 MiB 或计时往返次数折算。
CPU 时间报告精度为 0.01 秒。内存取 macOS 的 `peak memory footprint`，
原始记录另有最大 RSS 和指令数。两列绝对值均为各自中位数，百分比按同轮配对。

| 内部以太网 | 系统 / bomalloc CPU | CPU 变化 | 峰值内存 MiB，系统 / bomalloc |
| --- | ---: | ---: | ---: |
| UDP 往返 | 15.40 / 14.00 µs | −8.1% | 3.00 / 3.45 |
| TCP 往返 | 4.55 / 4.00 µs | −10.2% | 2.99 / 3.38 |
| TCP 单流 | 269 / 291 µs/MiB | +1.8% | 3.34 / 4.71 |
| TCP 八流 | 480 / 466 µs/MiB | −2.8% | 17.34 / 21.78 |

UDP 和 TCP 每次往返的指令数分别下降 5.6%、10.4%。单流 TCP 每 MiB
的 CPU 时间各胜四轮，未见稳定降低。所有 32 对样本中，bomalloc 的峰值
内存均较高。这里测量的是短时进程峰值，不能推算长期驻留消耗。

## 如何复测

从当前 Runtime 仓库运行。先为历史提交准备干净检出，在同一台主机上用
当前夹具和同一工具链构建三个程序。下面用 `$SMOL` 和 `$BASE` 指向
两份历史检出。为复测当前集成版，第三份直接取当前源码。

```sh
set -eu
work=$(mktemp -d)
results=docs/validation/trames-tcpip-offload-20261226
build_ethernet() {
    binary=$(python3 scripts/benchmark-ethernet.py --runtime "$1" --build-only)
    cp "$binary" "$work/$2"
    python3 scripts/benchmark-ethernet.py --runtime "$1" --allocations 15 > "$work/alloc-$2.csv"
}
build_ethernet "$SMOL" smoltcp
build_ethernet "$BASE" base
build_ethernet . candidate
python3 "$results/compare.py" "$work/smoltcp" "$work/base" "$work/candidate" \
    --iterations 12500 --seconds 0.75 > "$work/ethernet.csv"
python3 "$results/summarize.py" "$work/ethernet.csv"

binary=$(python3 scripts/benchmark-ethernet.py --allocator bomalloc --build-only)
cp "$binary" "$work/bomalloc"
python3 scripts/benchmark-ethernet.py --allocator bomalloc --allocations 15 > "$work/alloc-bomalloc.csv"
python3 "$results/compare.py" "$work/candidate" "$work/bomalloc" \
    --labels system bomalloc --rounds 8 --iterations 12500 --seconds 0.75 > "$work/allocator.csv"
python3 "$results/compare.py" "$work/candidate" "$work/bomalloc" \
    --labels system bomalloc --paths internal_ethernet --rounds 12 \
    --iterations 40000 --seconds 1 > "$work/internal.csv"
python3 "$results/summarize.py" --paired "$work/allocator.csv" "$work/internal.csv"
python3 "$results/summarize.py"
python3 "$results/summarize.py" --paired

if [ "$(uname -s)" = Darwin ]; then
    python3 "$results/mac-resources.py" "$work/candidate" "$work/bomalloc" > "$work/cpu.csv"
    python3 "$results/summarize.py" --paired "$work/cpu.csv"
fi
```

运行 Guest 测量时，使用随产品模板构建的 CLI。模板必须支持对应 CPU 和
内存参数。传入经过准备、已停止的专用 Alpine 环境会保留当前安装的
存储设置，并跳过建环境和装包。Windows 使用现有 dev 产品和已准备的
Guest。宿主没有 iperf3 时，省略 `--host-iperf` 会跳过两个单次跨网关
方向。其他用例仍保留 Guest 内的真实 iperf3 和 curl。

```sh
python3 tests/abi/guest/session_net_bench.py "$CLI" --environment "$GUEST" \
    --host-iperf "$IPERF3" --samples 3 --seconds 4 --mib 96 \
    --raw "$work/guest-json" > "$work/guest.csv"
python3 "$results/summarize.py" "$work/guest.csv"
```

若 Guest 的 `/dev/shm` 有足够空间，可用 `--cases download file shm --mib 32`
比较三个写入目标。默认用例不包含 `shm`。复测三轮交替顺序时指定
`--samples 1`，依次传入 `download file shm`、`file shm download`、
`shm download file`，每轮使用独立的结果文件和 JSON 目录。

在隔离的构建验证环境中，也可把 `--environment "$GUEST"` 换成官方
Alpine 3.22.6 minirootfs 归档路径。这会使用一次性目录安装 iperf3 和
curl。原始 JSON、CSV 由调用方指定位置保存。所有指标均为短时本机样本，
未覆盖长期负载或完整的物理网卡路径。
