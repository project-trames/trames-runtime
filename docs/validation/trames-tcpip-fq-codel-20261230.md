# Trames TCP/IP 0.17 的 FQ-CoDel 发送队列

默认使用 FIFO。每对 virtio 队列可以有自己的 FQ-CoDel 软件发送队列。
有空闲描述符时，帧直接交给设备。描述符用完后，等待发送的帧才进入调度器。
它无法控制已经交给设备的包，也不会主动限速。

## 可控瓶颈下的排队时间

[协议栈模拟和原始数据](../../vendor/trames-tcpip/validation/0.17/README.md)
使用两个 TCP 连接和一条每 20 ms 发送 64 字节的 UDP 流。
每个策略组合 IPv4、IPv6，8、32 Mbit/s 和两种 TCP 配对，共八个场景。
每个场景单独计算 p99。时间只从探针入队算到被选中发送。

| 策略 | UDP 排队 p99 范围 | 探针出队 | TCP 总有效吞吐相对同场景 FIFO |
| --- | ---: | ---: | ---: |
| FIFO | 117.851–119.958 ms | 2,399 / 2,400 | 基准 |
| FQ-CoDel，丢包 | 0.596–2.735 ms | 2,400 / 2,400 | −4.14% 至 −0.65% |
| FQ-CoDel，ECN | 0.570–2.794 ms | 2,400 / 2,400 | −5.02% 至 0.00% |

吞吐代价最大的一组是 IPv4、32 Mbit/s、两条 CUBIC 连接。
总有效吞吐从 30.70 降至 29.16 Mbit/s，Jain 公平指数从 0.69800 升至 1.00000。
macOS、Linux 和 32 位 WASI 的 24 行模拟输出一致。

## Guest 互通检查

在独立的 ARM64 HVF 测试副本中，给 8 个 vCPU、1 GiB 内存的 Guest
开启调度。保持 [Session 板级代码](../../guest/common/nic.rs) 的产品默认值。
下列短测使用本机回环服务，验证数据完整性、协议协商和并发进度。
未测量 Guest 的软件队列驻留时间，无法据此推断真实网络上的延迟收益。

| 监控器 | 队列对 | UDP 负载 | 主流量按时收到 / 发出 | 交互探针回复 / 发出 |
| --- | ---: | --- | ---: | ---: |
| 0.16 | 8 | GSO | 199,984 / 199,984 | 228 / 228 |
| 0.16 统计版 | 1 | 普通、批量、GSO | 529,120 / 529,120 | 810 / 810 |
| 0.17 | 8 | 普通、批量、GSO | 690,592 / 690,592 | 810 / 810 |

- 三种组合均在两个地址族通过 HTTP/3。每次并发四个 64 KiB 的 POST，
  校验全部响应字节。UDP 覆盖部分发送、空包、截断、4096 字节分片和短尾。
- 主流量使用八流、64 字节报文。交互探针同时运行 TCP 回显、DNS 和媒体小包。
  普通收发、`sendmmsg` 和 GSO 各测 900 ms。旧版八队列只测 GSO，时长 750 ms。
- [TCP 八流检查](trames-tcpip-guest-queues-20261229/verify.py) 暂停一个读者，
  等待另外七条连接全部完成再恢复。在一对队列上，IPv4 和 IPv6 各方向分别校验
  237,421,656 和 238,413,328 字节。本版八对队列上分别为 238,309,720 和 238,040,152 字节。

## 验证队列行为

[虚拟网卡测试](../../crates/trames-net/src/virtio/tests/scheduling.rs) 先用四个
描述符填满 TX 环，再让一个流排三帧，另一个流排一帧。释放描述符后，
FIFO 的顺序为 `10, 11, 12, 30`，启用调度后为 `10, 30, 11, 12`。
[多队列测试](../../crates/trames-net/src/virtio/tests/multiqueue/datagrams.rs)
检查借用、配置切换、标签保留及按逻辑报文计数。
[链路适配测试](../../crates/trames-net/src/virtio/fair.rs) 验证在 IPv4 与
IPv6 上标记 CE 后保留 VLAN、卸载标签、传输层字节和观察者持有的快照。

```sh
cargo test --locked -p trames-net --all-features
```

## 复现 Guest 检查

在测试副本的 `guest/common/nic.rs` 内将 `let nic = unsafe` 的绑定改成
`let mut nic = unsafe`，在读取 `nic.completions()` 前加入下列调用。
重新构建 Guest，监控器沿用原有接口。

```rust
nic.set_fq_codel(Some(Default::default()))
    .map_err(|e| trames_vfs::Errno(e.0))?;
```

按 [UDP 验证说明](trames-tcpip-udp-20261230.md) 准备测试目录、服务端和
独立的 `TRAMES_HOME`，让三套 CLI 都使用本次开启调度的 Guest 模板。
`CURRENT` 使用本版监控器，`PREVIOUS` 和 `STATS` 分别使用 0.16 的常规、
带统计监控器。单队列参数只对带统计的监控器生效。

```sh
python3 -B "$DOC/run.py" "$CURRENT" --http3 --udp check plain mmsg gso --flows 8 --mixed --ms 900
python3 -B "$DOC/run.py" "$PREVIOUS" --http3 --udp check gso --flows 8 --mixed --ms 750
TRAMES_TEST_NET_PAIRS=1 python3 -B "$DOC/run.py" "$STATS" --http3 --udp check plain mmsg gso --flows 8 --mixed --ms 900
VERIFY="$DOC/../trames-tcpip-guest-queues-20261229/verify.py"
TRAMES_TEST_NET_PAIRS=1 python3 -B "$VERIFY" "$STATS" --hold-reader
python3 -B "$VERIFY" "$CURRENT" --hold-reader
```
