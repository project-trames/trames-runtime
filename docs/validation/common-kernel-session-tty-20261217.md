# 原 Session 在虚拟机内运行交互式 Alpine 终端

[通用内核计划](../roadmap/hosted-kernel-nostd-20261216.md) · 第 393 批 · 2026-12-17 · 代码提交 `fd107e4c`

## 实现与排错

- [启动入口](../../guest/common/session.rs)在获得终端授权后调用原 `Runtime::enable_terminal`。Hosted 与 Guest 共用 [Session 终端适配器](../../crates/trames-session/src/terminal.rs)、VFS PTY、行规程、前台进程组和信号路径。没有授权时沿用已有的标准输入、标准输出和错误捕获。
- 第一轮 HVF 停在提示符前。采样时三个副核空闲，启动核进入内层执行器等待，输入已到达设备，外层 Session 无法继续轮询。现在[终端传输](../../crates/trames-session/src/terminal/resident.rs)通过现有设备协议注册持有 PTY、非阻塞端点、待写后缀和订阅。内层等待与任务切换边界均可推进已就绪的设备。退出时移交待写后缀，排空后回收。中断仅发布就绪通知。
- 四核读写另触发了 `TerminalLock` 竞争返回 `Busy` 后的 panic。原 [PTY 对象](../../crates/trames-vfs/src/pty/shared.rs)和控制终端绑定改为逐对象同步。竞争 CPU 等待对象释放，期间不运行其他任务。进程组和会话引用一起替换，旧引用在退出临界区后释放。行输入、空间、作业控制仍走原资源等待和唤醒。
- [监控器](../../tests/abi/guest/session_console.h)只在启动者显式授权后连接本机端口。磁盘、终端和网卡依次从启动前缀之后保留空间。终端有三个独立环，分别传递输入、输出和窗口或信号事件。深度由启动者按页和二次幂指定，读写支持部分进度和回绕。环容量不限制会话总字节数。ARM64 用 MMIO，amd64 用端口写，设备通过同一中断入口唤醒。HVF 和 WHPX 复用网卡事件循环，Linux KVM 验证监控器按授权启动阻塞式设备 I/O 线程。Guest 调度和文件操作保持在虚拟机内。

- 原单核启动逻辑在无定时器、无网卡时以 `0xbad5` 退出，导致提示符出现后第一次等待输入就结束。取消这一判断后，单核与多核一样可在无截止时间时休眠，直到中断到达。
- 初次直接以 PID 1 启动交互 shell 时，Ctrl-Z 只回显。按照[原作业控制规则](../../crates/trames-session/src/process_job.rs)，全局 init 不计作阻止进程组孤儿化的外部父进程。验收镜像改用 PID 1 等待交互子 shell，原内核的信号判断保持不变。

## 实测结果

[交互验收](../../tests/abi/guest/session_console.py)使用 512 MiB 内存。检查三个标准描述符、退格、窗口从 24×80 变为 47×131、管道、文件重定向、Ctrl-Z、jobs、fg、Ctrl-C、直接投递 SIGINT、忙循环中断、状态 130 和 Ctrl-D。原始模式逐字节核对 8,192 字节，规范模式读取 81,920 字节。关闭输入后仍收到完整的 262,144 字符和换行，退出码 37，捕获通道没有重复字节。

| 后端 | 1 vCPU | 4 vCPU |
| --- | --- | --- |
| ARM64 HVF | 通过 | 通过 |
| ARM64 嵌套 KVM | 通过 | 通过 |
| amd64 KVM | 通过 | 通过 |
| amd64 WHPX | 通过 | 通过 |

四核用例的执行集中于前两个 vCPU。HVF 另跑 `--writers`，四个 vCPU 都进入用户态，四个并发进程各写 768 行，逐个核对各自的 6,144 个标记字节。单核修复删除的分支只在编译期常量 `CPUS == 1` 时生效，四核沿用已验证的构建。

- HVF 使用本地 PTY 验证 `--interactive`，窗口从 33×101 变为 42×119，用户退出码 41 返回启动方。另一轮关闭对端连接得到退出码 129。没有授予终端时，标准输入、输出和错误独立捕获，退出码 12。6 组无效参数与 4 处镜像伪造的授权字段均被拒绝。
- HVF 同时授予终端、新持久卷和原网关，完成文件写入与读回、`gateway.trames` DNS 解析和整套终端测试。网关报告丢弃和拒绝均为 0。
- macOS、Linux 各通过 23 项 PTY 和 6 项 Hosted 终端测试。另通过 7 项无默认特性的驻留执行器测试，包括任务切换和嵌套等待下的设备进度。双架构的单核、四核镜像均通过指令检查。

## 复现

在 Runtime 目录为对应架构构建 `arm_session.py` 内核。ARM 监控器启用 `SESSION_BOOT`，四个平台均启用 `SESSION_CONSOLE`，HVF 和 WHPX 另启用 `SESSION_STREAM`。使用匹配架构的 Alpine 3.22.6 minirootfs。

```sh
python3 -B tests/abi/guest/session_console.py --build "$kernel" "$rootfs" "$image"
python3 -B tests/abi/guest/session_console.py --run "$monitor" "$image"
python3 -B tests/abi/guest/session_console.py --run "$monitor" "$image" --writers
python3 -B tests/abi/guest/session_console.py --run "$monitor" "$image" --interactive
```

最后一条在本地 POSIX 终端运行，按 Ctrl-D 或输入 exit 退出，验证监控器设有五分钟超时。自动验收使用 4 KiB 环。可附加 `--init-disk` 指定新的私有存储目录，在流式网卡监控器上可附加 `--net-stream` 指定原网关的端口。

## 仍待接管

旧 ARM 验证器的 `--tty-store` 仍服务于 [systemd](../../tests/abi/guest/arm_systemd.py)、[缓存故障注入](../../tests/abi/guest/arm_cache.py)与[图形验证](../../tests/abi/guest/arm_render.py)。这些流程依赖旧磁盘和诊断接口。迁移这些调用者后，连同旧的 [ARM 终端设备](../../guest/aarch64/files/tty.rs)一并移除。当前验证范围不覆盖产品默认启动、图形会话、全量 gVisor 或 WHPX 桌面性能。
