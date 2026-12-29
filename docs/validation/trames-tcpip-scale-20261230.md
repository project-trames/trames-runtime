# Trames TCP/IP 0.19 的连接规模和收发缓冲

[协议栈的内存基准](../../vendor/trames-tcpip/validation/0.19/README.md)
在同一个进程内建立 10,000 条连接，计算两端握手完成后的常驻内存增量。
逐流创建连接时降幅为 14.5%，预先创建监听槽时降幅为 14.3%。
预先放置 10,000 个监听槽时，建连时间中位数从 838.052 ms 降到
22.024 ms。网关按流建立连接，对应的基准从 17.792 ms 降到 16.905 ms。
这两组数据衡量内存中的 IP 接口，不包含 Guest 启动和宿主 socket。

## Runtime 收发路径

普通 TCP 读取在整段出队时可以复用接收队列的分配。部分读取只复制
请求的前缀。环形缓冲跨界或读指针偏移时，转换为连续数组仍可能搬动
数据。网关向宿主写入时先提交连续的一段，把未写完的数据保留在原位。

宿主回复的首次读取量从最多 256 KiB 降到 16 KiB。连续读满时，单次读取
上限逐次翻倍，最大仍为 256 KiB。接收窗口、紧急字节或环形缓冲边界
限制了数据长度时，这次采样不参与调整。现有网关轮次会回收空闲 30 秒且
两侧队列为空的连接所保留的缓冲。静默期间不会专门唤醒 Guest 去回收。

[网关回环测试](../../crates/trames-net/src/virtualnet/gateway.rs) 验证了短回复、
单次就绪通知、缓冲回收后继续收发、接收方停读时保护未确认数据。
macOS 的 `trames-net` 通过 412 项，Linux 通过 414 项。另在 Linux 上运行
单独的 [50 ms 往返延迟测试](../../crates/trames-net/src/virtualnet/gateway_wan_benchmark.rs)，
每组传输 4 MiB，三次取中位数。64 KiB 和 256 KiB 网关缓冲分别得到
9.96 和 37.98 Mbit/s。该测试使用宿主回环和两段 25 ms 的协议栈延迟。

## ARM64 Guest 八流校验

在隔离的 Alpine 环境中运行 macOS HVF 产品内核，配置为 8 个 vCPU、
1 GiB 内存。宿主只监听回环。每个地址族分别启动八个 BusyBox `nc` 进程，
回传各自收到的随机数据。[逐字节校验脚本](trames-tcpip-guest-queues-20261229/verify.py)
检查流内顺序、半关闭、EOF 和额外字节。下表记录每个方向核对的字节数。

| 场景 | IPv4 | IPv6 |
| --- | ---: | ---: |
| 默认队列，八流正常读取 | 268,561,408 | 268,561,408 |
| 默认队列，暂停一条流的读取 | 238,582,572 | 238,769,600 |
| 单队列对，暂停一条流的读取 | 238,304,104 | 238,626,680 |

停读时，脚本先把一条连接写到出现背压，等其它七条连接都收到 EOF
才恢复读取并校验这条连接。停读前能写入的数据量随宿主缓冲和时序变化。
单队列对使用同一个内核镜像，单独编译定义 `SESSION_NET_STATS` 的监控器，
用 `TRAMES_TEST_NET_PAIRS=1` 限制宽度，监控器在两个地址族均报告一对队列。

## Guest 实际吞吐与并发回显

[对比脚本](trames-tcpip-scale-20261230/compare.py) 让 0.18 和 0.19 交替先跑，
固定 8 个 vCPU、1 GiB 内存、同一个 Alpine 环境、宿主 IPv4 回环和
两端的 iperf3 3.19.1。每轮测单流、八流两个方向，各持续 2 秒。另开一条
独立 TCP 连接，每次回显一个字节，收到回复后等 2 ms 再发，前 250 ms
不计入延迟。每项报告六轮中位数，保留 [全部 48 条记录](trames-tcpip-scale-20261230/samples.csv)。

| 数据方向 | 流数 | 吞吐 Gbit/s，0.18 → 0.19 | CPU 秒/GB，0.18 → 0.19 | 回显 p99 µs，0.18 → 0.19 |
| --- | ---: | ---: | ---: | ---: |
| 宿主 → Guest | 1 | 19.620 → 19.077 | 0.683 → 0.698 | 538.7 → 518.8 |
| 宿主 → Guest | 8 | 20.515 → 21.048 | 1.296 → 1.262 | 5116.7 → 5077.6 |
| Guest → 宿主 | 1 | 16.967 → 16.984 | 0.879 → 0.766 | 307.9 → 299.8 |
| Guest → 宿主 | 8 | 24.508 → 24.549 | 1.518 → 1.539 | 4070.4 → 3550.7 |

宿主向 Guest 发送时，八流六轮均加快，中位数上升 2.6%。单流六轮均变慢，
中位数下降 2.8%。反方向两组中位数的变化都在 0.2% 以内。CPU 用量统计
运行器及子进程，包括启动和退出，排除宿主 iperf3 服务端和 Python 探针。
每条流都必须交付正数的字节，所有流的接收总量必须等于 iperf3 汇总。

回显的 p99 先在每次运行内计算，再取中位数。0.19 第二轮 Guest 向宿主
单流的 p99 达到 24.257 ms，该轮仅采到 192 个回复。另用统计监控器复测
同一方向 10 次，p99 为 0.246 至 0.318 ms。原记录未包含队列分布，原因
尚未确认。这些短测不能代表公网、物理网卡或其它硬件上的速度和尾延迟。

### 交叉检查单流回退

[追加的 66 条诊断记录](trames-tcpip-scale-20261230/diagnostics.csv)
与主测试分开统计。`cross` 关闭探针，`crossprobe` 打开探针。
保持相同的运行器，在 `kernel/` 中交叉组合两版内核与监控器。
每种组合轮换四次，方向为宿主向 Guest 单流发送，每次 2 秒。

| Guest | 监控器 | 无探针 Gbit/s | 有探针 Gbit/s |
| --- | --- | ---: | ---: |
| 0.18 | 0.18 | 21.099 | 19.573 |
| 0.18 | 0.19 | 20.685 | 19.399 |
| 0.19 | 0.18 | 20.189 | 19.028 |
| 0.19 | 0.19 | 19.895 | 19.132 |

`echodiag` 使用统计监控器复测 Guest 向宿主单流发送时的回显延迟。
每次都使用默认八对队列，文件末两列为每对队列的描述符计数。
`read` 保持 0.19 监控器和运行器不变，比较两种 Guest 读取策略。
实验镜像 `retain` 对至少 16 KiB 的普通读取使用下文的 `recv_with`
复制路径。六轮交替、带探针的单流吞吐中位数从 19.202 降至 19.018 Gbit/s，
八流从 21.077 降至 20.898 Gbit/s。保留大块缓冲未能恢复单流速度，
因此产品继续使用 `recv_owned`。这些实验尚未定位单流差距的根因。

## 缓冲分配和复制

[计数程序](trames-tcpip-scale-20261230/read-cost.rs) 在同一条连接上连续收发
三次 60 KiB。前两轮预热，第三轮分别记录接收方处理数据和应用读取期间
的分配与扩容请求。每轮读取全部数据并逐字节核对。`owned` 使用
`recv_owned`，`retain` 使用 `recv_with` 把两段内容复制到一个新数组并保留
接收环。接收处理的计数还包含 ACK 输出等共同开销。

| IPv4 每轮收到的记录数 | owned 总请求数 | retain 总请求数 | owned 请求字节 | retain 请求字节 | retain 留在接收环的容量 |
| ---: | ---: | ---: | ---: | ---: | ---: |
| 1 | 2 | 2 | 61,480 | 61,480 | 61,440 |
| 4 | 7 | 5 | 107,680 | 61,600 | 61,440 |
| 16 | 21 | 17 | 119,680 | 62,080 | 61,440 |
| 43 | 50 | 44 | 187,140 | 63,160 | 93,440 |

整段移交在这些样本的应用读取阶段没有分配，队列保留的容量也为零。
下一轮分段较多时，接收环可能多次扩容。保留接收环能减少重复扩容，
代价是应用读取时分配一次并复制整个请求。一次扩容按申请的新容量计入，
因此总请求字节不能当作存活内存。[完整数据](trames-tcpip-scale-20261230/allocations.csv)
包含两个地址族。测试使用系统分配器，端到端吞吐测试使用产品默认分配器。

## 复现

测试使用同一个 Mac 前端 [1abcadc](https://github.com/project-trames/trames-mac/commit/1abcadc38e9061d210b86a0e304f6f06e0f8ab87)
及其锁定的 CLI，两个版本分别构建与各自 Runtime 配套的 Guest 内核和监控器。
旧版 Runtime 为 [e6fc6439](https://github.com/project-trames/trames-runtime/commit/e6fc6439b6bffe093abb894cce3115db71c12449)。
新版由本次提交的 `trames-net` 和 [0.19 协议栈](https://github.com/project-trames/trames-tcpip/commit/460209e8e46af5a952d69a977ea8406225852539)
构建。对照了测试镜像的构建输入，新版协议栈和网关的生产源码与此提交一致。
`BEFORE` 和 `AFTER` 指向各自的 `trames-mac-run`，旁边的 `kernel/`
包含 `session-8-1024.ram` 和 `trames-monitor`。`STATS` 使用新版内核和统计监控器。

在 Runtime 仓库根目录运行。将 `TRAMES_HOME` 指向独立测试目录，
其中 `bench` 是已停止并装好 BusyBox、iperf3 和 curl 的 Alpine 环境。
`HOST_IPERF` 指向宿主 iperf3，`WORK` 指向尚未创建的结果目录。

```sh
cargo test --locked -p trames-net --all-features
cargo test --locked -p trames-net --all-features --release --lib phase1_gateway_wan_benchmark -- --ignored --nocapture
check=docs/validation/trames-tcpip-guest-queues-20261229/verify.py
python3 -B "$check" "$AFTER"
python3 -B "$check" "$AFTER" --hold-reader
TRAMES_TEST_NET_PAIRS=1 python3 -B "$check" "$STATS" --hold-reader
report=docs/validation/trames-tcpip-scale-20261230
python3 -B "$report/allocations.py" > "$WORK-allocations.csv"
python3 -B "$report/compare.py" --previous "$BEFORE" --current "$AFTER" --host-iperf "$HOST_IPERF" --work "$WORK"
python3 -B "$report/compare.py" --summary "$report/samples.csv"
```
