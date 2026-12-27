# Trames TCP/IP 0.7 的发送节奏、恢复与跨进程开销

在同一对 Hosted 进程之间，八条 TCP 大流的吞吐量中位数在 macOS 提高
**41.5%**，在 Linux ARM64 虚拟机提高 **36.9%**。传输每 MB 所用的
CPU 时间分别减少 **30.0%** 和 **26.9%**。单独测 64 字节往返时，macOS
的中位延迟增加了 0.75 µs。这里测量的是本机虚拟网卡及进程间传输，
没有使用外部网卡或公网。

本轮以含 0.6.0 的 [Runtime a47287d6](https://github.com/project-trames/trames-runtime/commit/a47287d6a961cb815b7838c9a00732f633069d61)
为基线。新版对应本目录所在提交的网络实现和
[独立栈 06c8cf6](https://github.com/project-trames/trames-tcpip/tree/06c8cf681c2392a3ed40c2074b8458fab628ae2c)。
两版都采用 [0.6 引入的自动多队列](trames-tcpip-queues-20261227.md)。

## 为什么会重传

驱动先读取时间，再逐个取得队列。在这段间隔内，应用线程可以先借到该队列，
以稍晚的时间戳发送数据。驱动随后发出的包可能带着更早的 TCP 时间戳。
一次跟踪中，接收端已经见过 41，随后一段数据的序号正好符合下一个期望值，
时间戳却只有 40。PAWS 因此丢弃了本应按序交付的数据。

[驱动](../../crates/trames-net/src/virtualnet/wire_tcp.rs) 现在取得每条队列的访问权后再取时。
网卡、进程内连接和 Wire 队列共用单调时钟的起点，调度精度为微秒。
线上 TCP 时间戳仍按毫秒递增，PAWS 的接收规则不变。
[回归测试](../../crates/trames-net/src/virtualnet/wire_tcp_tests.rs)
让驱动拿到一份较早的就绪快照，再让已取得队列的时钟越过 cork 截止时间。
测试断言本轮立即发出报文，无需真实睡眠。

在插入诊断日志的独立副本上，改变取时位置前后各跑了五轮 macOS 八流，
每轮 1.25 秒。客户端重传分段数从 1,211、955、636、816、991 变为
11、3、2、2、11，合计从 4,609 降至 29。修正后的五轮没有再看到
时间戳倒退的日志。日志会影响调度，这组数字只用来排查原因。
下表使用没有插入诊断代码的版本。

## 发送和接收路径

- [独立队列](../../vendor/trames-tcpip/crates/trames-tcpip-core/src/iface/tcp_queue.rs)
  每份额度对应一个完整 IP 包。先为输入预留处理次数，再按环形缓冲余量、
  设备额度、发送节奏和两个窗口准备最多 64 段。直接从重传缓冲区的两段
  切片生成各包，分别写入序号、IPv4 ID 和校验和。普通设备保留原来的输出方式。
- [Wire](../../crates/trames-net/src/virtualnet/wire.rs) 发送时保留 IP 缓冲区，
  把长度和以太网头作为另一段提交。短写保留原偏移，整帧仍计入每个方向的
  2 MiB 上限。接收时从读取缓冲区直接验证地址、类型、长度、校验和及所属连接，
  只为接收队列复制有效的 IP 数据。遇到第一帧例外就依次交还该帧和后续帧。
- 保留原有 TL2 格式、控制操作、抓包和过滤路径。没有新增后台线程、
  周期唤醒或共享的全局锁。详见[链路规则](../architecture/packet-networking.md#tcp-queues-between-hosted-processes)。

## 吞吐量和 CPU 时间

每格依次给出每秒传输的十进制 MB 和每 MB 消耗的 CPU 毫秒数。
变化取两列中位数的比值。每个平台、每个负载都进行了八对独立试验。
下表各行的八对试验中，新版每次都提高了吞吐量并降低了单位 CPU 开销。

| 平台 | 大流 | 0.6 MB/s 和 ms/MB | 0.7 MB/s 和 ms/MB | 吞吐变化 | CPU 变化 |
| --- | --- | ---: | ---: | ---: | ---: |
| macOS | 1 | 2,634 / 0.658 | 2,844 / 0.573 | +8.0% | −13.0% |
| macOS | 4 | 5,423 / 1.417 | 7,378 / 1.018 | +36.0% | −28.2% |
| macOS | 8 | 6,246 / 1.871 | 8,837 / 1.311 | +41.5% | −30.0% |
| macOS | 4 加小包 | 4,926 / 1.698 | 6,519 / 1.244 | +32.3% | −26.7% |
| Linux | 1 | 1,996 / 1.029 | 2,144 / 0.958 | +7.5% | −6.9% |
| Linux | 4 | 4,373 / 1.319 | 5,420 / 1.067 | +23.9% | −19.1% |
| Linux | 8 | 5,140 / 1.208 | 7,036 / 0.884 | +36.9% | −26.9% |
| Linux | 4 加小包 | 4,083 / 1.465 | 5,140 / 1.164 | +25.9% | −20.6% |

### 小包往返

单位为微秒。每轮分别统计 64 字节请求的中位数和 P99，表中取各轮的中位数。
混合负载中的同一队列可能承载大流和请求应答。应用流量不同，
单独的小包结果不能直接推算混合负载下的延迟。

| 平台 | 同时运行的大流 | 0.6 中位数 | 0.7 中位数 | 0.6 P99 | 0.7 P99 |
| --- | ---: | ---: | ---: | ---: | ---: |
| macOS | 0 | 9.042 | 9.792 | 14.750 | 14.562 |
| macOS | 4 | 56.959 | 58.979 | 209.125 | 179.583 |
| Linux | 0 | 4.146 | 4.125 | 8.666 | 8.646 |
| Linux | 4 | 64.913 | 54.913 | 505.245 | 437.269 |

### 重传和有限队列

八流用例合计两个方向、八轮的 TCP 发送段数，包括 ACK。
每百万段的重传数按本列实际发送量计算。两版在整套 160 个样本中
都通过字节校验，网卡和独立队列均未记录丢帧。

| 平台 | 版本 | 发送段数 | 重传段数 | 每百万段重传 |
| --- | --- | ---: | ---: | ---: |
| macOS | 0.6 | 49,524,535 | 1,416 | 28.59 |
| macOS | 0.7 | 51,788,081 | 6 | 0.12 |
| Linux | 0.6 | 37,765,533 | 662 | 17.53 |
| Linux | 0.7 | 42,027,131 | 54 | 1.28 |

另将八条大流强制放在同一条协商队列中，每轮发送 0.75 秒，各跑 40 轮。
[macOS](trames-tcpip-pacing-20261228/macos-pressure.csv) 核对
59,266,207,872 字节，重传 107 段。[Linux](trames-tcpip-pacing-20261228/linux-pressure.csv)
核对 59,923,675,848 字节，重传 9 段。两边的网卡及独立队列均未记录丢帧。
这是数据完整性和背压测试，运行时还有其他工作负载。

[跨版本和额外压力记录](trames-tcpip-pacing-20261228/compatibility.csv)
覆盖两端互换 0.6 与 0.7 的四流、请求应答和混合用例。两平台共 12 次都协商到
队列并收齐全部数据，Linux 一次四流测试记录了 1 个重传段。另以 0.7 跑
9 秒八流加应答，分别禁用队列、限制为两条和自动协商，并检查 UDP 应答。

**旧链路的例外**出现在 macOS 禁用多队列的一轮。此时没有独立队列，
客户端网卡记录 1,091 帧丢弃和 1,138 段 TCP 重传，最终收齐
9,707,665,399 字节。随后用 0.6、0.7、0.7、0.6 各跑一次 4 秒测试，
没有再出现丢帧。普通端口仍可能在背压下耗尽有限的发送空间。
这几轮与强制一条协商队列的压力测试分开计数。

## 复现跨进程对照

[测量脚本](trames-tcpip-pacing-20261228/ab.py) 复用
[0.6 的进程和计数器检查](trames-tcpip-queues-20261227/compare.py)。
同一份 [Rust 夹具](../../tests/fixtures/ethernet-process.rs)
分别链接两版 Runtime，使用系统分配器、release、thin LTO 和
Rust 1.101.0-nightly（4ebd25825）。macOS 27.0.1 运行在 Apple M6 的
12 个逻辑核上。Linux 7.0.0-44-generic 是同机 6 vCPU 的 ARM64 虚拟机。
两平台的吞吐对照分时执行，期间有独立的回归用例在运行。每轮交换
新旧次序并轮换用例顺序。短窗口反映本机条件，未扣除启动或调度影响。

- 两个进程各有一张虚拟网卡，数据走私有 Wire，控制命令走宿主回环。
  每次请求写 65,536 字节，持续一秒。吞吐时间包含工作线程启动、半关闭和
  对端的完成确认。混合用例只计算四条大流的有效载荷，另测一条 64 字节应答流。
  单独的小包用例在 64 次预热后测 10,000 次往返。
- 通过 `RUSAGE_CHILDREN` 统计客户端和服务端的用户及内核时间，
  覆盖建连、传输、应答线程与退出。CPU 时间除以应用实际收到的十进制 MB。
  两端的队列等待可以重叠，等待时间不计为 CPU 时间。
- 原始结果见 [macOS](trames-tcpip-pacing-20261228/macos.csv)
  与 [Linux](trames-tcpip-pacing-20261228/linux.csv)。
  以下命令从 Runtime 仓库根目录执行，需本地已有两版锁定的依赖。

```sh
set -eu
work=$(mktemp -d)
dir=docs/validation/trames-tcpip-pacing-20261228
mkdir "$work/old"
git archive a47287d6a961cb815b7838c9a00732f633069d61 | tar -xf - -C "$work/old"
old=$(CARGO_TARGET_DIR="$work/a" python3 -IB scripts/benchmark-ethernet.py --runtime "$work/old" --build-only)
new=$(CARGO_TARGET_DIR="$work/b" python3 -IB scripts/benchmark-ethernet.py --build-only)
python3 -IB "$dir/ab.py" compare "$old" "$new" > "$work/comparison.csv"
python3 -IB "$dir/ab.py" pressure "$new" > "$work/pressure.csv"
python3 -IB "$dir/ab.py" summary "$work/comparison.csv" "$work/pressure.csv"
python3 -IB "$dir/ab.py" summary "$dir/macos.csv" "$dir/linux.csv" "$dir/macos-pressure.csv" "$dir/linux-pressure.csv"
```

## 拥塞控制和丢包

[独立栈验证数据](https://github.com/project-trames/trames-tcpip/tree/06c8cf681c2392a3ed40c2074b8458fab628ae2c/validation/0.7)
包含逐流吞吐、120 秒长测、丢包分位数和 Linux TUN 实测。
CUBIC 仍为默认算法，BBR 需要显式启用。

- 发送方按纳秒累计每段所需的发送时间，向上取整到微秒设置下次发送时刻。
  积压的连接迟到时最多补一毫秒的发送量。空闲期间不积攒突发额度。
  TCP 时间戳的毫秒单位不变。收到确认或超时可以比下一次普通数据发送更早唤醒。
- 超时后，最初只补发一段。累计确认每次最多让修复窗口多开一个 MSS。
  已确认或仍待补发的空洞不占用在途修复额度。未协商 SACK 时，跨过整个修复
  窗口的累计确认会让发送方先探测下一个缺口。PRR 和 MTU 重分段仍独立计费。
- 每种时钟各跑一百万组双向随机丢包、乱序和复制，全部完成。沿用毫秒驱动时，
  无 SACK 和有 SACK 的 P99 清空时间分别从 2,418 和 937 ms 降至 2,165 和
  875 ms。无 SACK 的重传数上升约 2%，有 SACK 的中位数从 162 增至 173 ms。
  微秒组的包到达时间也有变化，P99 分别为 2,227.382 和 907.001 ms。
- 原有 12 组模拟共享队列的最低 Jain 指数从 0.665 升至 0.933，等分为 1。
  在 48 Mbit/s、80 ms RTT、两倍带宽时延积的队列中，用微秒时钟，
  早启动 480 ms 的 CUBIC 和后启动的 BBR 在第 3 至 15 秒分别得到
  44.799 和 1.095 Mbit/s。延长到第 111 至 123 秒仍为 38.955 和
  7.248 Mbit/s。长 RTT、深队列下的公平性仍是限制。
- 在 160 次真实 Linux 双栈回显中，所有数据和 FIN 检查通过。12 Mbit/s、
  80 ms 且双向受损时，BBR 的五轮中位数从 4.814 降至 4.304 Mbit/s。
  CUBIC 在这组从 3.924 变为 3.936 Mbit/s。

## 接入验证

- 独立栈在 macOS、Linux 的全特性测试各通过 142 项和两个文档示例，
  另有默认特性及 Rust 1.88 检查。[独立栈 CI](https://github.com/project-trames/trames-tcpip/actions/runs/52146829666)
  通过。32 位 WASI 与原生的 28 组共享队列结果一致。全部 140 组摘要和
  320 条分段测量在两台 ARM64 系统上逐行相同。
- 对比全特性 rustdoc JSON，抽取到的 371 个已有公开函数、固有方法和
  trait 方法签名保持一致，新增 `Instant::from_duration`、`from_micros`
  和 `total_micros`。`BbrInfo` 新增 `minimum_rtt_us`，完整解构或字面量构造
  需要相应调整。毫秒驱动应使用 `at.total_micros().div_ceil(1000)` 取得
  绝对截止时间，避免截断后过早重复唤醒。
- Linux TUN 实测 CUBIC 和 BBR，覆盖主动和被动连接、双栈半关闭、UDP 分段、
  ICMP、ECN、4 个数据段丢失、收到通知后 MTU 从 1,500 降至 1,280，
  以及八批各 24 条并发连接。TAP 同时覆盖 ARP/NDP、未收到通知时从
  1,500 降至 1,320 的恢复、DHCPv4、SLAAC 和 DNS。四组分别捕获的退出码均为 0。
- `trames-net` 全特性常规测试在 macOS 通过 375 项、Linux 通过 377 项。
  默认忽略的 [50 ms 网关测试](trames-tcpip-pacing-20261228/wan.csv)
  另用 release 跑过。每种缓冲各传三次 4 MiB。64 KiB 和 256 KiB 下的
  吞吐中位数在 macOS 分别为 10.35 和 40.94 Mbit/s，Linux 分别为
  10.17 和 38.08 Mbit/s。两个平台的网络 Clippy 检查通过。
- 另检查 iOS、Android ARM64、Windows x86-64 和两个裸机目标。
  ARM64 Guest 镜像静态检查了 4,282,131 条指令，没有发现 hypercall。
  x86-64 检查了 4,629,595 条指令，没有发现直接 Linux 调用。
  这轮 x86-64 只做了构建和静态检查。

### 逐包验证

[315 个场景](trames-tcpip-pacing-20261228/packetdrill.csv)
在 macOS Hosted、macOS HVF Guest、Linux KVM 各有 314 项通过。
三端都按预期拒绝故意写错 UDP 长度的负对照。
[对照工具](../../tests/network/compare-packetdrill.py) 同时复核了
上一轮原生 ARM64 Linux 的记录。四端使用同一份 packetdrill 二进制和
脚本，严格匹配，容差 50 ms，软件 TUN 模式。此项不覆盖设备卸载。

每个用例使用隔离的网络命名空间。运行程序取自
[Mac ebed04f](https://github.com/project-trames/trames-mac/commit/ebed04f49dcaebd2e14c2d714bd93def61223731)
和 [Linux f51b4bd](https://github.com/project-trames/trames-linux/commit/f51b4bdd529e4794dcf113abc708008969e50faa)
的临时源码副本，链接本轮 Runtime 网络实现。产品引用在验证后单独更新。
[构件与抓包摘要](trames-tcpip-pacing-20261228/packetdrill.json)
包含运行程序、验证脚本和有序抓包的 SHA-256。HVF Guest 使用双核、
1,024 MiB 的镜像，SHA-256 为
`73af448ea1669f20efd8791377d549aa77c305d5a36d130baa83ca508661eda9`。

一个带 `set -eu` 的 Linux 登录 shell 在 KVM 执行完毕并输出汇总后返回 1。
用空命令显式 `exit 0` 可复现，普通 shell 返回 0。两端分别从原始运行目录
和导出的记录重建 PCAP、逐项对照，均返回 0，汇总的 CSV 和 JSON 逐字节相同。
此前 TUN 联合命令也发生过一次外层返回 1，已逐组重跑并核实。

### gVisor ARM64

使用同一组测试程序和私有网桥，双核运行。37 个套件逐个核对可执行文件摘要和
用例名，按最多 32 项分组，基准超时 25 秒。设备用例单独运行，基准超时
16 秒。未改变测试断言，未用专用模式替代默认结果。

| 范围 | 数量 | 通过 | 跳过 | 失败 | 超时 |
| --- | ---: | ---: | ---: | ---: | ---: |
| [套接字与传输](trames-tcpip-pacing-20261228/gvisor.csv) | 3,614 | 3,528 | 86 | 0 | 0 |
| [TUN 与 PACKET_MMAP](trames-tcpip-pacing-20261228/gvisor-devices.csv) | 38 | 34 | 0 | 2 | 2 |
| 合计 | 3,652 | 3,562 | 86 | 2 | 2 |

本次 3,614 项首轮即与既有基线逐项相同，无需单项重跑。
[跳过明细](trames-tcpip-pacing-20261228/gvisor-exceptions.csv)
保留了上游跳过位置。设备用例中的 `CreateWithExclFlag` 和
`LargeWritesFailWithEMSGSIZE` 失败，`TUNNoPacketInfo` 和 `MmapCopy`
超时。四项结果与[此前相同二进制的原生 Linux 对照](trames-tcpip-20261226.md)一致，
仍按失败和超时计数。
