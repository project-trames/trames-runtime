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

## 0.3.0 丢包恢复、拥塞反馈与缓冲区

独立栈 [6e7d566](https://github.com/project-trames/trames-tcpip/commit/6e7d56681780cefb1b0b8835a03f01f2edb6834a)
包含 RACK-TLP、PRR、HyStart++、经典 ECN、按毫秒调度的数据发送、
缓冲区增长和无 ICMP 的 MTU 探测。保留纯 ACK、应用超时与空闲连接的调度行为。
本轮在 macOS 和 Linux ARM64 上运行了独立栈常规测试及新增用例，合计各 74 项和一个文档示例。

- 旧实现的双段流在收到一个 SACK 后仍等待 200 毫秒 RTO。回归检查重排时间内
  到达的原包、超时补发、重传本身丢失、选择确认去重、末段短包和新数据探测。
  在 2 毫秒往返的固定场景里，10 毫秒发出的段在 12 毫秒收到 SACK，
  13 毫秒即可修复。单段探测仍给延迟确认留出 40 毫秒。
- 运行 `TRAMES_TCP_SWEEP=50000 cargo test --locked --release --test streams extended_recovery_sweep -- --ignored`。
  逐事件推进协议时钟，双向加入 5% 丢包、重复和抖动，组合两种地址族、
  Reno/CUBIC、时间戳、SACK、GSO、限速和 MTU 策略。种子 2300 起初使
  未协商 SACK 的 IPv4 连接多次缩到 16 字节载荷。补充无 SACK 上探、
  延后保守尺寸下的二次回退后，5 万组全部通过。该用例同时进入日常回归。
- Linux TUN 继续通过 `--loss --concurrent --pmtu`。另跑
  `--loss --blackhole --ecn`，静默丢弃 Rust 主动连接发往 Linux
  且大于 1320 字节的 TCP 包，两种地址族各丢 12 个后成功回显。
  夹具对 ECT 包标记 CE，确认 Linux 回复 ECE，独立栈发送 CWR。
- 虚拟网络命名空间的 `tcp_ecn` 支持 0、1、2，默认被动协商。
  `tcp_mtu_probing` 默认为 1，只在反复超时时启动。两者用于新握手。
  `tcp_recovery` 的 0x2 和 0x4 位控制固定重排窗口和重复确认捷径，
  可在连接中调整。虚拟 TCP 的 `SO_MAX_PACING_RATE` 支持 4 和 8 字节，
  未限速值按调用宽度返回全一，0 也不启用限速。
  显式设置发送或接收缓冲区会停用该方向的自动增长。
- 4 MiB 自动增长上限曾使 65536 字节接收窗口最后 8 字节被缩放取整挡住。
  现仅将名义剩余空间按单位上取整，受增长上限和窗口限制约束。
  逐字节确认、固定大小与 GSO 用例均通过。发送缓冲区按更新后的拥塞窗口增长。
- Runtime 的 `trames-net` 在 macOS 通过 335 项、Linux 通过 337 项，各有一项默认忽略。
  两边另跑内核设置、VFS 网络命名空间和 Linux 限速系统调用共 5 项。
  检查 iOS 及两个裸机架构的网络库，未运行完整设备应用。
  本轮使用经典 ECN，未实现 AccECN，模拟时长不代表真实运行时长。

## 0.4.0 批量传输与多队列

独立栈 [909274d](https://github.com/project-trames/trames-tcpip/commit/909274d31e2e551fbf9dbcdf85da1b65d4c8bfcd)
提供有界的收发队列。短写保留未完成的后缀。双向流和引用原包的 ICMP
错误按同一组端点选队列。分片先按标识符分配重组队列，再按传输端点分发。
调用方持有执行线程，每个处理者使用独立的接口和套接字集合。
Runtime 的共享网络仍由原有调度器驱动。

- 普通设备收到逐包分段的 UDP，私有设备可显式接收聚合包。
  GRO 仅合并连续且能还原的报文，按每个输入包验证校验和。
  虚拟端口在路由、抓包和计数之后再检查接收者是否接受合并。
  过滤器、原始套接字和普通 UDP 接收者继续看到独立报文。
- 虚拟 UDP 支持 `UDP_SEGMENT`、`UDP_GRO` 和单次控制消息。
  单次段长为 2 字节，接收聚合信息为 4 字节，零覆盖值仅禁用当次分段。
  原生 BSD 后端没有新增聚合能力，不支持的分段请求会报错。
  多播在应用组策略和分发前拆开，私有 virtio TCP 标签保持原格式。
- TCP 网关在重传队列中预留可写区域，宿主非阻塞读和策略检查成功后提交。
  本地直连读取保留既有计时安排，窗口重新开放或有更早期限时仍执行协议处理。
  UDP 在接收端入队时移走包头并复用原分配，减少跨线程修改缓存行。
- macOS、Linux 独立栈各通过 86 项普通测试及 1 项文档测试。
  隔离的 Linux TUN 在 IPv4、IPv6 上分别验证 Linux 和 Rust 发起的
  1200、1200、1200、5 字节分段，另通过 192 条并发连接、丢包、
  1280 字节 PMTU、1320 字节黑洞和 ECN。四个独立处理者的测试逐包校验数据。
- 两端 `trames-net` 分别通过 338、340 项，各有 1 项默认忽略。
  每端另有 7 项控制消息及 Guest 系统调用测试，覆盖 MSG_PEEK、截断及错误长度。
  检查 iOS、AArch64 与 x86_64 裸机网络库。裸机构建仍有 trames-memory 的
  allocator_api 特性警告。

### macOS ARM64 传输对照

以 Runtime `c601799` 为基线，用同一份本轮以太网夹具、系统分配器、release 构建。
[原始记录](trames-tcpip-roadmap-20261227/) 中 03 表示基线，04j 表示提交版本。
两列速率为各组中位数，变化为每轮配对变化的中位数。单位为十进制 MB/s。

| 路径 | 基线 | 04j | 配对变化 |
| --- | ---: | ---: | ---: |
| 内部以太网 TCP 单流 | 6127 | 6153 | +0.6% |
| 内部以太网 TCP 四流 | 16656 | 16647 | −0.1% |
| 内部以太网 TCP 八流 | 24048 | 24237 | +1.1% |
| Unix 链路 TCP 单流 | 1364 | 1691 | +24.3% |
| Unix 链路 TCP 四流 | 1309 | 1571 | +19.1% |
| 跨进程 TCP 单流 | 1396 | 1789 | +28.2% |
| 跨进程 TCP 四流 | 1296 | 1613 | +23.6% |
| 内部以太网 UDP 64 B | 31.54 | 31.35 | +0.1% |
| Unix 链路 UDP 64 B | 31.02 | 31.74 | +1.0% |
| 跨进程 UDP 64 B | 38.47 | 38.27 | −0.8% |
| 宿主回环到虚拟套接字 TCP 下载 | 1146 | 1537 | +34.3% |

`perf04j.csv` 交错运行 6 轮，每项吞吐 0.65 秒或每项 RTT 11500 次。
Unix 链路和跨进程的两种 TCP 流数在 6 轮均有提升。
内部以太网 TCP 往返 P50、P99 的配对变化分别为 +2.2%、+2.3%。
`latency04j.csv` 单独交错 12 轮，每项 48000 次，P50 为 1.94 → 1.94 µs
（配对 +3.3%），P99 为 3.15 → 2.92 µs（配对 −6.7%）。小包延迟未见一致改善。
保留 04i 中间构建的相同三组记录。其额外抽取的收发函数在 Unix 链路
UDP 64 B 出现 −6.6%，最终提交已合回函数主体。

`download04j.csv` 交错运行 8 轮，每轮从宿主回环服务端接收 224 MiB 加 17 字节，
核对内容和半关闭。8 轮均有提升。该夹具计入宿主套接字、虚拟网关及用户态协议栈，
不计入 Guest CPU 执行、物理网卡或公网路径。数据限于本机，不能外推到其他宿主。

复测时在本次 Runtime 上对两个源码目录分别执行
`python3 scripts/benchmark-ethernet.py --runtime <源码目录> --build-only`，
保留两个二进制文件。用 [compare.py](trames-tcpip-offload-20261226/compare.py)
传入基线、候选及 `--rounds 6 --seconds 0.65 --iterations 11500`。
单独延迟用 `--paths internal_ethernet --rtt-only --rounds 12 --iterations 48000`。
下载分别传入 `1 0.875 1 gateway_nat:tcp:download:1`，每四轮顺序为 AB、BA、BA、AB。

## 0.5.0 可选拥塞控制、以太网和异步驱动

独立栈 [0d4ab54](https://github.com/project-trames/trames-tcpip/commit/0d4ab542e806d81777c2fd2195520de9ff6e4cf8)
在 macOS 与 Linux ARM64 各通过默认功能 95 项及一个文档示例，
全部功能 113 项及两个文档示例。Linux 上另用 Rust 1.88.0 复测全部功能及
两个裸机目标。Clippy、文档警告检查、发布元数据及远端 CI 均通过。
单独在优化构建复跑第 0.3 节的 50000 组双向模拟，覆盖 Reno、CUBIC 与 BBR。

- 实验性的 BBR 使用原始 BBR 模型，估算交付速率、最小 RTT 和带宽，按毫秒调度。
  应用限速依然有效。仅启用 BBR 的套接字保存采样历史。
  这个版本没有验证与 Linux BBR 的逐包一致性、共享瓶颈公平性或亚毫秒节奏。
- `ethernet` 为单主机提供 ARP、IPv6 邻居发现和可达性管理。
  `autoconf` 增加 DHCPv4 与 ARP 地址冲突检查、RS/RA、DAD、SLAAC、RDNSS。
  八项虚拟时钟测试涵盖地址冲突、续租、重绑定、租期及前缀失效和换链路等。
  `async` 提供单一驱动者的可取消等待、收发和背压，五项测试覆盖
  注册期间到达的事件、超时、取消、旧句柄和半关闭。
  三项功能默认关闭。Runtime 保留原有以太网、配置和调度路径。
- 在 Linux 的独立网络命名空间里使用 TAP 与临时 dnsmasq 2.91，
  从空地址表开始做真实 DHCPv4、RA 双栈配置。BBR 和 CUBIC 运行分别在
  6.319 秒和 6.419 秒内取得两族地址、网关与 DNS。BBR 组随后运行
  `--loss --concurrent --offload --pmtu --ecn`，CUBIC 组运行
  `--loss --blackhole --ecn`。两组均通过内容、确认与关闭检查。
  另在静态 TAP 和 TUN 上组合丢包、PMTU 与 ECN。测试发现路径 MTU
  重新分段期间会漏掉一次 ECE，现已独立记录拥塞事件并验证 CWR 与窗口变化。
- Runtime 虚拟 TCP 套接字默认仍选 CUBIC。通过 `TCP_CONGESTION` 选择
  `bbr`，验证 IPv4/IPv6 监听继承、在线切换、限速与错误后保留原选项。
  macOS 上 `trames-net` 通过 339 项，Linux 上通过 341 项，各有一项默认忽略。
  两端均验证 Guest 系统调用对选项名及长度的读写。另检查了 iOS、
  AArch64 和 x86-64 裸机的网络库构建。

### 裸机镜像链接复核

新增可选特性后的 `trames-tcpip-core` 声明了空的 `default` 组。
常规库检查通过，但完整的 `kernel_inputs` 会拒绝 Guest 依赖图内的
`default` 标记。现在由 `trames-net` 显式关闭默认特性，原链接检查保持不变。
用 `python3 tests/abi/guest/arm_session.py <目录> --cpus 2 --memory-mib 1024 --product`
以及带 `--amd64` 的同一命令构建两份独立产品镜像。
AArch64 检查 4,269,391 条指令，x86-64 检查 4,611,954 条指令，两者均通过。
此处 x86-64 的证据限于镜像构建和静态指令检查。
显式关闭默认特性后，macOS 与 Linux 重新运行网络库测试，分别通过 339 与 341 项，各默认忽略一项。
