# 终端行规程与回显背压

[通用内核计划](../roadmap/trames-kernel-tramix-20261213.md#7-外部资源) · 代码 `64883df2`

## 内核与适配层

`trames-kernel-files` 直接提供终端属性、规范与原始输入、信号字符、软件流控、行编辑、输出转换、回显和主端数据读取。文件错误类型及 open 和 chown 映射随同迁入。VFS 重新导出原模块和 Errno，保留端点存活、包状态原子操作、对象锁、订阅及信号投递。执行外部回调仍由原适配层负责。公开字段 `Terminal::echo` 从 Vec 改为 VecDeque，直接依赖该容器类型的外部 Rust 调用方需要适配。

## 复现与修正

在 `aeac1397` 只加入 `master_drain_releases_queued_echo_without_more_input`。向从端写满 65,536 字节，主端输入回车，先读走一个字节，再读空旧输出。macOS 与 Linux 均得到 POLLIN 为零，待回显的 CRLF 没有被重新送入队列。嵌入式宿主的额外 flush_echo 可能遮蔽此问题，普通 PTY 主端不能依赖下一次输入。

主端释放空间后立即按原输出转换规则重试回显。一字节空间不足以容纳 CRLF，后来的普通写不能插队。环形缓冲保留未消费后缀，主端数据和包头写入同一个结果缓冲。会话恢复时，先前已接受但尚未送出的前缀可以让队列暂时超过容量，剩余空间按零计算，避免减法下溢。测试还覆盖短读、清队列、包模式和流控。

## 验证

两台 ARM64 主机各通过文件内核 46 项、VFS 55 项、会话库 5 项、解释器集成 24 项。会话用例在两种配置下有重叠。macOS 的一项本地套接字测试在沙箱中返回 EPERM，解除限制后单独重跑通过。两端逐组按名称核对。

```sh
cargo test --offline --locked -p trames-kernel-files --lib
cargo test --offline --locked -p trames-vfs --lib -- console terminal pty_ pty:: termios tty_ winsize open_ops:: credentials::
cargo test --offline --locked -p trames-session --lib -- terminal::
python3 scripts/check-execution-boundaries.py --freestanding --instructions
```

独立事务在原有测试中加入删除字符、回车转换、规范行读取及带包头回显。ARM64 原生和 x86-64 用户态 QEMU 在 Linux 上执行均返回零。最终 ELF 分别检查 10,880 与 13,738 条指令，未命中禁用指令，唯一系统调用入口用于测试退出。格式、涉及库的 Clippy、iOS ARM64、Android ARM64 两种配置及特性检查通过。这里未启动特权内核，也未测量应用吞吐。
