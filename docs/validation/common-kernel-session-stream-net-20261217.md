# 原 Session 在 HVF 和 WHPX 上通过虚拟网卡收发以太网帧

[通用内核计划](../roadmap/hosted-kernel-nostd-20261216.md) · 第 390 批 · 2026-12-17 · 代码提交 `61e1b948`

[第 389 批](common-kernel-session-virtio-net-20261217.md)的四份裸目标内核镜像保持原样。原 Session 和 trames-net 继续在虚拟机内处理 Linux socket、IP、路由、邻居发现、TCP、UDP 和等待。这批只改了验证监控器和测试。没有增加第二套协议栈，也没有改变产品的默认部署或 Hosted、JIT 的内存布局。

## 设备边界

- KVM vhost-net 和两个用户态监控器共用[队列布局与内存授权](../../tests/abi/guest/session_rings.h)。未交付网卡时仍使用回环。启用用户态后端需在编译时定义 SESSION_STREAM，并由启动者显式指定本机端口和队列深度。
- [队列消费者](../../tests/abi/guest/session_queue.h)只按私有布局和已验证的槽号计算指针。检查可用索引差、描述符地址、方向、长度及卸载要求。每批写完完成项后发布 used.idx，队列空时开启通知并重新读取 avail.idx。RX 等候外部数据时可抑制补充缓冲产生的通知。
- [流后端](../../tests/abi/guest/session_stream.h)主动连接 127.0.0.1，采用四字节大端长度和以太网帧。收发分开维护短读写进度，每个方向在队列外最多保留一帧。启动者必须控制本机对端和转发链路。该测试接口没有身份认证，授权的是双向二层网段，仅用于可信开发环境。链路断开或格式错误会终止测试。
- 监控器主线程等待设备事件和主 vCPU 退出，每个 vCPU 各自运行。任何执行槽均可通知设备。HVF 使用 32 位 MMIO 写、kqueue 和 GIC SPI 32，WHPX 使用 OUT DX,EAX、Winsock 事件与 xAPIC 向量 66。没有新增轮询线程。门铃可能造成 VM exit，完成通知可合并。KVM 仍用 ioeventfd/irqfd 和 vhost-net。

## 实测

[验收脚本](../../tests/abi/guest/session_net.py)在空 Linux 网络命名空间内创建 TAP、双栈 HTTP 和 UDP DNS 服务。HVF 通过本机回环转发到 Lima，WHPX 通过 Windows Dev 的 WSL Debian 回环转发。没有给测试网段配置公网出口。原版 Alpine 完成 IPv4/IPv6 直连、DNS 与 libc 域名解析、跨子网路由、断连重连、1 MiB 文件下载校验、原文件上传逐字节比对、反向连接和监听进程回收。

| 验证监控器 | vCPU | 队列深度 | 入站监听次数 | TAP 收包 / 发包 | Guest 退出 |
|---|---:|---:|---:|---:|---:|
| ARM64 HVF | 1 | 256 | 1 | 1,276 / 1,474 | 0 |
| ARM64 HVF | 4 | 32 | 1 | 1,201 / 1,310 | 0 |
| amd64 WHPX | 1 | 256 | 1 | 995 / 1,431 | 0 |
| amd64 WHPX | 4 | 32 | 1 | 911 / 1,193 | 0 |
| amd64 WHPX | 4 | 32 | 60 | 1,632 / 2,249 | 0 |
| ARM64 嵌套 KVM | 4 | 32 | 6 | 910 / 1,340 | 0 |
| amd64 KVM | 4 | 32 | 1 | 858 / 1,259 | 0 |

表内各次 TAP 统计均无收发错误及丢包。测试包含人为应答延迟和不同的回环转发链路，不能据此比较吞吐和时延。没有增加 gVisor 覆盖计数。

**WHPX 仍有一次未定位的失败。** 初次四核运行中，入站回连遭拒。30 秒截止时 CPU 1 在 leave_vm 的 OUT 0xf4 处，其他 CPU 休眠。旧监控器等待主核返回后才读取副核状态，没有取得此次退出码。现已改为副核异常退出时立即报告错误和内核诊断。相同四核镜像此后通过一次，再连续通过 12 次。另用展开的测试脚本启动 5 次，每次在不同端口回连 60 次，合计 300 次通过。表中 60 次使用提交的循环脚本。尚无证据说明首次失败的根因或证明已消除。

**边界回归。** 两端均通过带和不带流后端的默认 48 MiB 启动。HVF 验证非法启动前缀。两端拒绝非法端口、无效深度、截断长度、13 和 2,039 字节帧长。KVM 两端验证无效深度。独立[队列测试](../../tests/abi/guest/session_queue_test.c)在 macOS 的 ASan/UBSan 和 Linux amd64 上通过，覆盖地址空洞、错误槽号、方向、长度、越界索引、完成发布以及每个方向 131,073 次操作产生的两次 16 位回绕。

## 复现

从 Runtime 根目录运行。macOS 使用已签名的 Hypervisor 监控器，Windows 使用对应的 MSVC 开发环境。后端分别这样构建。

```sh
cc -O2 -pthread -DSESSION_BOOT -DSESSION_STREAM -framework Hypervisor tests/abi/guest/arm.c -o hvf
codesign -s - --entitlements tests/abi/guest/hvf.plist hvf
cc -O2 -std=c11 -Wall -Wextra -Werror tests/abi/guest/session_queue_test.c -o queue-test
./queue-test
```

```powershell
cl /O2 /W4 /WX /DSESSION_STREAM /DSESSION_WATCHDOG_MS=30000 tests\abi\guest\whpx.c WinHvPlatform.lib
```

1. 在打包机运行 `python3 -B tests/abi/guest/session_net.py --kernel "$KERNEL" --rootfs "$ALPINE" --pack guest.ram --callbacks 1`。内核架构必须和虚拟机匹配。
2. 在独立 Linux 测试环境运行 `sudo python3 -Bu tests/abi/guest/session_net.py --peer 0`。记录 ready 行的端口，通过本机回环转发到监控器所在机器。每次启动使用一个新对端。
3. 在 macOS 运行 `./hvf guest.ram --capture 30 --net-stream "$PORT" 32 >capture.bin`。在 Windows 的 cmd.exe 使用 `whpx.exe guest.ram --capture 30 --net-stream %PORT% 32 >capture.bin`。注意保存原始二进制标准输出。
4. 要求监控器与 Linux 对端均以 0 退出。回到打包机运行 `python3 -B tests/abi/guest/session_net.py --check capture.bin --callbacks 1`。多轮验证时将打包和检查两处次数一同改为 60，并按负载设置运行时限。

## 剩余工作

产品监控器尚未接入，公网 DNS、HTTPS、出口权限、设备热拔插和性能仍需验证。继续跟踪 WHPX 偶发副核退出。通用内核接管产品、旧 Guest 重复实现清理以及桌面和移动端验收均未完成。
