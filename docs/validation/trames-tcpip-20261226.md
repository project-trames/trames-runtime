# Trames 虚拟网络栈替换验证，2026-12-26

Runtime 的 `trames-net` 已改用
[trames-tcpip 84b33ea](https://github.com/project-trames/trames-tcpip/tree/84b33ea32800beb5a616c30f0100e35f068a4f26)。
[REVISION](../../vendor/trames-tcpip/REVISION) 固定独立仓库的版本。
快照包含上游全部 40 个跟踪文件，均逐字节核对，另附版本号。
构建 Runtime 时采用的 `9864f18` 和加入并发互操作测试后的 `84b33ea` 仅
README 和 Python 夹具有变化。两个版本的 `crates` 目录都指向
`fe8ef47e28f9d244680636a3be1003d064a25460`，构建清单与依赖锁文件相同。
对照版本为 Runtime `394f0c7161e0a7b80bc9bfd0e60301e8c3aacb51`。

[架构说明](../architecture/packet-networking.md) 描述了接口和职责。
协议栈处理 IP、TCP、UDP、ICMP 和 raw IP。Runtime 继续处理 Linux ABI、
路由、二层转发、策略、宿主连接与事件调度。普通原生套接字仍由宿主处理。
独立栈提供应用接入 TUN 所需的 IP 包接口、定时器、背压与新流准入。
本次没有交付代理服务，也没有验证完整的 gVisor 协议兼容性、物理网卡或硬件卸载。

## Linux 互操作和报文

独立项目在 macOS 和原生 ARM64 Linux 上分别通过 38 个测试。
在 Linux 独立网络命名空间中，内核 TUN 对接独立项目的
[ip_echo](https://github.com/project-trames/trames-tcpip/blob/84b33ea32800beb5a616c30f0100e35f068a4f26/crates/trames-tcpip-core/examples/ip_echo.rs)。
双方分别发起 IPv4 和 IPv6 TCP 连接，校验 65,539 和 524,313 字节的往返内容及半关闭。
UDP 覆盖空包、13、1,400 和 60,000 字节，另测关闭端口的 TCP RST 和 ICMP 错误。
第二轮每个地址族连续丢弃两个 TCP 数据段，四个数据段均成功恢复。
同一轮再使用 32 个槽位连续处理 8 组并发连接，每组同时建立 12 条 IPv4
与 12 条 IPv6 连接，再开始收发。192 条连接都通过了不同内容的逐字节校验与
半关闭，单向载荷合计 25,184,160 字节。

在独立项目中按 [Linux 互操作说明](https://github.com/project-trames/trames-tcpip/tree/84b33ea32800beb5a616c30f0100e35f068a4f26#validation)
复测。需要受控的测试网络命名空间和可用的 TUN 设备。

[packetdrill 脚本与运行方式](../../tests/network/README.md) 固定
[上游版本](../../tests/network/packetdrill-source.json) 和软件 TUN 适配器。
四个环境都使用同一份 ARM64 静态工具和脚本，保持严格匹配，时间容差 50 ms。
每个环境通过 14 个 IPv4/IPv6 用例，覆盖 TCP 主动与被动建连、拒绝、复位，
UDP 发送、接收和空报文。负对照发送 4 字节 UDP 却要求匹配 5 字节，四次均记录了
真实的 4 字节报文并触发匹配器内部超时。负对照单独计数。范围不含 virtio 头、
GSO、TCP 选项逐字节布局和精确窗口大小。

- [逐项结果及脚本摘要](trames-tcpip-20261226/packetdrill.csv) 与
  [236 条注入和观察到的 IP 包](trames-tcpip-20261226/packets.csv) 采用同一平台和用例名关联。
- 原生 Linux 使用 ARM64 Ubuntu 测试虚拟机，内核 `7.0.0-44-generic`。
  本机缺少多 UID 映射工具，临时运行脚本用
  `sudo -n unshare --user --map-root-user --mount --uts --ipc --net --pid --fork --kill-child=KILL`
  创建命名空间，沿用 `tests/gvisor/native-sandbox.sh` 和独立根文件系统。
  仓库中的 Linux 默认映射、测试脚本和匹配器保持原样。
- Linux KVM 在同一台 ARM64 测试机启用 2 核、1,024 MiB 内存，逐用例创建
  临时存储和根文件系统，从来宾的 `unshare -n` 进入虚拟网络。
- Mac Hosted 使用内部网桥，HVF Guest 使用双核 1,024 MiB 模板。Guest 需要
  `--outbound` 授权才能处理非回环目标。每个用例在 `unshare -n` 之后检查
  lo 存在且 eth0 不存在，TUN 和路由只属于本次测试的网络命名空间。

| 构件 | SHA-256 |
| --- | --- |
| Linux ARM64 ip_echo | `99bb337a3c6966ae3b0ea02da918b8546d7ee21fa7ea21aff3b457649e2cc84f` |
| ARM64 packetdrill | `ffbf57f39f53982c73a37c6a93201b5497fcce5dcb3fb397a08e2e06df9a0895` |
| Linux KVM 运行器 | `c4f0b2f1d377d51498946d70e494e1ade85e035dff29784b79831d4e731bda92` |
| Mac 运行器 | `20b1ec30b16a614c18fa612e9bbd3ef02d8d45d7d0fe9682e5bd3541221cc8f0` |
| Guest 模板 | `b685a781e43a7c8603a9c27fbd064c68404ac5a8034d5ac57b467bd25321800e` |
| 已签名的监视器 | `736baecd757460371bbb102370562bbc955ba63d9b89c648ac1a5af5c8186eaa` |

两套桌面运行器均在产品更新 Runtime 指针前，用本次替换的源码构建。
Linux 以产品 `472a517` 为基础，使用 [构建凭据脚本](../../tests/acceptance/build.py)
核对编译前后源码，Runtime 输入摘要为
`7d619d61cab6c60dfa849e3da3a6a91d8e191adfa866a43818e075fddce71298`。
Mac 以产品 `b1a95e5` 为基础。表中 SHA-256 只标识本次运行的文件。
这些构件早于下文的 Apple 和 Windows 原生套接字半关闭修复。
该修复未改动独立协议栈、Linux 宿主处理或内部虚拟网络路径。

## gVisor 套接字回归

使用 gVisor `89cacadae21eca4270a8f7c79281d0426d33ac5f` 的 ARM64 测试二进制，
按 [Runtime 测试驱动](../../tests/gvisor/run.py) 运行 Mac Hosted/HVF，
每批使用新的存储、Alpine 根文件系统、内部网络和两个 CPU。
保留上游默认断言与跳过条件。未启用 `TEST_ON_GVISOR`，也没有替换原始用例。

[39 组的所有启用用例和二进制摘要](trames-tcpip-20261226/gvisor.csv) 共 **3,652** 项。
按组名和用例名去重，**3,562 通过，86 跳过，2 失败，2 超时**。
最终两批均使用上表中的同一 Mac 运行器。传输和套接字 3,614 项中
3,528 通过、86 跳过。TUN 和 PACKET_MMAP 38 项中 34 通过、2 失败、
2 超时。核对了每个测试程序的 SHA-256，所有启用用例都恰好执行一次。

[批次记录](trames-tcpip-20261226/batches.csv) 的 `final-traffic` 和
`final-devices` 两行构成以上总数。其他行仅保留修复前后的排查过程，
包含 [26 项从超时变为通过的回归](trames-tcpip-20261226/retests.csv)。
[所有跳过、失败和超时](trames-tcpip-20261226/exceptions.csv) 单独记录。

本轮测试推动了以下修复。

- 自连接 TCP 的写端在对端窗口耗尽时可能阻塞。半关闭现在在释放共享锁之后
  通知等待者。连接关闭的端口 0 返回拒绝，不再等待握手超时。
- Linux 的 UDP 和 raw IP 接收队列为空时可容纳一个超过 `SO_RCVBUF` 的完整包。
  `MSG_PEEK` 保留完整计费，实际读取才归还额度。独立接口由调用方选择此行为。
- 新 SYN 重用 TIME_WAIT 四元组时，先检查序号或时间戳以及监听与过滤条件，
  成功进入 SYN-RECEIVED 才替换旧状态。覆盖序号回绕、过期报文、立即重连和拒收。

对剩余四项，在同一 ARM64 Linux 测试机独立命名空间运行相同 SHA-256 的
测试二进制，得到相同类别的结果。仍按原始结果计数。
[既有诊断记录](amd64-gvisor-fixtures-20261205.md) 给出了修正测试前提后的额外实验。

| 原始用例 | Runtime | 原生 Linux 观察 |
| --- | --- | --- |
| `TuntapTest.CreateWithExclFlag` | 失败 | 返回标志与预期不同，第二次创建返回 EBUSY，用例期待 EEXIST |
| `TuntapTest.LargeWritesFailWithEMSGSIZE` | 失败 | `writev` 成功写入 4,206 字节，用例期待 EMSGSIZE |
| `TuntapTest.TUNNoPacketInfo` | 超时 | 接口未置 UP，写入返回 EIO，随后读阻塞至外部超时 |
| `PacketMmapTest.MmapCopy` | 超时 | 未设 `PACKET_COPY_THRESH`，读取完整副本时阻塞至外部超时 |

### 单独检查 86 项跳过用例

[专用模式逐项结果](trames-tcpip-20261226/gvisor-diagnostics.csv)
保留原始跳过状态。对相同二进制和用例加 `--test-on-gvisor`，在内部网桥上
4 项 `CheckSkipECN` 通过，50 项仍跳过，20 项失败，12 项超时。以下诊断
均不计入默认运行的通过数，详见[上游跳过条件](network-coverage-20261205/skip-review.md)。

- 12 个 `GetSocketOutOfBandInlineOption` 期望默认值为 1，实际为 0。
  12 个 `RecvmmsgTimeoutBeforeRecv` 在收到首条消息前等待至外部超时。
  在原生 ARM64 Linux 隔离命名空间对两类用例分别复测 TCP 和 UDP 的
  `/0` 变体。进入命名空间后设置同一 `TEST_ON_GVISOR=trames`，默认值同样为
  0，首条消息等待超过 4 秒，触发测试进程的超时限制。
- 其余 8 项组播用例预期没有可用的默认接口。内部网桥允许加入组播和发送。
  复测时在临时驱动的 `guest_binary` 入口使用 `unshare -n`，将 lo 置 UP，
  确认没有 eth0 和默认路由，只有 `127.0.0.0/8 dev lo`。保持相同测试参数、
  专用模式与断言，8 项都通过了。表中空白表示该项未做回环复测。

## Runtime、内核与产品路径

| 检查 | 结果 |
| --- | --- |
| macOS ARM64 `trames-net --all-features` | 314 单元测试、17 集成测试通过 |
| Linux ARM64 GNU | 316 单元测试、17 集成测试通过 |
| Linux ARM64 musl | 316 单元测试通过 |
| Windows x86-64 MSVC `trames-net --all-features` | 316 单元测试、16 项虚拟网络和 1 项真实连接句柄回收测试通过 |
| 两个宿主的网络筛选测试 | 各 58 个 trames-linux 和 44 个 trames-vfs 测试通过 |
| 会话层的等待、超时、TCP 与 raw IP | 34 个不同用例通过 |
| 解释器，1 和 2 个 CPU | TUN ioctl、UDP、AF_PACKET、BPF、epoll、TAP、网桥和 VLAN 夹具通过 |
| 裸内核链接与执行 | ARM64 原生、x86-64 QEMU 通过。分别扫描 4,618,346 和 4,622,890 条指令，只有测试退出进入 Linux |
| ARM64 Guest | 产品镜像 4,546,780 条指令，诊断镜像 4,547,928 条指令，均无 hypercall |
| [内核依赖审计](../../tests/abi/kernel-std/README.md) | 19 项测试通过，扫描 1,310 个文件，可移植部分无 std 引用 |
| 跨目标编译 | Windows x86-64 MSVC、Android ARM64、iOS ARM64 的 `trames-net` 编译通过 |
| 移动端产品 | iOS `trames-ffi`、Android `trames-android-core` 默认与 JIT 配置编译检查通过，未做移动真机验收 |

Linux ARM64 上运行 iPad 仓库的静态夹具和 Alpine 3.22.6。虚拟模式完成 27 项
QEMU 对照，另测接口、DNS、ICMP、HTTPS、apk 更新与安装和错误 CA 拒绝。
同一组 27 项对照也用 ARM64 QA JIT 通过。JIT 无精确指令预算，临时测试脚本只
去掉两处 `--max-instructions`，在外层使用 150 秒超时。1 核和 2 核也通过了
TUN、TAP 与网桥夹具。直连模式使用解释器，在 1 核和 4 核上均通过原生 DNS、IPv4/IPv6 HTTP、UDP 入站和
BusyBox ping/ping6。Linux 运行器 SHA-256 为
`5fe5e21d10c299d6f99bc4808c22abf95399fbaafc1847aa150c35886e7da201`。

解释器在 1 核和 4 核分别通过容器转发、容器网络、网络命名空间和 Docker
网络控制夹具。范围只包括测试中的控制和数据路径，未启动完整 Docker 服务。
Mac 产品在半关闭修复后重建并复测原生套接字、跨进程网桥、隔离、端口复用和
运行时发布端口。`tests/integration/mac-networks.py` 记录 22 次操作，
20 次返回 0，2 次按预期失败，使用上表同一个 Guest 模板。新版运行器和监视器的
SHA-256 分别为
`7fedb1f8fd2306586d126f8771e5e7c771d156da1aace0e5c3eb514e1b8802c1` 和
`f91b0e38a57279c7b9f4fa3577358902e354e8d13e06fdf1039f356c20312d0c`。

iPad 仓库在 macOS 上运行 `cargo test --locked -p trames-ffi --lib -- guest_proxy managed_dns`。
现有 SOCKS5 功能可访问虚拟来宾的监听端口，托管 DNS 对容器可达且保留自定义
配置，两个用例都通过。

原生 TCP 适配层额外测试 IPv4 和 IPv6 半关闭。对端停止发送并读完已排队的
数据后，Winsock 可能只报告 HUP，Darwin 可能在读写合并查询时隐藏可写事件。
适配层仅在确认 TCP 进入 CLOSE_WAIT 后转换挂起标志。Darwin 需要时再单独查
写端，保留真实的背压。Windows 修复前这个用例连续失败 5 次，修复后连续
通过 5 次。最终在 macOS、Windows 和 Linux 上用相同断言验证了单独读、
合并读写、批量查询、EOF 后反向传输和最后一份引用释放。

Windows 产品基于 `9324987`，使用独立的临时源码目录和 MSVC 编译，
运行 `cargo build --locked --offline -p trames-windows --bin trames` 并检查
`trames.exe --help` 启动。dev 构建关闭调试信息和增量编译。产物 SHA-256 为
`a009862696ab587a3b94bfa45f934615f69bdcd25eb44dafca55b68afbe51350`。
构建仍报告 Vulkan 两个未使用参数和 OpenSSL 的调试符号缺失。
对临时构建中的 88 个更新文件核对 SHA-256，均与本地候选一致。
没有部署到现有安装，也没有用该产物运行完整 WHPX 来宾。

Linux KVM 使用产品的 `scripts/validate-networks.py` 和原生回环对照。
SMCCC 与 MMIO 各测 1 核和 4 核，均通过。372 次产品操作中有 316 次返回 0，
另有 56 次按预期失败。覆盖双栈通信、空包、大报文、隔离、NAT、端口发布、
冲突回滚、授权和重启。未对秒级空闲采样做性能推断。

Mac Guest 验证了 A/AAAA、并发地址与路由快照、HTTPS 获取 Alpine 3.22 索引、
apk 校验索引签名、前台与常驻网络授权及停止后隔离。
[四核唤醒测试](../../tests/abi/guest/session_net_wake.py) 的空闲网络退出数为 0。
DNS 收发各 33 个包，分散和突发输入分别收到 32 和 128 个包，
对应网络退出 0 和 15。这里统计的是诊断镜像的一次运行。

```sh
cargo test --locked -p trames-net --all-features
cargo test --locked -p trames-linux -p trames-vfs --lib -- \
  network packet_ netdev socket_wait fragment tun_ icmp_ udp_ tcp_
python3 tests/abi/check-task-conformance.py --out target/conformance \
  --filter socket_wait --filter tcp_ --filter socket_timeout --filter raw_ip
python3 scripts/build-guest-cli.py --arch aarch64
python3 scripts/build-guest-cli.py --arch amd64
cargo clippy --workspace --locked --all-features --all-targets -- -D warnings
python3 tests/abi/kernel-link/check.py --instructions
python3 tests/network/test_harness.py
```

## 同机性能对照

Apple M6，macOS 27.0.1，Rust 1.101.0-nightly（4ebd25825），release 配置。
[旧版原始数据](trames-tcpip-20261226/before.csv) 来自上述 Runtime 对照版本，
[新版原始数据](trames-tcpip-20261226/after.csv) 来自本次替换和半关闭修复后的
源码。两边的 Rust 测量夹具仅差编译器递归上限。第一批先运行新版，再运行旧版，
每版依次测量 45 项，每项 5 轮。450 行的用例键完整匹配，所有 TCP 样本
收发字节数相同。原始数据也包含宿主 BSD 与 Trames 原生路径作为参照。

第一批各自使用[运行脚本](../../scripts/benchmark-ethernet.py) 的
`5 0.5 2500` 参数。同一宿主 BSD 的单流 1,400 字节 UDP 也出现明显波动。
新版测试时段为 169–731 MB/s，旧版测试时段为 792–807 MB/s。
该项目只使用原生套接字，分批结果可能受到两次运行时段差异的影响。

为减少顺序影响，第二批使用相同二进制，参数为 `1 0.5 2500`。连续跑
[八轮交替对照](trames-tcpip-20261226/alternating.csv)，偶数轮先旧后新，
奇数轮先新后旧，轮次从 0 开始。每个进程各跑 45 项，合计 720 行。
全部匹配用例，所有 TCP 样本收发字节数都一致。下表只统计第二批的每版
八个样本。每次批量发送 0.5 秒，按实际接收字节数除以计时秒数取中位数，
单位为十进制 MB/s。UDP 连续发送不控速，表中收包率按每次接收和发送的
数据报数量计算，再取中位数。状态为 ok 仅表示夹具运行成功。

| 路径 | 协议 | 字节 | 流数 | 原 MB/s | 新 MB/s | 变化 | UDP 原收包率 → 新收包率 |
| --- | --- | ---: | ---: | ---: | ---: | ---: | ---: |
| 内部以太网 | TCP | 65,536 | 1 | 486.59 | 639.25 | +31.4% | — |
| Unix 链路 | TCP | 65,536 | 1 | 541.67 | 602.33 | +11.2% | — |
| 跨进程 | TCP | 65,536 | 1 | 742.41 | 1,019.37 | +37.3% | — |
| 内部以太网 | TCP | 65,536 | 4 | 452.93 | 613.93 | +35.5% | — |
| Unix 链路 | TCP | 65,536 | 4 | 573.31 | 614.42 | +7.2% | — |
| 跨进程 | TCP | 65,536 | 4 | 739.76 | 963.63 | +30.3% | — |
| 网关 NAT | TCP | 65,536 | 256 | 61.38 | 293.64 | +378.4% | — |
| 内部以太网 | UDP | 64 | 1 | 25.40 | 23.90 | -5.9% | 100.00% → 100.00% |
| Unix 链路 | UDP | 64 | 1 | 18.17 | 16.95 | -6.7% | 100.00% → 100.00% |
| 跨进程 | UDP | 64 | 1 | 24.59 | 23.96 | -2.5% | 100.00% → 100.00% |
| 内部以太网 | UDP | 1,400 | 1 | 45.76 | 442.44 | +866.9% | 11.00% → 94.85% |
| Unix 链路 | UDP | 1,400 | 1 | 347.71 | 347.37 | -0.1% | 100.00% → 100.00% |
| 跨进程 | UDP | 1,400 | 1 | 463.77 | 498.25 | +7.4% | 100.00% → 100.00% |
| 内部以太网 | UDP | 1,400 | 4 | 196.70 | 229.35 | +16.6% | 100.00% → 100.00% |
| Unix 链路 | UDP | 1,400 | 4 | 230.65 | 235.33 | +2.0% | 100.00% → 100.00% |
| 跨进程 | UDP | 1,400 | 4 | 277.73 | 292.27 | +5.2% | 100.00% → 100.00% |
| 内部以太网 | UDP | 60,000 | 1 | 257.16 | 1,600.11 | +522.2% | 33.92% → 99.52% |
| Unix 链路 | UDP | 60,000 | 1 | 946.97 | 1,676.88 | +77.1% | 100.00% → 100.00% |
| 跨进程 | UDP | 60,000 | 1 | 1,149.54 | 2,221.16 | +93.2% | 99.93% → 99.99% |

内部以太网单流 TCP 和 256 流网关在八次配对中均提高了吞吐，跨进程单流
TCP 提高了七次。小包仍有回退。64 字节单流 UDP 在内部以太网有七轮下降，
Unix 链路有六轮下降。内部以太网单流 UDP 的大包吞吐变化包括收包率的变化，
不能单独归因于协议处理速度。
另外两项 64 字节 UDP 突发测试在内部以太网、Unix 链路上每轮均完整收包。

64 字节往返测试每轮 2,500 次，以下为八轮 P50 的中位数，越低越好。

| 路径 | 协议 | 原微秒 | 新微秒 | 变化 |
| --- | --- | ---: | ---: | ---: |
| 内部以太网 | TCP | 9.23 | 9.10 | -1.3% |
| Unix 链路 | TCP | 11.83 | 12.00 | +1.4% |
| 跨进程 | TCP | 16.00 | 16.56 | +3.5% |
| 内部以太网 | UDP | 9.75 | 9.92 | +1.7% |
| Unix 链路 | UDP | 11.79 | 12.23 | +3.7% |
| 跨进程 | UDP | 16.00 | 16.00 | +0.0% |

内部以太网 TCP 的每轮 P50 在旧版为 9.08–57.62 µs，新版为 9.00–64.12 µs。
两个版本都出现了明显的轮间波动，短时中位数不足以证明延迟改善。

[网关延迟模拟](trames-tcpip-20261226/wan.csv) 在两个方向各加入 25 ms
传播延迟。每轮预热 512 KiB，校验并计时传输 4 MiB。网关 TCP 缓冲区
64 KiB 和 256 KiB 各测三轮，中位吞吐分别为 10.05 和
39.33 Mbit/s。复测命令如下。

```sh
cargo test --release --locked -p trames-net --lib phase1_gateway_wan_benchmark -- --ignored --nocapture
```

以上均为短时宿主库测试，结果包含调度和队列竞争。没有经过 Guest CPU 或
物理网卡，不能外推到公网、整机应用或长时间负载。
