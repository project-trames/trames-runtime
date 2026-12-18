# 网关与接收队列的按需通知

2026-12-18 · Runtime 基线 `200eb3c7` · [120 次启动的逐次记录与内核摘要](common-kernel-net-wake-20261218.csv)

## 结论

Guest 补充接收缓冲区时，只有宿主已持有一帧且缺少缓冲区才需要通知。这个条件与 vCPU 数量无关。原实现依赖宿主事件循环先执行一次，晚于 Guest 启动时，即使一帧数据都没有，首次发布接收缓冲区也会多一次退出。临时记录 HVF 两个通知地址，确认多出的一次来自 RX。

本批只改已有宿主接口。未改 Guest 二进制、通用网络栈、网络权限或设备 ABI，未新增驱动。

- [共享队列](../../tests/abi/guest/session_queue.h)在释放首个 vCPU 前关闭 RX 缓冲区通知。TX 保留首次发送通知。
- [产品网关](../../tests/abi/guest/session_gateway.h)在 RX 无槽时沿用既有丢包策略。没有待交付帧，因此不再请求补槽通知。
- [回环流接口](../../tests/abi/guest/session_stream.h)在收到完整帧且缺槽时保留该帧，登记等待并再次检查可用索引。TX 空队列也沿用此协议，防止丢失唤醒。

## 四核同机对照

HVF 和 WHPX 各运行 5 种用例、两种启动顺序和新旧两个监视器，每种组合独立运行三次。每种后端始终使用同一个 Guest 镜像和同一份测试程序。下表两端结果相同，各组三次取值一致。

| 场景 | 原版正常 | 原版延迟 | 修正后正常 | 修正后延迟 |
|---|---:|---:|---:|---:|
| 未授权网络 | 0 | 0 | 0 | 0 |
| 空闲产品网关 | 0 | 1 | 0 | 0 |
| 32 次本地 DNS 查询，收发各 33 帧 | 33 | 34 | 33 | 33 |
| 256 槽，分时接收 32 帧 | 0 | 1 | 0 | 0 |
| 8 槽，连续接收 128 帧 | 15 | 16 | 15 | 15 |

计数从各 vCPU 的监视器返回总数扣除每核一次终止返回、实际磁盘调用数，以及两项回环收包测试各一次终端就绪输出。延迟组只在测试副本中将宿主首次进入 `net_wait` 推迟 25 ms，模拟事件循环未获调度。原版也启用相同的收发计数。未测虚拟化平台内部消化的退出。

[测试程序](../../tests/abi/guest/session_net_wake.c)逐次验证 `gateway.trames` 应答、事务 ID 和地址，检查回环 UDP 数据的每个字节与顺序。[测试脚本](../../tests/abi/guest/session_net_wake.py)只用临时卷、产品控制管道和本机回环。未访问外网。满队列需要的唤醒次数可能随批次大小和调度变化，测试不要求固定为 15 次。

[独立队列测试](../../tests/abi/guest/session_queue_test.c)在 macOS 和 Linux 通过，覆盖初值、空队列丢包与等待、非法描述符及两个方向各 131,073 次完成。现有 Linux KVM 使用 vhost，未修改该路径，本批没有 KVM 运行计数。两台开发机的临时目录均已清除。

复现时使用带写入诊断的四核 Session 和启用 `SESSION_STREAM`、`SESSION_CONSOLE`、`SESSION_DISK`、`SESSION_DISK_STATS`、`SESSION_NET_STATS` 的对应监视器。HVF 同时启用 `SESSION_BOOT`。

```sh
python3 tests/abi/guest/session_net_wake.py --kernel "$KERNEL" --monitor "$MONITOR" --cpus 4
```
