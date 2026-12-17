# 第 405 批 · 常驻 Guest 与实例内命令

2026-12-17 · 基线 `4560c38d` · [上一批](common-kernel-session-product-tty-20261217.md)

## 使用方式

在装有对应 CPU 数与内存规格镜像的开发构建中，对已停止的 Linux shell 环境显式选择 Guest。以下以 4 vCPU、512 MiB 为例。Hosted 仍是默认部署。只在专用测试环境运行重启和停止命令，这些操作会结束实例内的活动任务。

```sh
trames env start work --kernel guest --offline --cpus 4 --memory-mib 512
```

macOS 使用现有的环境选择和命令入口。

```sh
trames -e work exec --cwd /tmp --setenv CHECK=ok -- /bin/sh -c 'echo "$CHECK"; pwd'
trames -e work exec -t -- /bin/sh -i
```

Windows Dev 使用现有的环境子命令。

```powershell
trames env exec work -T --cwd /tmp --env CHECK=ok -- /bin/sh -c 'echo "$CHECK"; pwd'
trames env exec work -t -- /bin/sh -i
```

重启时再次指定部署与资源。停止后可以让 Hosted 打开同一个卷。

```sh
trames env restart work --kernel guest --offline --cpus 4 --memory-mib 512
trames env stop work
```

## 代码与所有权

- macOS 仍由 launchd 持有环境服务，单次选择不写入用户登录自启项。Windows 继续使用原后台进程、所有者记录、启动事件及控制通道。两端在 Guest 登记命令服务后才开放本机的命令监听端点。环境锁覆盖监视器退出与卷同步。
- 本机只转送字节和控制消息。每个连接独立计算两个方向的可用缓冲空间，数据、额度、半关闭和断开均携带连接 ID。接收方消费后归还额度。流量控制不限制命令累计传输量。服务对接原来的等待机制，没有新增轮询线程。
- [原命令服务](../../crates/trames-host/src/exec.rs)的请求解析、进程准备、凭据、管道、PTY、信号、退出状态和断连处理同时用于 Hosted 与裸目标。冷登录与实例内命令共用 [VFS 账号读取](../../crates/trames-vfs/src/account.rs)，逐条扫描到目标记录或文件末尾，去掉原有 1 MiB 截断。
- [Guest 设备适配](../../guest/common/commands.rs)通过弱引用向原 Session 执行队列提交命令。工作进程仍由原有映像装入、任务创建、调度与退出路径管理。连接断开触发原有取消逻辑，已发布的进程组收到 SIGHUP。程序对信号的处置仍由 Linux 语义决定。整机停止走 Session 取消与磁盘同步。
- 清理命令连接、桌面控制台、原生 PTY 主端和移动端入口重复的 32 个数量限制。申请仍可能因描述符、PTY、内存等真实资源不足失败。保留分连接缓冲、控制报文格式限制与终端 ID 溢出检查。

## 验证重点

1. 首次 HVF 启动在 PID 1 等待启动管道时误判死锁。现在线程启动前就把常驻设备计为外部事件源。一个终端命令结束后，子进程退出可能打断启动脚本的读取。保留原脚本重试逻辑，仅在有终端时开启作业控制。回归同时检查连续进程号与启动提示，可发现自动重启掩盖的实例丢失。
2. 信号可能和启动请求在同一次读取中到达。命令服务保留待投递帧，进程组发布或启动失败后唤醒原订阅者。单测检查发布前保留、发布后仅投递一次。
3. [常驻回归](../../tests/abi/guest/session_product_resident.py)使用独立的 Alpine 测试环境。实例名和运行器路径由测试者提供。可用 `--clients 40` 加测并发连接。运行前需要确保实例已停机，测试会主动重启和停止它。

## 结果

| 环境 | 本轮实际检查 |
| --- | --- |
| macOS ARM64 HVF | 签名开发包、Alpine 3.22.6、4 vCPU、512 MiB。启动后 512 KiB 二进制往返一致，标准错误独立，退出码 37。PTY 三个描述符均连接终端。阻塞写入时可并发执行其他命令。断连后确认进程消失。40 个同时存活的命令分别读回自己的输入。保留一个等待输入的命令时重启，原客户端结束，重启后读回写入内容，停机后由 Hosted 复核。 |
| Windows Dev amd64 WHPX | 在原 Dev 注册表创建独立测试实例，使用同版本 Alpine 和相同 CPU、内存规格。验证工作目录、环境变量、指定用户 nobody 的 UID 65534、24×80 PTY、512 KiB 随机二进制往返、独立错误流、退出码 37、并发执行、带任务重启、停止和 Hosted 读回。测试结束删除专用实例和远端临时目录。未更换在用应用或修改 Stable。 |
| 前台回归 | macOS 实测交互编辑、调整终端尺寸、前台切换、暂停恢复、INT、EOF、81920 字节输入、262144 字节输出排空，以及 Guest、Hosted、Guest 同卷交接。 |
| Apple 与 Linux | 两端均通过最终受影响的 12 项账号、命令和控制台测试，含同时建立并释放 40 个控制台连接。本轮另验证传输分帧、额度耗尽与归还、半关闭、非法帧等。 |
| 移动端 | iPad 的 trames-ffi 通过 aarch64-apple-ios 检查。Android 的 trames-android-core 通过 aarch64-linux-android 检查，使用项目的 NDK 28.2、API 30。 |

Windows 非特权用户测试最初指定的 /bin/id 在 Alpine 镜像中不存在，返回 ENOENT。核对镜像后使用 /usr/bin/id，通过同一条执行路径。两端测量都使用开发构建，本轮没有发布安装包。

## 范围

本轮只验证显式离线 Linux shell 部署。原生窗口交互、系统服务、联网、图形设备、Docker、完整 gVisor、移动端真机、长时间负载与性能对照仍待验收。没有以本轮命令吞吐推算 Firefox 帧率或 WHPX 性能。旧测试板仍有未迁移调用者。
