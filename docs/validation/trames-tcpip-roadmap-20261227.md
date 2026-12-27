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

## 0.5 开发线的稳定性和互操作复核

独立栈 [22c906f](https://github.com/project-trames/trames-tcpip/commit/22c906f9205b452e37d7e3128ae3027df1970474)
与 [Runtime bc501b0](https://github.com/project-trames/trames-runtime/commit/bc501b009e396516cd6125ece72e3ee782d60981)
内置副本的 crates 和 tests 目录逐文件一致。以下记录沿用 0.5.0
版本号。没有创建发布标签或上传包，也未承诺 1.0 兼容性。

### 回绕、丢包和长连接

- macOS 与 Linux ARM64 各通过全部特性的 118 项常规测试和两个文档示例。
  另行运行三项默认忽略的长测。Linux 上复查 Rust 1.88、Clippy 和两种
  裸机目标。[独立栈 CI](https://github.com/project-trames/trames-tcpip/actions/runs/52084617659)
  通过。对两个 crate 执行发布演练，另用空的 Cargo 缓存从 GitHub 引用 main，
  锁定上述提交。将 README 的驱动示例作为外部 no_std 库，以默认特性和
  async + autoconf 各离线检查 aarch64-unknown-none-softfloat 和 x86_64-unknown-none。
- 双向数据流模拟覆盖丢包、ACK 丢失、抖动、重复包和软件分段。优化构建中
  从种子 0 至 999999 的 100 万组全部通过，用时 367.20 秒。CI 选取前 16384 组。
  零窗口探测设 200 毫秒最小间隔，避免在短 RTT 路径上过于频繁地探测。
- IPv4 CUBIC 和 IPv6 BBR 每个方向传输 4 GiB 加 196636 字节，分别使用普通包
  与软件分段。校验字节、序号回绕、关闭、连接回收和最终定时器。macOS 与 Linux
  分别用时 9.42 和 8.38 秒。时间戳测试在飞行数据尚未确认时将虚拟时钟推进到
  32 位毫秒时间戳边界，另测 Reno 和不同分段模式。约 49.7 天是模拟时间。
- [真实 Linux 对照，每 30 秒采样](trames-tcpip-roadmap-20261227/soak.csv)
  在独立网络命名空间中各保留一个 Rust 进程。每个地址族有一条持久 TCP
  连接和一个 UDP 套接字。每轮每族回显并校验 131089 字节，包括两端的地址族
  和流位置标记。每 16 轮发 UDP，每 64 轮每族加一条短连接，最后半关闭并检查 EOF。
  此外，两组都通过最初的 8 轮 24 并发连接、ECN、UDP 分段和丢包恢复检查。
  下表的字节仅计持久 TCP 流，统计每个地址族的单向应用数据。内存为 Rust 进程，
  不含 Python、内核和设备缓冲区。

| 栈源码 | 策略及设备 | 真实时长 | 轮次 | 每族每方向字节 | 另建短连接 | 末次 RSS / 峰值 KiB |
|---|---|---:|---:|---:|---:|---:|
| b1d0a99 | BBR / TUN | 1800 秒 | 280432 | 36761550448 | 8764 | 4232 / 5692 |
| 22c906f | CUBIC / TAP | 900 秒 | 112080 | 14692455120 | 3504 | 3144 / 3488 |

两组均使用 22c906f 的持续测试脚本。首组收到 ICMP 后在 1500 → 1280 的路径上恢复，
次组在无 ICMP 提示的 1500 → 1320 路径上恢复。两组都覆盖 IPv4 和 IPv6。
在 22c906f 上还用 TUN 复测了显式 ICMP 通知。复测命令在独立栈根目录执行。

```sh
TRAMES_TCP_SWEEP=1000000 cargo test --release --locked --test streams extended_recovery_sweep -- --ignored
cargo test --release --locked --test streams sequence_space_wrap_and_orderly_teardown -- --ignored
cargo test --release --locked --test streams competing_congestion_controllers -- --ignored --nocapture
cargo build --release --all-features --locked --example ip_echo
TRAMES_TCP_BBR=1 unshare -Urn python3 -I tests/linux-interop.py target/release/examples/ip_echo --loss --concurrent --ecn --pmtu --offload --soak-seconds 1800
unshare -Urn python3 -I tests/linux-interop.py target/release/examples/ip_echo --tap --loss --blackhole --ecn --offload --concurrent --soak-seconds 900
```

### 两条流共用瓶颈

[12 组仿真](trames-tcpip-roadmap-20261227/flows.csv) 在 macOS 和 Linux 的输出一致。
两台发送端相隔 500 毫秒启动，共用按字节计费、队尾丢弃的 FIFO。反向路径只有
传播延迟，时钟精度 1 毫秒。吞吐取第 3 至 15 秒，丢包计整个测试。
12 Mbit/s、20 毫秒 RTT、1 倍带宽时延积队列中，两条 CUBIC 流分别达到
5.469 和 6.091 Mbit/s。BBR 后加入时，CUBIC 和 BBR 分别为 1.693 和
9.950 Mbit/s，Jain 指数 0.665。BBR 先启动时两种算法各为 2.792 和 8.757 Mbit/s。
浅队列中存在明显偏向。维持 CUBIC 默认策略和 BBR 实验状态。

### TCP 和 UDP 套接字

- 虚拟 TCP 把 MSG_MORE 作为本次写入提示，保留 TCP_CORK 和 TCP_NODELAY 的独立状态。
  虚拟 UDP 支持 MSG_MORE 和 UDP_CORK，检查首段目的地址、空报文、超长时清理、
  解开 UDP_CORK 时发送以及与 UDP_SEGMENT 配合。Linux 和 Android 原生 TCP
  传递 MSG_MORE，其他宿主只接受提示。本轮没有补齐原生和混合 UDP 的聚合。
- 收到有效的 Packet Too Big 后，按下降后的 MTU 重发尚未确认且过大的区间。
  一次处理多个相邻区间，保留 SACK 和拥塞恢复时的 PRR 额度，避免完整尾段丢失 PSH。
  SACK 选项用 NOP 对齐。修复前的回归用例分别暴露选项字节不一致和只修复首段。
- [Ubuntu CI 的紧急数据测试](https://github.com/project-trames/trames-runtime/actions/runs/52080798820/job/161036803094)
  在网关下行超时，本地 Linux 的第二次运行复现。网关取一次就绪快照后可能连续读多次，
  在检查紧急标记和实际读取之间到达的紧急字节可能按普通数据交付。现在连接建立时
  不推测可读，每次读取消费一次可读通知，下一次读取需要重新取样。
  没有增加线程或忙等。确定性测试 a_short_gateway_read_consumes_the_native_readiness_sample
  修复前失败，修复后通过。原有双向紧急数据集成测试在 Linux 连续通过 500 次，
  macOS 连续通过 250 次。
- [网关下载复核](trames-tcpip-roadmap-20261227/download05oob.csv) 固定其他代码，
  仅替换 gateway.rs。12 轮交错测试，每轮 224 MiB 加 17 字节。两组中位数
  1169.3 和 1201.6 MB/s，配对变化中位数 +1.71%，修复后 7 轮更快。
  同机有其他任务，数据不足以证明加速。
- 最后一次 trames-net 全特性测试，macOS 库内 342 项加集成 17 项，Linux
  344 加 17 项，两边各默认忽略一项。iOS 和两种裸机网络库构建通过。
  重新链接产品 Guest，AArch64 检查 4271066 条指令，x86-64 检查 4613650 条。
  x86-64 仅检查构建和指令边界。

### 逐包四端对照

[执行与重建说明](../../tests/network/README.md)、
[逐项记录](trames-tcpip-roadmap-20261227/packetdrill.csv)、
[工具、运行器和抓包摘要](trames-tcpip-roadmap-20261227/packetdrill.json)。

四个平台使用同一个 ARM64 packetdrill，源自
[1658141](https://github.com/google/packetdrill/tree/165814187bf73e6ae8450f9adad1b5b50b2d9483)。
全部采用软件 TUN 模式，逐包严格匹配，时间容差固定为 50000 微秒。
原生 Linux 在测试 VM 中使用单用户映射的 unshare，替代默认的多 UID/GID 映射。
用户、网络、挂载、PID、IPC 和 UTS 命名空间保持隔离。原生启动脚本还适配了
临时路径，所以该端的 driver_sha256 单独列出。没有改动测试脚本和匹配器。

| ARM64 平台 | TCP | UDP | 预期不匹配 | 注入 | 观察 |
|---|---:|---:|---:|---:|---:|
| 原生 Linux | 240 | 74 | 1 | 1242 | 845 |
| Linux KVM | 240 | 74 | 1 | 1242 | 845 |
| macOS Hosted | 240 | 74 | 1 | 1242 | 845 |
| macOS HVF Guest | 240 | 74 | 1 | 1242 | 845 |

每端的 314 个正例在 IPv4 和 IPv6 各有 157 项。负例发送 4 字节 UDP 载荷，
脚本故意要求 5 字节，必须看到实际包及对应长度错误。表中包数包含负例及收尾报文。
按脚本摘要复核 1260 份记录，每份由原始十六进制记录重建 PCAP 并与其存档逐字节比较。
每项的收发方向和顺序均与原生 Linux 相同。四端连接的初始序号、时间和地址可不同。

- 有 8 项 ICMP 场景会校验地址、协议、端口、长度及适用的序号后，从实际发送包中
  取 IP 头与后 8 字节作为引用并重算外层校验和。上游合成的引用可能含零校验和
  或零 UDP 长度。适配只用于这些明确标记的注入报文，保留协议栈的原有校验。
- 首轮 Mac Guest 为 313 个正例、1 个预期不匹配、1 个时序失败。
  tcp-active-mss-256-out-512-ipv6 正确发出两段，但 ACK 注入比目标晚
  64.791 毫秒。上表采用最新 Guest 在相同容差下完整重跑的结果。
- 探索性的单次写入 2 × MSS + 17 字节时，Linux 可能在第二个整段设置 PSH，
  Trames 仅在尾段设置。正式用例先写两个整段，再于 ACK 前写入 17 字节。
  两次写入的结果不能证明单次长写入的 PSH 完全一致。卸载由独立测试覆盖。

### gVisor 回归和产品网络

复用[上一轮](trames-tcpip-20261226.md)的 gVisor ARM64 二进制和 37 组
传输及套接字用例。逐个核对二进制 SHA-256 和启用清单，确认 3614 项无重复或遗漏。
macOS 内部网络使用两颗虚拟 CPU、新存储、原 Alpine 根文件系统、32 项分批和
25 秒单项超时。[各组计数](trames-tcpip-roadmap-20261227/gvisor.csv) 的
case_status_sha256 按计划顺序拼接首轮的用例名、制表符、状态和换行后计算。
[跳过位置及复测](trames-tcpip-roadmap-20261227/gvisor-exceptions.csv) 同时保留首轮结果。

- 首轮 3526 通过、86 跳过、2 超时。UdpPortReuseMultiThread 两个 IPv6 组合超时。
  用最新 Mac 运行器、相同二进制和超时，逐个重跑五种地址组合，再将五种放入同一批。
  两次均 5/5 通过。两项单独运行各约 1.5 秒，同批各约 1 秒。未确定首轮超时原因。
  逐项合并复测后 3528 通过、86 跳过，与上轮同名用例的状态完全相同。
  本次不重复累计前次的 38 项 TUN 和 PACKET_MMAP 设备用例。
- 四端逐包的 KVM、Hosted 以及 gVisor 首轮使用最后一次原生网关读取调整前的构件。
  这些测试使用独立虚拟网络。逐包 Guest、gVisor 复测和以下产品验收使用调整后的构件。
  两个 Mac 运行器的 SHA-256 分别见 packetdrill.json 中的 mac-hosted 和 mac-guest。
- [产品脚本和运行器摘要](trames-tcpip-roadmap-20261227/networks.csv)
  包含 macOS 的 22 项操作，覆盖原生回环、跨进程桥接及隔离、端口复用、运行时
  发布与挂载，20 成功、2 按预期拒绝。Linux 产品基于 0bb560ca 和相同的 Runtime
  生产代码，在 ARM64 KVM 上运行 scripts/validate-networks.py。IPv4 和 IPv6 原生
  TCP/UDP 四项对照通过。SMCCC 与 MMIO 各测 1 和 4 颗 CPU，包括双栈桥、NAT
  和端口发布。每组 93 次操作，79 成功、14 按预期拒绝。四行使用同一份完整
  operations.json 的摘要，合计 372 次。
- 两轮 KVM 的各项退出码一致。验证程序返回 0，构建回执中的二进制摘要与实际一致。
  测试机的登录 shell 在 set -eu 下显式 exit 0 仍会返回 1。用空命令复现并对比普通
  shell 后单独记录了验证程序的退出码。没有调整用例断言。

### 32 位窗口增长复核

后续同步 [b038264](https://github.com/project-trames/trames-tcpip/commit/b03826466eaa1bedd04c119f633817bbc2423639)。
协议实现只改动 congestion.rs。先在 wasm32-wasip1 复现三个问题，再用 64 位中间量
计算累计确认产生的窗口增量和 CUBIC 丢包后的阈值。窗口余数仍以原来的字段保存。

| 32 位用例 | 修复前 | 修复后及 ARM64 |
|---|---:|---:|
| CUBIC 一次确认 200000 字节后的窗口 | 1004294 | 1005120 |
| Reno 一次确认 3700000 字节后的窗口 | 4001073 | 4001350 |
| CUBIC 按 1000000009 在途字节计算阈值 | 调试构建乘法溢出 | 700000006 |

- macOS 和 Linux ARM64 分别通过 121 项常规测试及两个文档示例。WASI 单线程运行
  119 项常规测试、两个文档示例和三项长测，其中丢包扫描为默认 1024 组。
  创建线程和捕获 panic 的两个测试仅在原生运行。另通过 wasm32-unknown-unknown
  无标准库构建、两个裸机目标检查及两个 crate 的打包演练。
- 12 组共享队列对照中，原先一组结果随位宽改变。在 48 Mbit/s、80 ms、
  一倍带宽时延积的队列中，CUBIC 与 BBR 的吞吐从 WASI 的 20.045 和 26.530
  变为 17.995 和 28.599 Mbit/s。修复后 12 组的吞吐、公平指数及丢包数输出
  与两台 ARM64 主机逐行一致。独立栈 CI 运行
  [跨位宽对照](https://github.com/project-trames/trames-tcpip/blob/b03826466eaa1bedd04c119f633817bbc2423639/validation/check-width.sh)。
- Linux ARM64 的 TUN 复测覆盖双栈 1500 → 1280 显式通知及 1500 → 1320
  无通知两种路径，均恢复。每轮同时验证 ECN、丢包、UDP 分段与 8 组各 24 条并发连接。
  Runtime 的 trames-net 全特性复测在 macOS 通过 359 项、Linux 通过 361 项，
  各保留一项忽略。两端网络 Clippy 通过，另检查 iOS 和两个裸机目标。
  上文的四端逐包、gVisor 及产品验收记录仍对应原先的构件。

### 裸机回调可移植性

[489f919](https://github.com/project-trames/trames-tcpip/commit/489f919d65ee7c9fb0802f32f0d4d42d83fb61bc)
将过滤器和错误观察者的共享指针统一为 `socket::Shared`。原先在
`thumbv6m-none-eabi` 上有四处无法导入 `alloc::sync`。在没有指针宽度
原子操作的目标上使用 `Rc`，限定在同一执行上下文。Runtime 现有平台继续
使用 `Arc`，无需新增锁或线程。所有目标仍需由调用方提供分配器。

- 在五个 32 位目标上以全部特性构建两个库，另建独立的 no_std 调用方，
  将同一回调绑定到 TCP、UDP、ICMP 和原始 IP。四类绑定在
  `thumbv6m-none-eabi`、`thumbv7em-none-eabihf`、大端 `armebv7r-none-eabi`、
  `riscv32imac-unknown-none-elf` 和 `wasm32v1-none` 均编译成功。
  另要求 Socket 与 SocketSet 实现 Send 和 Sync，首个目标按预期拒绝，
  其余四个目标通过。这些是编译检查，未在板上运行。
- macOS 与 Linux ARM64 各通过 122 项常规测试和两个文档示例，WASI
  通过 120 项常规测试及共享队列对照。trames-net 在 macOS 和 Linux 的
  测试结果与上一节相同。另用 NDK 28.2 API 30 构建 Android ARM64 网络库，
  用 MSVC 目标构建 Windows x86-64 网络库，检查 iOS 和两种裸机目标。

## 0.6.0 跨进程 TCP 多队列

[多队列验证记录](trames-tcpip-queues-20261227.md) 对比同一对 Hosted 进程在
0.5、0.6 单队列和 0.6 自动分配下的吞吐量、CPU 时间与往返延迟。
另有跨版本连接、共享监听端口、队列交还和写入背压的检查结果。

## 0.7.0 微秒调度与丢包恢复

[0.7 验证记录](trames-tcpip-pacing-20261228.md) 追踪队列并发时的 TCP 时间戳倒退，
比较两版的吞吐、CPU 时间、重传和短请求延迟。另有双栈丢包扫描、共享链路的
分时吞吐与长 RTT 限制，以及四端逐包对照和 gVisor 结果。
