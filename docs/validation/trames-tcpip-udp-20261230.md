# Trames TCP/IP 0.16 的 Guest UDP 多队列

同一台 HVF Guest，八流 IPv4、64 字节 UDP 回显，启用 `UDP_SEGMENT` 和 `UDP_GRO`
时，接收中位数从 **8.97 万包/秒升到 21.57 万包/秒**，每个有效回显的 CPU 时间从
24.7 降到 16.2 µs。同一负载下，交互式 TCP 的 p99 从 4.21 降至 1.40 ms。
八流 IPv6、1200 字节 GSO 的有效载荷从 **760 Mbit/s 升到 1.44 Gbit/s**。

三轮共 81 次运行。新版八队列的 27 次运行里，发出的 5,152,576 个主流量包全部在
窗口内回到 Guest，未观察到乱序或探针失败。旧版与新版单队列分别有 718 个和
132 个主流量包未收回。八队列场景的全部八流测试中，每对队列都处理了收发，
每轮最慢流的回显数量至少达到最快流的 95.2%。这个结果只覆盖本次端口分布与负载。

收益主要来自批处理和分段卸载。八流 IPv4 的批量系统调用比旧版快 80%，
同版本从单队列扩到八队列时略有下降。八流 IPv4 逐包收发较旧版低 1.7%，
单流 `sendmmsg` 吞吐低 12.3%，单流每次回显的 CPU 时间则少了约 29%。
三次单流批量测量中，新版八队列为 55.5 至 82.2 千包/秒，波动明显。
普通逐包模式的交互延迟也有回退。队列数量和工作线程数量相同并不保证各项都更快。

## 吞吐和 CPU
每项取三次运行的中位数，保留全部样本。吞吐按成功回显的逻辑包数千包/秒计，
CPU 按每个成功回显消耗的微秒计。变化一栏比较新版八队列和 0.15.1。
[原始 CSV](trames-tcpip-udp-20261230/samples.csv) 还记录每轮的收发量、跨 VM 记录数和各队列的分布。

| 协议 / 流数 / 字节 | 调用 | 旧版 kpps | 新单队列 | 新八队列 | 变化 | 旧 CPU | 单 CPU | 八 CPU |
| --- | --- | ---: | ---: | ---: | ---: | ---: | ---: | ---: |
| IPv4 / 1 / 64 | plain | 63.2 | 78.4 | 70.8 | +12.0% | 25.8 | 20.2 | 22.7 |
| IPv4 / 1 / 64 | mmsg | 65.8 | 66.2 | 57.7 | -12.3% | 24.2 | 14.9 | 17.2 |
| IPv4 / 1 / 64 | gso | 63.4 | 69.8 | 68.1 | +7.6% | 17.6 | 14.4 | 14.8 |
| IPv4 / 8 / 64 | plain | 31.6 | 40.5 | 31.1 | -1.7% | 167.8 | 133.4 | 177.1 |
| IPv4 / 8 / 64 | mmsg | 55.9 | 101.9 | 100.7 | +80.0% | 44.4 | 33.4 | 34.1 |
| IPv4 / 8 / 64 | gso | 89.7 | 148.1 | 215.7 | +140.5% | 24.7 | 23.2 | 16.2 |
| IPv6 / 8 / 1200 | plain | 31.4 | 28.6 | 32.8 | +4.4% | 161.5 | 182.8 | 159.4 |
| IPv6 / 8 / 1200 | mmsg | 43.1 | 62.1 | 63.2 | +46.7% | 69.2 | 43.9 | 53.0 |
| IPv6 / 8 / 1200 | gso | 79.1 | 119.8 | 150.4 | +90.1% | 33.3 | 29.1 | 26.3 |

## 混合负载

每格的三个数依次为旧版、新单队列和新八队列。延迟为每轮 p99 的中位数，单位 µs。
未收回的主流量包数和失败的探针次数均为三轮之和。

| 8 流 | 调用 | DNS p99 | TCP p99 | 媒体 p99 | 未收回 | 探针失败 |
| --- | --- | ---: | ---: | ---: | ---: | ---: |
| IPv4 64 B | plain | 1,291/904/1,544 | 1,351/1,186/1,531 | 1,118/979/1,320 | 0/20/0 | 0/0/0 |
| IPv4 64 B | mmsg | 6,123/3,480/3,690 | 10,564/3,864/4,205 | 8,853/2,960/3,557 | 0/0/0 | 0/0/0 |
| IPv4 64 B | gso | 3,708/1,885/1,274 | 4,211/1,965/1,404 | 3,509/1,830/1,521 | 638/33/0 | 5/0/0 |
| IPv6 1200 B | plain | 1,201/1,126/978 | 1,386/1,376/1,622 | 1,231/1,256/1,402 | 0/2/0 | 0/0/0 |
| IPv6 1200 B | mmsg | 8,413/4,128/4,782 | 8,824/4,264/5,262 | 7,411/4,580/4,392 | 80/61/0 | 0/0/0 |
| IPv6 1200 B | gso | 4,326/2,606/1,980 | 6,199/2,625/2,072 | 4,915/3,031/1,973 | 0/16/0 | 0/0/0 |

## 兼容性与边界

[HTTP/3 测试](trames-tcpip-udp-20261230/http3/main.go) 使用 quic-go 0.67.0 和每次运行生成的测试证书。
Guest 仅信任该次服务端证书。每个地址族并发发出四个 POST，每个 64 KiB，
检查响应状态、TLS 协商的 `h3`、HTTP 主版本和全部回显字节。

| Guest 内核 | 监控器 | HTTP/3 IPv4 / IPv6 | UDP 正确性 | 私有 UDP |
| --- | --- | --- | --- | --- |
| 新 | 新，常规 | 通过 / 通过 | 两族通过 | 自动 |
| 新 | 新，带统计 | 通过 / 通过 | 两族通过 | 每对队列均启用 |
| 新 | 新，强制关闭 UDP 卸载 | 通过 / 通过 | 两族通过 | 关闭 |
| 旧 | 新，带统计 | 通过 / 通过 | 两族通过 | 关闭 |
| 新 | 旧 | 通过 / 通过 | 两族通过 | 旧格式 |

- [UDP 探针](trames-tcpip-udp-20261230/client.rs) 在第五条消息超长时检查前四条已发送，
  验证空报文、`MSG_TRUNC` 返回原长度、4096 字节分片重组，以及 13 + 13 + 7 的短尾分段。
  混搭的两个方向还各跑了 IPv4 和 IPv6 八流短测试。新内核配旧监控器有 229 个主流量包未收回，
  两次探针失败。旧内核配新监控器有 49 个主流量包未收回，一次探针失败。
  混搭检查关注互通和降级，不承诺旧队列在高负载下无损。
- [TCP 八流](trames-tcpip-guest-queues-20261229/verify.py) 使用本版内核与统计监控器，
  IPv4、IPv6 一般测试各方向均校验了 268,561,408 字节。暂停一个读者时，其余七条先完成，
  恢复后 IPv4 和 IPv6 各方向分别校验了 238,139,432 和 238,691,696 字节。
- [队列测试](../../crates/trames-net/src/virtio/tests/multiqueue/datagrams.rs) 检查不完整协商、
  校验失败、128 个报文跨三轮读取、短尾和空包、TCP 借用队列时的交还顺序，以及
  传输中途安装抓包器时收发方向都能看到原始报文。
  [网关测试](../../crates/trames-net/src/virtualnet/endpoint/tests.rs) 检查错误队列、
  分片归属、回压恢复和双栈原生套接字。
- 在 Apple 及 Linux AArch64 上验证协议栈全特性、Runtime 网络与消息 ABI、C 分离环。
  对 AArch64 和 x86-64 裸机、iOS、Android、Windows 做 `trames-net` 编译检查。
  本次 Guest 实测使用 HVF，其他平台的编译结果不能替代设备实测。

## 测试条件

使用 Apple M6，12 核、24 GiB、macOS 27.0.1 和 HVF。每次从同一个独立 Alpine 环境重新启动
8 vCPU、1 GiB RAM 的 AArch64 产品内核。旧版对应
[Runtime 5646077c](https://github.com/project-trames/trames-runtime/commit/5646077cff6e4f91a333f8db0f0df3f93390d292)，
新版对应本报告所在的 Runtime 和
[trames-tcpip 23a41f8](https://github.com/project-trames/trames-tcpip/commit/23a41f8974e48b66b0f55c9eabb0f7e63cad682b)。
服务只绑定宿主回环，Guest 通过显式的 `--host` 映射访问 `192.0.2.2` 和 `2001:db8::2`。
这些结果包括 Guest、虚拟网卡、网关和原生套接字开销。公网带宽、物理网卡与其他宿主需另测。

- `previous` 是 0.15.1 常规构建，外部 UDP 使用队列零。`single` 和 `multi`
  使用同一个带计数器的新版监控器，分别开放 1 对和 8 对队列。旧版缺少相应计数，CSV 留空。
  每个测试组合运行三轮，每轮轮换三种配置的起始顺序，每种配置在每个位置各出现一次。
- 每个工作线程有独立的 UDP 套接字和宿主回显端口。Guest 端口连续，宿主端口在同一个
  256 端口区间按 8 递增，方便观察队列分布。任意选择的端口仍然可能落到同一对队列。
  每个窗口发 16 包，等该窗口的回显或超时，再发下一个窗口。每包检查流、轮次、位置和全部内容。
- `plain` 逐包 `send` 和 `recv`。`mmsg` 直接调用 Linux AArch64 `sendmmsg` 和
  `recvmmsg`，避开有些 libc 对批量发送的逐条模拟。`gso` 使用 `UDP_SEGMENT` 发送
  16 段并开启 `UDP_GRO`，接收按辅助数据解出原始报文。网关向宿主套接字逐条发送。
  `gro` 只计应用实际收到的聚合记录，`tx_batches` 与 `rx_batches` 统计跨 VM 的带标签记录。
- 每次测量目标时长 2.2 秒，允许最后一个窗口完成。`pps` 按 Guest 收到且逐包校验通过的逻辑
  报文数除以实际工作时间，`mbps` 只算单向有效载荷。`lost` 为窗口结束时未收到的数量，
  包含 350 ms 超时，迟到包单列。`min` 和 `max` 为同一轮各流的最小、最大接收包数。
  `cpu_us` 为启动 CLI 前后 `RUSAGE_CHILDREN` 的用户态和内核态 CPU 时间差除以成功回显数，
  包含 VM 启停和混合探针，不含仍在运行的宿主回显进程。
- 八流场景并行运行三个探针，每个目标间隔 20 ms。DNS 向 `10.0.0.1` 查询
  `gateway.trames`，交互式 TCP 在启用 `TCP_NODELAY` 的连接上回显 32 字节，
  媒体探针每次回显 160 字节 UDP。后两者模拟交互和语音包节奏，未运行 SSH 协议或编解码器。
  每次运行按成功往返的最近秩计算分位数，失败另列。短样本的 p99 易受单次调度停顿影响。

## 复现

准备两个独立的 Mac 工作树，各自使用对应的 Runtime 和锁文件。旧版使用
[Mac b841dbbe](https://github.com/project-trames/trames-mac/commit/b841dbbe5a)。
在两个 Mac 仓库根目录分别构建常规版。以下命令采用默认 Cargo 输出目录。

```sh
python3 -B runtime/tests/abi/guest/arm_session.py target/image --cpus 8 --memory-mib 1024 --product
cargo build --release --locked -p trames-mac --bin trames-mac-run
bash scripts/build-session-mac.sh target/image target/udp/kernel
cp target/release/trames-mac-run target/udp/trames
```

在新版的临时工作树再构建统计版监控器。`TRAMES_TEST_NET_PAIRS` 和
`TRAMES_TEST_NET_LEGACY_UDP` 只在统计构建中生效。

```sh
sed 's/-DSESSION_GPU /-DSESSION_NET_STATS -DSESSION_GPU /' scripts/build-session-mac.sh > scripts/build-udp-stats.sh
bash scripts/build-udp-stats.sh target/image target/udp-stats/kernel
cp target/release/trames-mac-run target/udp-stats/trames
```

将 `BEFORE`、`AFTER` 和 `STATS` 分别设为旧版、新版和新版统计版 CLI 的绝对路径。
指定独立 `TRAMES_HOME`，其中有一个已停止、安装了 curl 的可丢弃 `bench` 环境。
安装 Rust AArch64 musl 目标和 Go 1.27.5。从新 Runtime 目录运行，下例使用一个空的临时目录。
Go 模块只用于 HTTP/3 验证，产品和协议栈均不链接该模块。

```sh
DOC="$PWD/docs/validation/trames-tcpip-udp-20261230"
WORK=$(mktemp -d)
cd "$WORK"
rustc --edition=2021 -O -C strip=symbols -Dwarnings "$DOC/probe.rs" -o udp-host
rustc --edition=2021 -O -C strip=symbols -Dwarnings --target aarch64-unknown-linux-musl \
  -C linker="$(rustc --print sysroot)/lib/rustlib/aarch64-apple-darwin/bin/rust-lld" \
  -C link-self-contained=yes -C target-feature=+crt-static "$DOC/probe.rs" -o udp-guest
(cd "$DOC/http3" && CGO_ENABLED=0 go build -mod=readonly -trimpath -ldflags '-s -w' -o "$WORK/http3-host" .)
(cd "$DOC/http3" && CGO_ENABLED=0 GOOS=linux GOARCH=arm64 go build -mod=readonly -trimpath -ldflags '-s -w' -o "$WORK/http3-guest" .)
python3 -B "$DOC/run.py" "$AFTER" --install udp-guest --install http3-guest --http3 --udp check
python3 -B "$DOC/compare.py" "$BEFORE" "$STATS" runs --rounds 3 --ms 2200 > samples.csv
```

交叉验证分别复制两套内核目录和 CLI，只交换 `kernel/session-8-1024.ram`。对两套组合
分别运行 `run.py CLI --http3 --udp check mmsg gso --flows 8 --mixed --ms 700`。
`compare.py --collect` 可从已完成的日志重建 CSV，无需再次启动虚拟机。
