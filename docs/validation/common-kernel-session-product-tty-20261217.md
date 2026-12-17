# 第 404 批 · 桌面产品命令接入原 Session 交互终端

接续[第 403 批](common-kernel-session-product-20261217.md)。在带匹配镜像和监控器的 Dev 构建上，已停止的 Linux shell 环境可以显式选择 Guest 交互命令。原有默认部署仍为 Hosted。构建方式和资源授权沿用上一批。

```sh
trames env run work --kernel guest --offline --pty --cpus 4 --memory-mib 512 -- /bin/sh -c '/bin/sh -i; exit $?'
```

命令仍按原始 argv 传递。这里显式让父 shell 充当 PID 1 并回收交互 shell，方便验证前台进程组的作业控制。CLI 不自动包装用户命令。指定 `--pty` 时，三个标准描述符连接原 Session 的终端，标准输出和错误输出合流。初始尺寸来自控制台，无尺寸时采用 24 行 80 列，TERM 为 xterm-256color。省略 `--pty` 时保留独立的二进制标准输出和错误输出、有限管道输入与退出码协议。

## 共享边界与回收

- [启动器](../../crates/trames-distro/src/resident/terminal.rs)在生成子进程前建立一对连接。Unix 使用 socketpair，只在监控器子进程中开放对应描述符。Windows 使用已核对对端的本机回环连接，创建后立即关闭监听器，通过匿名启动管道传输只供目标进程导入的 Winsock 记录。终端连接不授予 Guest 网络访问。
- [监控器](../../tests/abi/guest/session_console.h)在进入 VM 前确认导入。启动记录和终端数据分离。父进程保留另一端，验证回执后才传输按键。原控制台设备的三个循环缓冲区各为 64 KiB，可以重复使用。传输不限制会话累计字节数。
- [共享宿主转发](../../crates/trames-host/src/terminal.rs)使用已有 HostWait 和两端现有控制台能力，处理部分读写、窗口事件、信号和输入 EOF。输入结束后继续转发输出，直到设备退出和本地输出排空，最终退出状态由单独的监控器管道提供。握手或转发出错时终止并回收监控器。强制终止不保证未同步写入持久化。
- PTY、行规程、信号投递和任务调度复用[原 Session](../../guest/common/session.rs)及既有 Linux 实现。两架构沿用第 403 批 RAM 模板。本批没有增加 Guest 内核逻辑，也没有切换旧实验板的调用者。

## 验证

使用专用的 Alpine 3.22.6 测试卷。以下脚本会写入测试环境的 /tmp，适用于已授权的测试环境。

```sh
python3 tests/abi/guest/session_product_tty.py /path/to/trames work --cpus 4 --memory-mib 512
```

- Apple 和 Linux 各通过 3 项前台协议测试及 1 项终端传输测试。覆盖部分写入、二进制、尺寸、EOF 后信号和输出排空。
- macOS ARM64 HVF 在签名测试应用包中验证 Guest、Hosted、Guest 同卷重开与二进制管道。通过宿主 PTY 验证编辑、24×80 到 47×131 缩放、管道、前台切换、Ctrl-Z 与 fg、Ctrl-C、外部 SIGINT、中断忙循环、Ctrl-D、8192 字节原始回显、81920 字节输入、262144 字节输出、退出码 37 和终端恢复。恢复检查排除经独立 tcsetattr 对照确认的瞬时 PENDIN 位。另验证重定向的输入 EOF、输出端中途关闭后报错、同卷重新启动。
- 原有 HVF 监控器测试入口使用 4 KiB 传输窗口，四个并发写入者各 6144 个字符均完整，退出码 37。Linux AArch64 KVM 有盘与无盘终端配置分别通过 C 语法检查。
- Windows Dev amd64 WHPX 使用 MSVC 严格编译的监控器、原 Dev 注册表与临时测试卷。通过 PowerShell 重定向验证三个描述符、输入前实时提示、24×80、TERM、81920 字节输入、EOF、262144 字节输出、末尾错误行合流、返回 37 和 Guest、Hosted、Guest 同卷交接。首次计数多 3 字节，检查收到的前三字节与 .NET 输入编码的 EF BB BF 一致。测试端改用无前缀编码并按序数比较长输出后通过。保留产品的原始字节传输。另一个用于检查前缀的诊断脚本在 VM 退出后长时间进行文本比较，已单独终止。临时环境、源码与构建目录已清理。

Windows 尚未在原生窗口操作缩放和快捷键。本批没有替换已安装产品，没有测试 GUI、父进程异常终止保障、在线联网、后台运行或性能，也没有扩大 gVisor 对照范围。下一步复用现有实例锁、控制与 exec 服务，接入 Guest 常驻会话的启动、停止、重启、取消与进程回收。
