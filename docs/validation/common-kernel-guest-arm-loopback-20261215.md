# AArch64 Guest 回环 TCP、code-server 登录与终端组件

[通用内核计划](../roadmap/trames-kernel-tramix-20261213.md#guest-内核同步与互斥锁) · 2026-12-15

代码 `4ae8ff7d`。M6 接续[地址空间与嵌套 KVM](common-kernel-guest-arm-asid-20261215.md)。同一份原版 Linux ARM64 code-server 4.141.0 首次在隔离 Guest 中经 IPv4 和 IPv6 回环完成密码登录、工作台下载和退出登录。另用同一发行包的 Node 与 node-pty 跑通真实 Debian shell 和文件监视。没有向宿主或局域网开放服务。

## 网络

- [共用 IP 规则](../../crates/trames-kernel-net/src/inet.rs)由 [Hosted 虚拟网络](../../crates/trames-net/src/virtualnet/sockets.rs)和 [Guest 本地流](../../guest/aarch64/files/unix/tcp.rs)共同使用。涵盖通配地址、IPv4 映射地址的对端呈现、未指定目的地址转回环和双栈绑定冲突。
- 单 vCPU Guest 在本网络命名空间完成 AF_INET 与 AF_INET6 的 SOCK_STREAM 建立、绑定、自动分配端口、监听、连接、accept 和 accept4、地址查询、读写、半关闭及关闭。端口随最后一个套接字引用释放。支持 IPV6_V6ONLY、SO_REUSEADDR、SO_REUSEPORT，按四元组检查重复连接。非阻塞连接经 EINPROGRESS、poll 或 epoll 和 SO_ERROR 通知结果。监听队列满时等待者仅持弱引用，accept 腾出位置时推进，关闭监听端时唤醒。
- 两端都在本机时用通用 Channel 传字节，复用已有的向量、批量消息、背压、信号、超时、页等待和就绪通知。IP 流不传递 Unix 文件描述符和凭据。TCP_NODELAY 和 keepalive 选项可设置、读取和继承。本地通道没有分包、重传、保活探测或 TIME_WAIT。非本地目的地址返回 ENETUNREACH，不创建宿主套接字、锁或线程。当前没有 UDP、外部 IP 包传输或宿主端口转发。

[流套接字对照](../../tests/abi/guest/arm_tcp.c)在原生 ARM64 Linux 通过 13 项，每端三份 Guest 镜像各通过 14 项。包含双向 IPv4 映射、双栈端口冲突、拒绝连接、半关闭、零等待关闭重置、重复四元组、队列满时跨进程恢复，以及 1 MiB 分块写入和 MSG_WAITALL 校验。隔离、积压中连接被关闭的检查仅在 Guest 执行。

## 登录过程中暴露的容量问题

1. 原有发行包清单由免登录的 Unix 套接字场景生成，缺少登录页和解析表单时动态加载的 iconv-lite 编码表。打包时从同一发行包补入，未改写发行包源码或原生模块。
2. 增加文件后挂载报 0xe01a。[只读归档索引](../../guest/common/root.rs)从 1,024 项起按需增长，上限 16,384 项，与后续挂载和可写对象编号分开。保留校验和、路径、重复节点、父目录和内置设备检查。验证用满最后一项仍能进入 EL0，再增加一项拒绝挂载。可写存储协议未变。
3. 登录页返回 Threading failure。临时诊断镜像在申请任务槽发现空闲位图为零时报告 0xe032，复现于提交登录表单时。正式代码保留 EAGAIN，移除诊断出口。[调度器](../../guest/aarch64/schedule.rs)、进程组、文件表、管道、终端和 I/O 订阅均按 64 位任务集合处理。AArch64 动态镜像可同时容纳 64 个任务，静态镜像和 amd64 保持 16。进程地址空间仍为四份，动态镜像仍是单 vCPU。
4. 每个 futex 分片可以容纳全部任务，分片表放入已有 EL1 可写数据区。文件操作等待记录启动时一次分配，避免在内核栈创建整份数组。整数镜像的认证服务实测栈占用从 41,424 降至 21,136 字节。[任务回归](../../tests/abi/guest/arm_family.c)连续两轮保留主线程和 63 个子线程，分别通过管道、eventfd 和 futex 唤醒并回收。Guest 另查第 65 个任务被拒绝。

## 实际应用

[客户端](../../tests/abi/guest/arm_code_client.js)在每次 TCP 启动时生成独立随机测试密码，先检查匿名访问跳转登录页，再提交表单、接收 Cookie。每次请求均新建连接并检查实际两端的 IP 和端口。检查健康接口、首页、工作台脚本和 manifest 的 HTTP 200，工作台脚本与发行包逐字节比较。退出后检查清除 Cookie 和匿名访问再次跳转。持久化场景还在退出前等待两份数据库和缓存提交，重启后只读校验完整性、会话标记与 95 条内置扩展缓存。

运行器 RESULT 耗时，单位为秒。每格按整数、SIMD、SIMD 寄存器覆盖检查顺序列出，每个配置一次。普通场景含启动和服务请求，TCP 另含登录与退出。持久化场景独立重跑，读回场景在同一磁盘重启。回归期间两端并发，时间只用来评估量级，无法分离密码运算、网络和调度成本。

| 后端与入口 | 普通场景 | 等待持久化 | 重启读回 |
| --- | --- | --- | --- |
| HVF Unix | 0.496 / 0.477 / 0.456 | 0.664 / 0.547 / 0.543 | 0.036 / 0.037 / 0.034 |
| HVF IPv4 | 0.783 / 0.958 / 0.977 | 0.885 / 1.037 / 0.978 | 0.041 / 0.042 / 0.035 |
| HVF IPv6 | 0.759 / 0.780 / 0.891 | 0.856 / 0.870 / 0.916 | 0.036 / 0.039 / 0.035 |
| 嵌套 KVM Unix | 2.464 / 2.393 / 2.092 | 2.369 / 2.260 / 2.124 | 0.202 / 0.176 / 0.189 |
| 嵌套 KVM IPv4 | 5.615 / 5.591 / 5.356 | 5.584 / 5.769 / 5.326 | 0.175 / 0.185 / 0.206 |
| 嵌套 KVM IPv6 | 4.476 / 7.614 / 5.434 | 7.570 / 5.351 / 5.331 | 0.189 / 0.186 / 0.183 |

[终端组件](../../tests/abi/guest/arm_terminal.js)单独在原生 ARM64 Linux、两端三种 Guest 镜像上通过。Guest init 挂载 devtmpfs 和 devpts 后进入发行版 Node，使用其原版 pty.node 启动 Debian dash。验证输入输出为 TTY、调整窗口、输入 41、返回 42、shell 写文件、fs.watch 取得名称、读回内容和正常退出。尚未通过浏览器的工作台或 WebSocket 触发终端，也未验证编辑器断线恢复。回环登录不能说明 Windows WHPX 或外部客户端的性能。

## 回归与复现

通用网络库两端均通过 40 项，Hosted 网络库 macOS 通过 230 项、Linux 通过 231 项，各有一项忽略。AArch64 六份构建通过指令与布局检查，双核快照、恢复与故意破坏向量状态的负例均通过。amd64 的线程及双核 SIMD 镜像通过构建和指令检查。两端各核对 1,923 条常规回归结果，另查线程组、路由、锁、Node、SQLite、服务和关机。独立 systemd PID 1 仍触发五秒看门狗并报告 ENOSYS 280。

在 Runtime 目录使用带存储的运行器、服务清单、原版发行包、提供 Node 依赖的根目录和含 dash、libutil 的 Debian 根目录。探针与终端 init 用项目 ARM64 动态探针方式链接。Linux 原生对照可在 tcp、family 和 terminal 三个脚本加 `--native`。

```sh
python3 -B tests/abi/guest/arm_tcp.py "$runner" "$debian" target/tcp-probe "$image"
python3 -B tests/abi/guest/arm_family.py "$runner" "$debian" target/family-probe "$image"
for entry in unix tcp4 tcp6; do
    python3 -B tests/abi/guest/arm_code_acceptance.py --transport "$entry" "$package" "$manifest" "$root" "$runner" "$image"
done
python3 -B tests/abi/guest/arm_terminal.py "$package" "$root" "$debian" "$runner" target/terminal-probe "$image"
```
