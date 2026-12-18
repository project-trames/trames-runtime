# 第 434 批 · 发行版应用、挂载和套接字生命周期

2026-12-18 · [执行计划](../roadmap/common-kernel-execution-20261217.md) · [第 420 批自省](common-kernel-review-420-20261218.md)

## 验收范围

使用 macOS Dev 的生产 Session 启动方式、4 个 HVF vCPU 和独立持久卷。Alpine 配置 2 GiB，Debian 13.7 arm64 配置 4 GiB。没有启用第二套 IP 栈，也没有修改 Hosted 硬件执行器、JIT 地址窗口或发行版的服务失败策略。各项均为开发镜像验收，未切换产品默认内核。

| 工作负载 | 结果 |
|---|---|
| Alpine 出站与隔离 | DNS A/AAAA、并发地址和路由查询、HTTPS、签名 APK 索引和在线到离线再到在线切换通过。安装了原版 Docker、Python 和进程工具 |
| Alpine Docker 28.3.3 | runc、overlay2、seccomp、容器 PID 1、守护进程重启和文件恢复通过。网桥、动态端口发布、容器内回环、host 网络容器经 Linux 主网络命名空间回读都通过，初测 11.726 秒。最终描述符版本复测 14.482 秒，当时正在并行构建。未测从 Mac 访问发布端口 |
| Debian | 出站 DNS、HTTPS、签名 APT 索引和软件包安装通过。systemd 257.13、D-Bus、Firefox ESR 和 Python 使用发行版安装包 |
| code-server 4.141.0 | 独立发行包 SHA-256 为 `e5cc78da1d631c6cf6162f9b18eeaa8ee9d3239e1a88bb99d0602cdc5fa1852d`。TTY 调整、文件监听、密码登录、20,168,531 字节工作台脚本比对、退出、重启后两份 SQLite 完整性校验及 95 项扩展记录读回通过 |

## 故障和修正

- Alpine 进入嵌套 PID 命名空间时，发布与翻译竞争会触发 `Busy`。原始 PID 映射和注册表现在使用对象级控制读写锁。根命名空间仅与终止操作互斥，互相独立的子树可以同时发布。查询、引用保留和退出沿用原来的身份对象。
- 套接字控制操作与同步状态查询竞争时，未准入的读取会触发 panic。就绪、计时和元数据观察现在使用原对象的释放通知。实际收发和变更仍先取得准入，竞争时由调度器保留订阅。无路由的命名空间由路由表返回不可达，已有路由仍受出站策略限制。
- Debian 启动时，文件映射的一层额外可变借用与元数据读取冲突。映射现在持有固定的 `Arc<FileData>`，原始文件、共享后端和 overlay 继续负责字节同步、截断、配额和写回。
- 后台 PID 1 仍持有控制台主端，耗尽启动输入只表示暂时没有输入。修正前登录 shell 循环退出，稍后才出现 `console-getty.service` 的启动频率错误。现在检查 systemd 运行状态和服务重启次数，前台的有限输入仍然可结束。
- systemd 挂载 `/tmp` 时请求 50% 物理内存。按需生成的进程信息可省略容量，导致挂载误用零值，Firefox 报 `QuotaExceededError`。挂载策略现在持有会话报告的物理容量，传统挂载、fsconfig、fsmount 和重配置使用同一来源。原例从 0 恢复至约 516,300 个 4 KiB 块，显式无限配额语义保留。
- 关机时多个任务同时释放会话密钥环，旧锁直接返回 `Busy`。每个图记录改用可等待的控制锁，选中项更换和退休释放锁后再销毁最后的引用。ARM64 普通待处理缺页不再格式化并覆盖其他 vCPU 的致命错误报告。

## Firefox 与描述符跨页恢复

使用发行版 Firefox ESR、独立新配置和 1440 × 900 无窗口视口。保留产品沙箱和进程模型。WebDriver 检查自建工作区、文件监听和编辑器焦点，经键盘输入与保存后独立读文件，在集成终端执行命令并读回结果。Firefox 和服务均须正常退出。另在系统重启后校验原编辑器文件、工作区和扩展状态。桌面验收继续要求平台截图回执。

修正密钥环后，最初五轮中三轮完整通过、两轮工作区超时。两次失败都出现 `Sandbox: bad read … EFAULT`，其中一次在修正测试脚本的超时记录后明确为 WebDriver 执行命令超时。[Firefox 的 SandboxBroker](https://github.com/mozilla-firefox/firefox/blob/main/security/sandbox/linux/broker/SandboxBroker.cpp#L669-L683) 在接收携带文件描述符的请求失败时关闭该读端。这个现象指向 IPC，尚无逐次内核跟踪可把两次故障都归因到某个缺页。

- 通用 Unix 和 IP 收包代码在重新检查用户缓冲区时可能遇到新的缺页等待。现在保存页面请求，重入时使用原来的地址、队列和文件引用。出队前的等待不会取走报文。出队后的等待只继续复制已有结果。测试分别注入这两次等待，覆盖流、顺序包、数据报及批量接收。
- 四进程 SCM_RIGHTS 探针还在修复收包前后的两个镜像上稳定复现首次 socketpair 返回 EFAULT。128 和 512 MiB 下均失败。原创建入口先检查整块输出，遇到写时复制请求会直接失败。现在 pipe2、socketpair、io_uring 普通管道使用同一对描述符保留和写回逻辑，按页和字段恢复，完成后才发布。取消和真正无效的目标均释放两项保留。socketpair 的标志、描述符预留、协议检查与写回顺序参照 [Linux socket.c](https://github.com/torvalds/linux/blob/master/net/socket.c#L1732-L1816)。
- Mac 的 Unix 与 IP 消息回归通过原有 42 项和两项新测试。描述符创建与控制共 10 项通过，io_uring 管道缺页用例通过。测试网络显式配置回环以便验证不支持的套接字对协议，保留关闭网络时的策略拒绝。

以下为工作区流程计时，单位秒。前四列时间点相对 Firefox 启动，整体计时还包括测试目录、服务启动和收尾。系统重启、重启后检查不计入耗时。工作台阶段起始记录没有当作完成时间使用。

| 版本与轮次 | 本地页就绪 | WebDriver 就绪 | 请求退出 | Firefox 退出 | 工作区流程 |
|---|---:|---:|---:|---:|---:|
| 接收修正 1 | 9.267 | 15.303 | 30.874 | 32.095 | 32.393 |
| 接收修正 2 | 8.385 | 13.800 | 25.564 | 26.910 | 27.484 |
| 接收修正 3 | 8.260 | 13.014 | 23.954 | 25.136 | 25.298 |
| 接收修正 4 | 17.057 | 22.494 | 36.386 | 37.660 | 38.124 |
| 接收修正 5 | 8.264 | 13.217 | 24.498 | 25.772 | 26.346 |
| 接收修正中位数 | 8.385 | 13.800 | 25.564 | 26.910 | 27.484 |
| 描述符修正 1 | 8.807 | 15.409 | 31.066 | 32.554 | 32.871 |
| 描述符修正 2 | 8.045 | 14.107 | 24.779 | 25.899 | 26.082 |
| 描述符修正 3 | 8.013 | 13.016 | 24.918 | 26.078 | 26.569 |
| 描述符修正中位数 | 8.045 | 14.107 | 24.918 | 26.078 | 26.569 |

接收修正后连续 5 轮、描述符修正后连续 3 轮完成全部断言、重启读回和正常关机。这些样本用于检查状态保留和崩溃。构建负载有波动，未做同机 Hosted 配对，不能从这里推断桌面帧率、WHPX 表现或性能达标。此前独立服务停止时偶见 coder.json 的 EAGAIN 日志，后续仍需监测。

## 通用内核与跨架构验证

- 将原挂载文件描述符、路由和 TCP 的三个旧板入口移到 [Session 命名空间验收](../../tests/abi/guest/session_namespaces.py)。保留原 Linux 对照子集。本轮没有重跑要求特权的 Linux 原生对照。移动挂载到自身下级按 [Linux 挂载环路检查](https://github.com/torvalds/linux/blob/master/fs/namespace.c#L3652-L3655) 验证 `ELOOP`。修正 amd64 探针的 stat 缓冲区和模式字段偏移，重测涉及它的两项。路由转储逐报文读到完成，TCP 异步连接等待就绪后读 SO_ERROR。
- ARM64 HVF 和 amd64 KVM 各通过 36 项。分组为挂载 14、路由 7、TCP 14、密钥环 1。在每个后端，最后的密钥环验证独立运行，8 个进程各执行 32 轮私有切换和命名重入。两个架构的最终 Guest 映像通过反汇编检查。最终版在两个后端分别复测路由和 TCP 共 21 项，全部通过。原来失败的四进程 [SCM_RIGHTS 探针](../../tests/abi/guest/session_rights.c) 也在两个后端各完成 512 轮，覆盖接收、窥视、丢弃、关闭和最后一个引用释放。
- 受影响的 Rust 用例分组记录，集合有重叠。PID 两组通过 2、14 项，文件映射通过 235 项并忽略 1 项，tmpfs 54 项，密钥环 12 项。无默认特性的访问控制 5 项，Hosted 3 项。套接字通过 10 项和路由通过 21 项后，沙箱阻止其余用例创建套接字，解除该测试环境限制后分别补过 7 项和 8 项。Linux amd64 测试目标编译检查覆盖 trames-vfs、trames-net、trames-kernel-files、trames-shared 和本轮新增修改的 trames-linux。
- 额外运行的 HVF uevent 组仅端口、容量通过。组成员、过滤、单播、多播、溢出、合成、注入共 7 项失败。保留可独立运行的 `--group uevent` 及旧板对照。其他旧板调用方仍使用挂载、路由和 TCP 实现，尚未删除这些 Rust 文件。

## 复现

在 Runtime 根目录运行。应用验收会启动、重启和停止指定的独立测试环境。Debian 镜像需预装 systemd、Firefox ESR、Python 和上述 code-server 包，Alpine 需预装 Docker、Python 和命令行工具。amd64 追加 `--amd64`。

```sh
python3 tests/abi/guest/session_product_apps.py "$CLI" alpine434 --memory 2048 --docker
python3 tests/abi/guest/session_product_apps.py "$CLI" deb434 --browser
python3 tests/abi/guest/session_namespaces.py --kernel "$ELF" --monitor "$MONITOR"
python3 tests/abi/guest/arm_session_smp.py --kernel "$ELF" --monitor "$MONITOR" --case rights
python3 tests/abi/guest/session_namespaces.py --kernel "$ELF" --monitor "$MONITOR" --group uevent
```
