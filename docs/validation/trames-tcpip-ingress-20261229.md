# Trames TCP/IP 0.14 的网关并发、入栈和 ACK 时序

本次比较以 [Runtime 02c766c6](https://github.com/project-trames/trames-runtime/commit/02c766c662ea022c44121d0b1466e832c2eaf144)
和 [trames-tcpip 0.13](https://github.com/project-trames/trames-tcpip/tree/59f4e3fe24df7a982888941986cbfc7037d8f133)
为基线。新版本使用 [trames-tcpip bf939588](https://github.com/project-trames/trames-tcpip/tree/bf939588c9f2934f6278a697cd4ef3e7c35ebb35)
和本报告所在的 Runtime。两边都用默认 CUBIC，只有最后的受限链路实验显式选择 BBR。

三种路径分别测量。Hosted 使用本机回环或 Unix socket，单位为十进制 **GB/s**。
Guest 经 HVF 虚拟网卡访问宿主，单位为 **Gbit/s**。共享链路按 **Mbit/s** 计。
测试机是 Apple M6，12 核、24 GiB，运行 macOS 27.0.1。Linux 数据来自同一台机器上的
六 vCPU ARM64 虚拟机，内核 7.0.0-44-generic。Rust 编译器为 1.101.0-nightly
(4ebd25825)。主机、虚拟机和 Guest 吞吐测试分开运行。所有线路均在本机，未经过物理网卡。

## Hosted 网关和跨进程链路

这组基准直接调用 `trames-net`，不包括应用系统调用和文件系统。Hosted 根网络命名空间
的原生套接字仍走宿主 BSD 路径。以前，虚拟网络的出站 TCP 连接要在同一把网络锁下
推进协议处理和宿主套接字转发。
现在，握手和准入仍在共享的网络表中进行。能走私有直连路径时，同一连接的两端 TCP
状态和宿主转发套接字一起交给当前调用者。每条连接只有一个读取宿主数据的执行者。
短写、紧急数据、半关闭和错误沿用原网关逻辑。其他连接可以并行推进，无需增加转发线程。

捕获、原始套接字、包过滤、策略路由、地址改写、外部链路和故障注入均保留逐包处理。
控制操作或驱动接手时，原套接字、未读数据和就绪事件一同归还。单连接、默认低水位
的独立读等待可以直接等待宿主描述符，等待时释放连接锁。详见
[数据路径和交接条件](../architecture/packet-networking.md#private-outbound-gateway-connections)。

每种负载跑六对，版本顺序逐对交替。表中分别取两版的中位数，倍数由未舍入的中位数
相除。CPU 秒/GB 包含整个基准进程及已回收子进程的用户态和内核态时间，包括建连、
预热、数据校验、排空和退出。吞吐使用传输计时区间。原始结果见
[macOS](trames-tcpip-ingress-20261229/mac-pairs.csv) 和
[Linux](trames-tcpip-ingress-20261229/linux-pairs.csv)。

| 系统 | 路径 | 流数 | GB/s，0.13 → 0.14 | 倍数 | CPU 秒/GB，0.13 → 0.14 |
| --- | --- | ---: | ---: | ---: | ---: |
| macOS | 网关下载 | 1 | 1.499 → 7.567 | 5.05× | 0.703 → 0.166 |
| macOS | 网关下载 | 4 | 1.391 → 21.144 | 15.20× | 0.774 → 0.213 |
| macOS | 网关下载 | 8 | 1.289 → 20.675 | 16.04× | 0.837 → 0.284 |
| macOS | Wire 大流 | 1 | 3.040 → 3.090 | 1.02× | 0.539 → 0.532 |
| macOS | Wire 大流 | 4 | 8.566 → 8.689 | 1.01× | 0.894 → 0.883 |
| macOS | Wire 大流 | 8 | 9.817 → 9.846 | 1.00× | 1.191 → 1.184 |
| macOS | Wire 混合 | 4 | 7.282 → 7.322 | 1.01× | 1.124 → 1.121 |
| macOS | 同进程 Unix 链路 | 4 | 6.674 → 7.386 | 1.11× | 0.920 → 0.964 |
| Linux | 网关下载 | 1 | 1.274 → 5.573 | 4.37× | 0.859 → 0.280 |
| Linux | 网关下载 | 4 | 1.073 → 16.774 | 15.63× | 1.081 → 0.304 |
| Linux | 网关下载 | 8 | 1.022 → 19.223 | 18.80× | 1.144 → 0.293 |
| Linux | Wire 大流 | 1 | 3.027 → 3.057 | 1.01× | 0.678 → 0.671 |
| Linux | Wire 大流 | 4 | 6.893 → 6.924 | 1.00× | 0.846 → 0.846 |
| Linux | Wire 大流 | 8 | 8.195 → 8.370 | 1.02× | 0.759 → 0.744 |
| Linux | Wire 混合 | 4 | 6.532 → 6.645 | 1.02× | 0.926 → 0.901 |
| Linux | 同进程 Unix 链路 | 4 | 6.393 → 5.753 | 0.90× | 0.896 → 0.928 |

网关下载的所有连接共享一个虚拟网卡、一个网关和同一个宿主监听端口。每流先传
512 KiB，全部就绪后才开始计时。每流再接收 512 MiB 加 17 字节，计时从发出
首个启动信号到最后一条流读完。读取方逐字节核对不同的流内容，并在计时之外确认
半关闭和 EOF。两版所有网关样本的丢包计数均为零。卸载计数包含预热，遇到控制交接
仍可能有部分流量走逐包路径，故不能用计数代替应用收到的字节数。

Wire 在两个进程间发送以太网帧。0.14 在读缓冲区内解析 IP 和 TCP 首部并验证校验和，
选队列和入队共用同一个 `TcpIngress`。队列轮询时仍执行 TCP 协议检查。大流和
Unix 链路的发送窗口为一秒。混合负载另开一条连接连续往返 64 字节，回显数据不计入
大流吞吐。下表先取每轮所有往返时间的分位数，再取六轮中位数。

| 系统 | p50，µs | p99，µs | p99 范围，旧版 / 新版，µs |
| --- | ---: | ---: | ---: |
| macOS | 54.3 → 54.6 | 170.2 → 168.6 | 166.8–174.8 / 167.5–170.8 |
| Linux | 67.6 → 63.6 | 373.2 → 406.1 | 179.0–506.7 / 234.3–570.6 |

提升集中在同一网关转发的连接。macOS 四流达到单流的 2.79 倍，
八流没有进一步提升。Linux 四流达到单流的 3.01 倍，八流继续升至 19.22 GB/s。
两个系统上所有网关配对的应用吞吐都有提升。跨进程 Wire 大流在两个系统和三种流数下
的中位数变化都在 3% 内。

### Linux 四流复测

一秒组中，同进程 Unix 链路从 6.39 降到 5.75 GB/s，Wire 混合负载的 p99 也上升。
随后把两项的发送窗口延长到四秒，各跑 12 对，保留[全部复测记录](trames-tcpip-ingress-20261229/linux-repeat.csv)。
这里同时给出分组中位数与逐对相对变化的中位数，两者受波动的影响不同。

| Linux，四秒窗口 | 0.13 | 0.14 | 逐对变化中位数 | 逐对变化范围 |
| --- | ---: | ---: | ---: | ---: |
| 同进程 Unix，GB/s | 6.991 | 7.060 | +0.8% | −33.8% 到 +54.5% |
| Wire 混合，GB/s | 6.757 | 6.808 | +0.4% | −4.4% 到 +7.4% |
| Wire 混合 p99，µs | 303.17 | 347.38 | +3.8% | −66.7% 到 +104.5% |

同进程链路的下降没有在四秒组重现。混合负载中，p50 从 50.04 降至 46.58 µs，
p99 有六对升高、六对降低，尚不能排除尾延迟回退。旧版和新版分别完成 705,561 与
715,148 次回显。两端 TCP 发送段数合计分别为 242,831,313 和 245,090,714，
重传 9 和 16 段。两版的交换层和 Wire 队列丢帧计数都是零。不能仅凭这些计数确定
尾延迟变化的原因。

## 实际 Guest 传输

HVF 运行 AArch64 Session，分配 2 vCPU、1024 MiB 内存。使用同一个已装好
iperf3 3.19.1 和 curl 8.14.1 的 Alpine 3.22 环境，分别配套构建内核、监控器和
Mac 命令行。每对交替安排版本顺序。iperf3 每轮四秒，按接收端统计。
HTTP 每轮将宿主本地 256 MiB 文件下载到 `/dev/null`，检查接收长度。
启动和环境准备不计入时间。[六对原始记录](trames-tcpip-ingress-20261229/guest.csv)
包含每条 iperf3 连接实际收到的字节数。

| 方向 | 流数 | Gbit/s，0.13 → 0.14 | 变化 | 最慢单流，Gbit/s | Jain 指数 |
| --- | ---: | ---: | ---: | ---: | ---: |
| 宿主 → Guest | 1 | 9.89 → 17.45 | +76.4% | — | — |
| 宿主 → Guest | 4 | 8.27 → 11.62 | +40.5% | 1.61 → 2.29 | 0.984 → 0.978 |
| Guest → 宿主 | 1 | 12.69 → 16.87 | +33.0% | — | — |
| Guest → 宿主 | 4 | 12.15 → 15.62 | +28.5% | 2.26 → 3.32 | 0.964 → 0.973 |
| HTTP 下载 | 1 | 8.33 → 10.00 | +20.1% | — | — |

每轮用相同的接收时间窗计算四条流的速率。Jain 指数是速率和的平方除以流数与各速率
平方和的乘积，1 代表均分。最慢流速率和 Jain 都先按轮计算，再取六轮中位数。
旧版四流入站在 3.63 到 8.66 Gbit/s 之间，包含第二轮四条流同时变慢的样本。
新版在 11.04 到 12.10 Gbit/s 之间。所有 Guest 项目均为六对中六次提速。四流入站的 Jain 中位数略降。

Guest 和监控器各自在策略允许、早先输入已处理时借用检查过的 TCP 聚合包。
发送端把 virtio 头、以太网头和 IP 数据分别写进一个描述符，减少中间连续缓冲区的
构造。宿主始终先复制完整的 Guest 发送描述符，验证和消费使用同一份宿主快照。
接收端仍保留 TCP 队列、重组和应用读取的成本。未协商的设备使用原路径。

单流和四流都快于基线，但四流总速率仍低于本版的单流。这里仍然共享一对 virtio
队列和一个监控器，测试也只分配了两个 vCPU。数据不足以把瓶颈归因于其中某一项。
[协议栈独立测量](https://github.com/project-trames/trames-tcpip/blob/bf939588c9f2934f6278a697cd4ef3e7c35ebb35/validation/0.14/README.md)
单独比较了借用输入与复制进设备队列的耗时。

## 实际 Linux TCP 和 Trames BBR 共享瓶颈

使用 Linux 内核的 TUN 驱动和 TCP 套接字。两个发送端是 Linux CUBIC，两个是 Trames
BBR。四条连接各自的另一端都运行对方的 TCP 实现。
每次切换版本都同时替换 Trames 发送端和接收端，Linux 内核和配置保持不变。所有数据包共享一个按 IP 字节计费、
48 Mbit/s 的 FIFO，基础 RTT 80 ms，缓冲区为一个带宽时延积。服务时钟在用户态实现，
经过 TUN 的 TCP 状态机和应用收发按真实时钟运行。

第一组发送端在 0.5 秒启动，另一组晚 500 ms。前两秒回程只增加单向传播时延。
随后保持原样，或把两个方向的回程包按 40 或 80 ms 的周期延后到下一个发送时刻。
保持 FIFO 顺序，数据方向的服务速率不变。每种顺序和时序各跑四对。每条流以第 3 到
15 秒应用收到的有效载荷计速，验证内容直至完全排空。除丢包为四轮总计外，表中均为
每版四轮的中位数。各算法分别列其两条流的合计速率，Jain 用全部四条流计算。末段取第 12 到 15 秒。
每列独立取中位数，两个算法列相加可能与总速率不同。
[逐秒样本和每流计数](trames-tcpip-ingress-20261229/linux-share.jsonl)
保留启动、排空和计时偏差的信息。

| 回程周期 | 先启动 | 总 Mbit/s | BBR Mbit/s | Linux Mbit/s | Jain | 末段 Jain | FIFO 丢包数 |
| --- | --- | ---: | ---: | ---: | ---: | ---: | ---: |
| 平滑 | BBR | 46.51 → 46.43 | 23.62 → 24.21 | 22.90 → 22.14 | 0.996 → 0.989 | 0.982 → 0.979 | 611 → 901 |
| 平滑 | Linux | 46.63 → 46.40 | 36.74 → 33.86 | 10.01 → 12.54 | 0.674 → 0.741 | 0.662 → 0.763 | 8083 → 7792 |
| 40 ms | BBR | 46.65 → 46.23 | 22.72 → 21.17 | 23.76 → 25.06 | 0.990 → 0.986 | 0.989 → 0.988 | 614 → 724 |
| 40 ms | Linux | 46.20 → 46.58 | 35.96 → 27.44 | 10.24 → 19.14 | 0.687 → 0.908 | 0.743 → 0.801 | 4440 → 4025 |
| 80 ms | BBR | 45.28 → 45.08 | 21.01 → 23.28 | 24.37 → 22.01 | 0.972 → 0.942 | 0.964 → 0.946 | 1200 → 734 |
| 80 ms | Linux | 45.64 → 46.32 | 28.00 → 29.49 | 17.86 → 17.08 | 0.916 → 0.884 | 0.903 → 0.878 | 3400 → 1979 |

六种条件下，两版的总速率中位数均超过 45 Mbit/s。影响更多体现在带宽分配上。
Linux 先发、40 ms 回程周期下，Linux 两条流的合计中位数从 10.24 增至
19.14 Mbit/s，四流 Jain 从 0.687 增至 0.908。80 ms 周期下，两种启动顺序的
Jain 中位数均下降。平滑回程中，Linux 先发的新版最低单次 Jain 为 0.567。
两版各自 24 次完整运行的 FIFO 丢包合计分别是 18,348 和 16,155 个，分组结果有升有降。
每秒采样的最大迟到量分别为 0.412 ms 和 3.201 ms。

独立栈的 [216 组双流仿真](https://github.com/project-trames/trames-tcpip/blob/bf939588c9f2934f6278a697cd4ef3e7c35ebb35/validation/0.14/README.md#a-shared-fifo-with-delayed-ack-delivery)
中，两条 BBR 流在 48 组固定周期的 ACK 场景下，平均利用率从 66.15% 升至 94.53%。
在另一些分散或不对称的回程条件下，仿真丢包增加。这里的真实内核、发送方组合、流数、
队列深度与仿真均有差异。不能将其中的利用率增幅直接外推到 Linux 混合流量。

0.14 的实验性 BBR 在 ProbeBW 时估算已确认的超额字节，给稳态窗口目标增加有限余量。
持续出现成组的 ACK 后，额外的在途数据限制也会扣除部分回程等待时间。
发送节奏、丢包恢复和接收方窗口继续生效。默认保持 CUBIC。

### 两分钟内的带宽变化

短测中，Linux 先发、回程周期 40 ms 时，全程与末段的分配有差异。
因此单独复测这一种条件，测量时间延长到 120 秒。表格按实际运行顺序列出
[两对长测](trames-tcpip-ingress-20261229/linux-long.jsonl)。
每次再按连续的十个 12 秒窗口计算两条 BBR 流占四流应用有效载荷的比例。

| 轮次 | 版本 | 总 Mbit/s | BBR 占比 | 十个窗口内的 BBR 占比范围 | 四流 Jain | 丢包 |
| --- | --- | ---: | ---: | ---: | ---: | ---: |
| 1 | 0.13 | 46.31 | 57.9% | 52.0%–68.6% | 0.944 | 1,352 |
| 1 | 0.14 | 46.40 | 51.1% | 39.4%–64.9% | 0.986 | 1,222 |
| 2 | 0.14 | 46.52 | 35.9% | 26.6%–58.6% | 0.907 | 965 |
| 2 | 0.13 | 46.26 | 58.3% | 46.7%–84.4% | 0.898 | 1,610 |

两对长测里 0.14 的全程 Jain 均较高、丢包较少，但全程均值掩盖了不同阶段的差异。
第一轮 0.14 的两条 BBR 流从首个窗口的 64.9% 降到末个窗口的 39.4%。
第二轮后五个窗口分别为 35.5%、28.5%、26.6%、30.4% 和 26.9%。
同轮 0.13 的前两个窗口却达到 84.4% 和 75.8%。谁先启动、何时取样都影响判断。
两轮不足以推断长期均分。每秒采样在四次长测中的最大迟到量为 3.03 ms。

## 复现和验证

### Hosted

在包含本报告的 Runtime 根目录运行。先准备好基线和当前工作树的 Cargo 依赖缓存。
两个版本链接相同的基准程序，均使用系统分配器和 release 优化。
`--build-only` 的输出文件名相同，需要在下一次编译前复制。

```sh
work=$(mktemp -d)
report=docs/validation/trames-tcpip-ingress-20261229
mkdir "$work/old"
git archive 02c766c662ea022c44121d0b1466e832c2eaf144 | tar -xf - -C "$work/old"
cp "$(python3 -BI scripts/benchmark-ethernet.py --runtime "$work/old" --build-only)" "$work/before"
cp "$(python3 -BI scripts/benchmark-ethernet.py --build-only)" "$work/after"
python3 -BI "$report/pairs.py" "$work/before" "$work/after" > "$work/pairs.csv"
python3 -BI "$report/summarize.py" "$work/pairs.csv"
TRAMES_BENCH_WIRE_PEER="$work/before" "$work/after" 1 0.75 2000 cross_process_wire:tcp:mixed:4
```

交换 `before` 和 `after` 可测试反方向。将 `mixed:4` 换成 `bulk:1` 或 `bulk:8`
可测试单流或八流的跨版本传输。
本次在 macOS 和 Linux 上各运行六次。两个系统合计收发 57,512,967,744 字节，
[12 次传输](trames-tcpip-ingress-20261229/compat.csv)都完整排空，发送与接收字节数相等。

Linux 补测在两版之间交替运行 12 对，每轮的发送窗口延长到四秒。
程序在传输结束时读取两个 Wire 进程的 TCP 与队列计数。

```sh
python3 -BI "$report/pairs.py" "$work/before" "$work/after" --pairs 12 --seconds 4 --wire-stats \
    --only internal_unix_link:tcp:bulk:4 --only cross_process_wire:tcp:mixed:4 > "$work/linux-repeat.csv"
python3 -BI "$report/summarize.py" "$work/linux-repeat.csv"
```

### Guest

在两个匹配的 Mac 工作树内分别执行以下构建步骤。Mac 基线为
[8f6f165e](https://github.com/project-trames/trames-mac/commit/8f6f165ef66252c7ccb70346a1a54a53437e8498)，
新版只同步 Runtime 引用和依赖。使用默认 Cargo 输出目录时，Mac 构建脚本会在
`target/release/examples` 中查找静态库。本次在独立的构建目录中运行脚本，调整了工作目录和静态库路径。

```sh
python3 -B runtime/tests/abi/guest/arm_session.py target/ingress-image --cpus 2 --memory-mib 1024 --product
cargo build --locked --release -p trames-mac --bin trames-mac-run
bash scripts/build-session-mac.sh target/ingress-image target/ingress/kernel
cp target/release/trames-mac-run target/ingress/trames
```

将 `BEFORE` 和 `AFTER` 分别指向两个 `target/ingress/trames`。在 Runtime 目录中，
使用单独的 `TRAMES_HOME` 和已停止的测试环境 `bench`。该环境需预装 iperf3 与 curl。
`HOST_IPERF` 指向宿主 iperf3。原始 JSON 和命令输出保存在新目录中。

```sh
python3 -BI "$report/guest.py" "$work/hvf" --measure "$BEFORE" "$AFTER" --host-iperf "$HOST_IPERF" > "$work/guest.csv"
python3 -BI "$report/summarize.py" "$work/guest.csv"
```

### Linux TUN

`STACK` 指向包含基线提交的独立 trames-tcpip 仓库。固定的
[0.9 驱动](https://github.com/project-trames/trames-tcpip/blob/59f4e3fe24df7a982888941986cbfc7037d8f133/validation/0.9/share.rs)
为两个版本提供相同的 TUN、FIFO 和校验逻辑。脚本核对原始测试文件的 SHA-256，仅在临时副本
中给回程队列增加可选周期。默认使用独立的用户与网络命名空间。本次使用
`--sudo-netns` 在隔离网络命名空间中配置 TUN，随后降权运行。需要启用 TUN 且默认
拥塞控制为 CUBIC 的 Linux 环境。

```sh
mkdir "$work/stack-old"
git -C "$STACK" archive 59f4e3fe24df7a982888941986cbfc7037d8f133 | tar -xf - -C "$work/stack-old"
python3 -BI "$report/linux-share.py" "$work/stack-old" "$work/linux-share.jsonl" --sudo-netns
python3 -BI "$report/linux-share.py" "$work/stack-old" "$work/linux-long.jsonl" --sudo-netns --seconds 120 --pairs 2 --slot-ms 40 --first Linux
python3 -BI "$report/summarize.py" "$work/linux-share.jsonl" "$work/linux-long.jsonl"
```

### 本地检查

- `python3 -BI "$report/summarize.py"` 复核本目录中保存的配对和汇总数据。
- `cargo test --locked --all-features -p trames-net` 在 macOS 通过 391 项，在
  Linux ARM64 通过 393 项。另行执行了带固定传播时延的网关测试。
- macOS 另通过 24 项 Linux 系统调用测试和 30 项 VFS 测试，覆盖套接字等待、
  epoll、背压和最后一个文件描述符关闭时的行为。复现命令为
  `cargo test --locked -p trames-vfs -p trames-linux --lib -- network::tests:: network_io::tests:: epoll::tests:: socket_wait::`。
- 回归覆盖连接独立推进、捕获切换、读取低水位、EOF 唤醒、描述符饱和、
  分片边界、异常以太网帧和错误卸载头。
- `trames-net` 的 Clippy、执行边界检查、iOS、Android、Windows 和
  AArch64、x86-64 裸机编译检查通过。平台编译检查不代表这些设备上运行过吞吐测试。
