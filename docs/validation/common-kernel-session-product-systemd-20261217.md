# 第 406 批 · 桌面常驻 Guest 的 systemd 生命周期

从[第 405 批](common-kernel-session-product-resident-20261217.md)的 `36c8d0a7` 继续。macOS HVF 与 Windows Dev WHPX 已能在现有实例上显式启动离线 systemd，执行命令、重启、停止，再由 Hosted 打开同一卷。默认部署仍为 Hosted。

## 启动与停止

- 两端的 Hosted 和 Guest 共用 [systemd 启动参数](../../crates/trames-distro/src/systemd.rs)。常驻服务使用发行版的 /usr/lib/systemd/systemd，目标为 multi-user.target。D5 启动记录延用 D4 的登录字段和私有传输，区分系统管理器和 shell。前台 D3 保持原入口。
- [启动适配](../../guest/common/launch.rs)保留 PID 1 的 root 身份。实例内命令从独立的 VFS 视图应用登录凭据、目录和环境。PID 1 的通知套接字和容器变量不传给登录进程。
- [常驻命令服务](../../guest/common/commands.rs)独占原 systemd 通知订阅，使用原 Session 的 PID 1 信号端点。收到可信就绪通知后才对外开放命令。在停止时关闭连接，按管理器声明的信号协议请求停机，等待 PID 1 和原 Session 退出。Guest 内主动关机也会结束服务。传输断开后仍需验证监视器和 Session 结果。
- macOS 等待服务返回同步完成的确认，释放卷后再卸载 launchd 作业。Windows 等待对应的所有者进程并检查退出码。异常退出不能作为重启成功的依据。

首次测试的精简镜像只包含断电单元。重启读回了 `start → reload → start`，缺少停止记录，随后发现 macOS 卸载作业会中断尚未完成的停机。按 [Debian 13 的 systemd 信号说明](https://manpages.debian.org/trixie/systemd/systemd.1.en.html#SIGNALS)，SIGRTMIN+3 请求 halt.target，SIGRTMIN+4 请求 poweroff.target。测试镜像补齐发行版原有的 halt.target 和 systemd-halt.service，保留产品原有的停机信号。增加了上述退出确认和跨部署读盘检查。

## 验证

两端使用开发构建、4 vCPU 和 1024 MiB。测试卷从 Debian 13 提取真实的管理器、D-Bus、命令和关机单元，以专用 oneshot 服务记录生命周期。

| 环境 | 实测结果 |
| --- | --- |
| macOS ARM64 HVF 和 Windows Dev amd64 WHPX | 启动和重启后立即检查 multi-user.target 和 verify.service，均为 active。系统总线 ListNames 有效。登录命令没有继承 NOTIFY_SOCKET 和 container。执行服务 reload 和 daemon-reload，重启后读回 start、reload、stop、start。停止后切回 Hosted 读同一卷，新增且仅新增一次 stop。 |
| macOS HVF | tester 登录时检查 /proc/self/status 和 /proc/1/status，四列 UID、GID 分别为 1000 和 0。登录目录为 /tmp，无法读取 /root/actions。另测从实例内执行 systemctl --no-block poweroff，精简镜像没有 logind，命令有提示，仍完成关机、释放卷并留下停止记录。Alpine 常驻 shell 通过管道、PTY、并发、断连、带任务重启及同卷读回回归。 |
| Apple 与 Linux | 两端各通过 9 项 trames-distro 和 6 项 trames-host 相关测试。裸目标检查覆盖 AArch64 的 3,585,871 条指令和 x86_64 的 4,018,340 条指令，分别未发现 hypercall 和 Linux 系统调用指令。 |

## 复现

使用含对应监视器和内核镜像的开发包。只对已停止的专用测试实例运行，回归会重启和停止实例，并临时切换到 shell 以验证 Hosted 读盘。以 macOS 为例，从 Runtime 目录运行，root 指向 session_systemd.py 使用的解包 Debian 目录。

```sh
python3 -B tests/abi/guest/session_product_systemd.py fixture "$root" "$image"
"$runner" env create "$name" --rootfs "$image"
"$runner" env configure "$name" --init systemd
python3 -B tests/abi/guest/session_product_systemd.py test "$runner" "$name"
"$runner" env configure "$name" --user tester --cwd /tmp
python3 -B tests/abi/guest/session_product_systemd.py test "$runner" "$name" --login
```

amd64 镜像生成时加 `--amd64`。Windows 使用 `env config set NAME boot.mode systemd`，本次通过 PowerShell 直接执行同一组 root 启动、命令、重启、停止与回读操作。使用原 Windows Dev 注册表，结束后清理专用实例和远端临时目录，未替换在用应用或改动 Stable。

本轮未验收完整 Debian 默认服务集、联网、桌面图形、Docker 或性能。旧测试板仍有未迁移调用者。下一步将现有网络设备接入产品实例。
