# AArch64 Guest 网卡枚举与 code-server 会话读回

[通用内核计划](../roadmap/trames-kernel-tramix-20261213.md#guest-内核同步与互斥锁) · 2026-12-15

代码 `59d44074`。M6 接续[文件锁与 SQLite](common-kernel-guest-arm-file-locks-20261215.md)。发行包中的 Node 在原生 ARM64 Linux、HVF 和嵌套 KVM 均能枚举回环接口。HVF 的 code-server 日志不再出现 `uv_interface_addresses` 错误 97，重启后读到了实际的应用数据和扩展缓存。嵌套 KVM 的完整服务仍未通过。

## 实现范围

- [共用编解码](../../crates/trames-kernel-net/src/netlink.rs)提供 sockaddr_nl、报文和属性、链路、地址及路由编码。[Hosted 网络](../../crates/trames-net/src/rtnetlink.rs)继续持有可变拓扑，沿用已有的权限、名字空间和通知机制。
- [只读查询](../../crates/trames-kernel-net/src/netlink/route.rs)从传入的接口和路由快照生成 RTM_GETLINK、RTM_GETADDR 和 RTM_GETROUTE 的分段结果，支持按名字或索引查找链路、按地址族枚举和按目的地址查路由，返回序号、端口、ACK、NLMSG_ERROR 与 NLMSG_DONE。回复按接收预算和记录上限整批入队，超限返回 ENOBUFS，不留半份结果。
- [单 vCPU Guest](../../guest/aarch64/files/unix/route.rs)支持 AF_NETLINK 的 RAW 和 DGRAM 两种 NETLINK_ROUTE 端点。端口按打开的套接字持有，最后引用释放后可复用。复用已有的消息收发、向量、批量收发、页等待、超时、信号和 epoll 唤醒。内核凭据为三个零，SO_TIMESTAMP 可设置但内核回复不附带时间戳。没有新增宿主锁或线程。
- 当前快照只有 lo、127.0.0.1/8、::1/128 和相应本地路由。没有向 Guest 提供宿主地址。此处只验证查询，尚未接入外部网卡、IP 数据通路、路由配置、组播订阅、其他 Netlink 协议或用户端口互发。code-server 仍提示无法取得可用 MAC 和发行版信息。lo 的全零 MAC 与原生 Linux 对照一致。

## 服务与持久化

在 HVF 上分别使用整数、SIMD 和寄存器破坏检查镜像。三种镜像分别以普通 HTTP 模式和等待提交模式运行。六次均得到四个 HTTP 200，工作台脚本 20,168,531 字节与发行包逐字节相同，仅记录 io_uring_setup 探测的 ENOSYS 425。普通模式单次运行约 502–554 毫秒，等待提交约 558–629 毫秒，均取自 runner 的 RESULT 字段，包含服务和内置客户端。未做稳定性能基准或浏览器交互测试。

复用了上批的 1 MiB 测试卷限制时，观察到扩展缓存增长到 1,015,808 字节，另有两份 12 KiB 数据库和其他文件，一次写入报 SQLITE_FULL。改用 8 MiB 空白测试卷后，完整扩展缓存为 1,263,956 字节。没有更改产品配额。仅在 HTTP 完成后立即退出仍可能留下零行数据或未完成的缓存。

[持久化客户端](../../tests/abi/guest/arm_code_client.js)等到只读连接能查到应用库的 `telemetry.currentSessionDate` 和共享库的 `__$__isNewStorageMarker`，并能解析非空内置扩展缓存后才退出。初次探针在共享库查找会话日期，实际日期保存在应用库，已按两份数据库的实际内容分别检查。[重启检查](../../tests/abi/guest/arm_code_storage.js)在相同卷只读打开数据库，校验完整性并再次检查这两个键和缓存。三个卷均读回应用库 3 行、共享库 1 行、内置扩展 95 条。此处覆盖服务启动写入，未验证用户编辑和保存。

## 嵌套 KVM 诊断

- 初跑原版服务带客户端触发 30 秒看门狗，应用尚无输出。最终使用 8 MiB 卷和相同看门狗时，整数镜像 29.156 秒返回 `0x4d350001`，code-server 报 `timed out`，客户端观察到子进程退出码 1。总计六次存储请求，未完成 HTTP 验收。runner 进程自身返回零不能作为服务成功的依据。
- 另用一次临时诊断运行，在测试器内每约 73 毫秒进程 CPU 时间用 SIGPROF 打断 KVM_RUN 并读取 PC 与 PSTATE。仅该次外层看门狗设为 90 秒，未修改应用超时。34.37 秒时应用自行超时。468 个样本中 EL0 占 384 个，EL1 占 84 个，其中 56 个位于 memcpy。约 18.6 秒首次观察到存储请求，24.2 秒时已有六次。采样会干扰执行，CPU 时间样本也不能反映全部睡眠时间。
- 两次都能观察到应用层超时。下一步要对照父进程和子进程启动、复制成本、定时器中断和握手时序。暂不能把根因归于单一内核函数，也不能用嵌套 KVM 推算 Windows WHPX 性能。

## 回归与复现

- Apple 与 Linux 的 trames-kernel-net 各 39 项通过，trames-net 各 230 和 231 项通过，各有一项忽略。Mac 初测 47 项受本地网络权限限制，放行后仅重跑失败项并全部通过。校正时间戳后，两端重跑四项 Netlink 单测并通过，Mac 的通用网络库 Clippy 通过。
- 六个 ARM 镜像通过指令和布局检查。[路由探针](../../tests/abi/guest/arm_route.c)原生 ARM64 Linux 七项对照，两种虚拟化环境各三种镜像共 42 项。覆盖端口占用和最后关闭、分段查询、单项查找、错误 ACK、peek 和截断、epoll、跨进程阻塞唤醒、批量收发与辅助数据。
- 两端三种镜像各通过 84 项 UNIX 套接字检查、48 项文件锁检查、D-Bus、相关文件和进程回归，Node 八组场景各执行三次，含连续四轮网卡枚举。SQLite 双启动、CLI 版本、systemd 服务和关机读回通过。常驻 PID 1 仍由原看门狗结束，ENOSYS 位图为 280。

沿用[服务镜像工具链](common-kernel-guest-arm-service-image-20261215.md#回归与复现)。按其他 glibc PIE 探针方式编译 arm_route.c。原生 ARM64 Linux 对照给前两个脚本加 `--native`。每个镜像使用独立的新卷和输出路径。普通 HTTP 模式使用 `--client` 和另一空白卷。检查 RESULT、PROCESS、ENOSYS 以及解码后的 OUTPUT。

```sh
python3 -B tests/abi/guest/arm_route.py "$runner" "$root" target/route-probe "$image"
python3 -B tests/abi/guest/arm_node.py --case interfaces "$package" "$root" "$runner" "$image"
for mode in persist check-persistence; do
    python3 -B tests/abi/guest/arm_code_service.py "--$mode" "$package" "$manifest" "$root" "$image" "$out/$mode.ram"
    TRAMES_GUEST_SERVICE_TEST=1 TRAMES_GUEST_TIMEOUT_REPORT=1 "$runner" "$out/$mode.ram" --store "$out/disk" 8388608
done
```
