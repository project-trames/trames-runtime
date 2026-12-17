# 完整 code-server 发行包在原 Session 中的运行与恢复

[通用内核计划](../roadmap/hosted-kernel-nostd-20261216.md) · 第 399 批 · 2026-12-17 · 代码提交 `1e295f8e`

## 结论与迁移范围

ARM64 HVF、amd64 KVM 和 Windows Dev WHPX 都能在原 Session 里启动 code-server 4.141.0，读取工作台资源，运行发行包中的终端插件，关机后恢复数据库和工作区文件。完整安装的是应用，操作系统使用精简的 Debian 用户空间。没有启动浏览器或连接外部编辑器，尚不能判断真实编辑和呈现延迟。Guest 仍为实验入口。

| 调用点 | 共享实现及状态 | 适配、清理及保留项 |
|---|---|---|
| Node 24.21.0 的 libuv 在刷新 epoll 变更时中止，原 Session 退出 134，禁用 JIT 同样复现 | [队列能力表](../../crates/trames-kernel-files/src/uring.rs)、[导入](../../crates/trames-linux/src/uring.rs)和[执行](../../crates/trames-linux/src/direct/uring/actor.rs)接回 VFS 的 EpollControl。提交时按原 ABI 复制事件，执行时在原文件表查找描述符。竞争时保留两个打开对象，订阅实际等待的门并让出执行槽 | 按 [Linux 事件提交规则](https://codebrowser.dev/linux/linux/io_uring/epoll.c.html)接入 IORING_OP_EPOLL_CTL。复用原 ADD、MOD、DEL、错误和嵌套图检查。第 397 批已删除旧 Guest 环，本批补齐两端共同缺少的操作，未另外实现 Guest epoll |
| 原分发器和 Guest 启动均经 rootfs::Index、HostImport 写入文件 | [导入操作](../../crates/trames-vfs/src/import_work/stage.rs)持有一个可写句柄直至发布或取消。短写、等待、配额和末尾同步保持原路径 | 修复每段都可能重新打开大文件的行为。关闭的 inode 不长期占有句柄，未改私有盘格式 |
| Hosted 和 Guest 的 sync 及关机 | [FilesystemSync](../../crates/trames-vfs/src/storage.rs)在原字节锁下按脏状态同步私有普通文件。新建空文件也需要首次同步，只有完整同步才能清除全量同步责任 | 显式 fsync、外部宿主文件、映射回写、覆盖层、日志和目录屏障保留。仍会遍历 inode |
| 初始装载及进程 exec | [ExecutableRead](../../crates/trames-vfs/src/executable.rs)在原输入中保留 DiskReadCache，按后备文件身份复用句柄。原访问检查、缓存、逐页读取和资源等待保持不变 | 不保留页借用，取消或完成后随输入释放。未改变 Hosted JIT 地址布局 |
| 应用验收 | [Session 脚本](../../tests/abi/guest/session_code.py)统一两种架构，复用现有 Node、SQLite、PTY、HTTP 和存储检查 | 移除旧独立 Node、终端、版本、服务验收运行器中依赖特制镜像和 ENOSYS 425 的路径。原生对照并入 [arm_node.py](../../tests/abi/guest/arm_node.py)。旧浏览器、转发和工作站仍使用旧卷和报告读取器，保留相应打包及追踪工具。未宣称删除这些内核模块 |

## 运行证据

四个 vCPU，应用 3 GiB，独立环程序 512 MiB。双架构裸核构建及指令检查通过。下表使用最终内核同组五次启动的单次 Session 墙钟，单位秒。首次安装包含解包后的文件写入、持久化、执行版本查询及关机。其余各列为重新启动独立 VM。监控器及设备库为验证配置。不同机器、宿主存储、虚拟化层和并发负载不同。

| 平台 | 安装和版本 | Node 版本 | PTY 和监听 | IPv4 服务全程 | 关机读回 |
|---|---:|---:|---:|---:|---:|
| ARM64 HVF | 24.907 | 0.308 | 0.392 | 2.872 | 0.406 |
| amd64 KVM | 55.281 | 3.014 | 4.393 | 25.511 | 3.177 |
| amd64 WHPX | 10.531 | 1.195 | 1.422 | 8.420 | 1.372 |

- 在加入 ELF 句柄缓存前，这三个后端各通过脚本的 18 次启动。覆盖代码执行、计时器、接口、文件工作线程、子进程和工作线程，SQLite 锁竞争、提交、回滚及重开，node-pty 拉起 dash、调整窗口、双向通信、监听落盘，Unix、IPv4 和 IPv6 服务各启动和读回一次。最终五次复测同盘先跑终端，首次服务直接使用 IPv4。对照时必须考虑用户配置是否已初始化。
- TCP 只监听回环地址。客户端验证登录、健康检查、首页、20,168,531 字节工作台脚本与发行包逐字节一致、manifest、退出登录、服务终止及子进程回收。重开后只读检查两个 SQLite 数据库的完整性与会话标记、95 个内置扩展、用户扩展 JSON、终端写入的 editor.txt。旧诊断盘曾报一次创建扩展清单 EAGAIN，后续重开能解析。已将该错误和清单读回列为严格断言，尚未定位这次偶发错误。精简系统缺少发行版标识，服务有相应提示。
- ARM64 嵌套 KVM 通过环程序，完整安装和版本检查耗时 283.770 秒，Node 版本耗时 33.110 秒，简单 JavaScript 返回 arm64 42，用时 120.247 秒且有 176,567 次抢占。中止了余下的旧镜像长跑并回收临时盘。最终内核在另一份 HVF 诊断盘副本上读出相同 Node 版本，用时 8.395 秒。嵌套环境的调度和定时器开销需单独查证，未通过应用全程验收。
- 原生 ARM64 Linux 7.0.0-44-generic 通过 [环程序](../../tests/abi/guest/arm_ring_epoll.h)和 12 个原生应用对照，另做本机 IPv4 服务及读回。四种后端均通过独立环程序。macOS 和 Linux 各通过 37 项内核文件、186 项 Linux 和 45 项 VFS 定向测试。存储相关分别通过 142、143 项，最后各通过 17 项可执行文件及句柄测试。各组存在重叠，未计入 gVisor。竞争测试包含等待时复用两个描述符和覆盖用户事件字节。

## 开销和后续

Windows 首轮在写入约 95 MB 大文件后仍持续前进，240 秒内未能完成安装。保留导入句柄并改进全盘同步后同一发行包用时 13.505 秒，最终如表。HVF 在同一盘上用临时计数监控器运行 Node 版本命令，磁盘同步请求从 5,946 降到 10，打开请求从 31,112 降到 25,176，再降到 8。最后一步的 READ_AT 仍为 25,519 次。amd64 KVM 同一命令的启动 CPU 所报 KVM_RUN 从 102,588 降至 84,825，再降至 32,625。该数含设备往返，不能当作用户系统调用数。

最终 IPv4 全程含启动父子进程、登录、HTTP、持久化及退出。WHPX 记录 2,359,648 次 Guest 缺页和 30,750 次抢占。仍需区分进程切换重建映射、真实缺页、读盘和计时器的成本。当前数据不足以判定 WHPX 相对 Hosted 的收益。待验证桌面入口、编辑器 WebSocket、实际文件编辑、Firefox 可见帧和输入延迟，以及多轮分位数。发生回退时按批回退至上一组 Runtime 和产品引用，保留原卷。

## 复现

使用已解出的 usr 合并布局 Debian 依赖目录，包含 dash、动态加载器、glibc、libgcc、libstdc++ 和 libutil。取匹配的完整独立发行包和启用 SESSION_DISK 的监控器。下例在 Runtime 根目录运行，amd64 给三个脚本均加 `--amd64`，原生参考在匹配架构的 Linux 上执行。

```sh
python3 -B tests/abi/guest/arm_session.py "$OUT" --cpus 4
python3 -B tests/abi/guest/session_code.py "$OUT/kernel" "$MONITOR" "$DEBIAN" "$PACKAGE" --timeout 600
python3 -B tests/abi/guest/arm_node.py "$PACKAGE"
```

| SHA-256 | ARM64 | amd64 |
|---|---|---|
| code-server 4.141.0 | `e5cc78da1d631c6cf6162f9b18eeaa8ee9d3239e1a88bb99d0602cdc5fa1852d` | `65bcd20b524d03eb1b5adb7f360244599ef0e5b74089a46a982d32c074b97a29` |
| 最终内核 | `69487a83e955e85d11f32ca05ddf5ff1645027ecb020f3250134ecc73724eb8b` | `1725cdb325d332ce79215b40607bf0a63780a2e6baa07d9e2b668a68d1b58be0` |
