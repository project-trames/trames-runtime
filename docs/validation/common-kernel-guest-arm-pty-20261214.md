# AArch64 Guest 伪终端与 devpts

[通用内核计划](../roadmap/trames-kernel-tramix-20261213.md#guest-内核同步与互斥锁) · 2026-12-14

## 实际启动

Debian dash 在子进程中建立独立会话，将伪终端从端接到标准输入、输出和错误，执行 `test -t`、`read` 和 `printf`。主端收到输入回显和 `got hello\r\n`。全部 PTY 场景均在 Guest 内运行，持久卷请求计数为 0。这个计数只衡量存储流量。

Debian systemd 的 PID 1 测试在 HVF 和嵌套 KVM 仍然触发 5 秒看门狗。中间版本的一次 HVF 临时跟踪只记录了挂载相关调用及少量其他调用。与[上次跟踪](common-kernel-guest-arm-tmpfs-20261214.md)相比，`mount(..., "devpts", ...)` 已从 ENODEV 变为成功。随后 `fsopen("cgroup2")` 返回 ENOSYS（430），传统挂载 cgroup2 和 cgroup 返回 ENODEV。跟踪未证明最终停点，未观察到测试服务完成。诊断插桩没有进入提交。

## 资源与等待

- [共享终端层](../../crates/trames-kernel-files/src/terminal/devpts.rs)统一 Hosted 和 Guest 的 devpts 参数、队列就绪位和事件序号。读主端时先预览，用户写回成功才消耗数据，分包模式的首字节不占队列数据。Guest 沿用已有的终端行规程。
- [挂载实例](../../guest/aarch64/files/pty/instance.rs)分别管理编号、权限、配额和目录。支持 devtmpfs 下的 ptmx、devpts 下的 ptmx、数字从端、锁定、通过 TIOCGPTPEER 打开、重新挂载和延迟卸载。主端关闭即隐藏从端，旧描述符与 O_PATH 仍持有原 inode，最后释放后才复用编号。打开持久卷普通文件时，创建完成前只持有预留编号，不查尚未返回的节点。
- [端点](../../guest/aarch64/files/pty.rs)按打开文件对象管理生命周期。dup、fork 与进行中的操作共享引用。[读写](../../guest/aarch64/files/pty/io.rs)与 poll、epoll 在同一对象登记等待。写满时保留原向量游标，释放执行槽。恢复后重新判断，冷页和错误只提交可复制的前缀。无宿主 PTY 和额外服务线程。
- [控制操作](../../guest/aarch64/files/pty/control.rs)处理终端属性、窗口、流控、冲刷、分包、会话和前台组。测试对照了 Linux 重新上锁的顺序。上锁本身不会中断旧从端，对锁定从端的新打开失败后，既有从端读写返回 EIO，解锁后要成功重开才恢复。信号按终端所属会话和前台组路由。

## 验证

- [12 个场景](../../tests/abi/guest/arm_pty.c)覆盖控制操作、行编辑与回显、分包、别名与挂断、阻塞读和边沿触发、SIGINT、SIGWINCH、SIGHUP、写满恢复、会话、dash、目录与 fdinfo、挂载隔离及复制故障。原生 AArch64 Linux 另通过其中 7 组，原生对照只使用临时伪终端。
- HVF 和嵌套 KVM 各在整型、SIMD 和向量破坏检查镜像上通过 36 次 PTY 启动，最大内核栈用量 16,960 字节。沿用[上一批](common-kernel-guest-arm-copy-20261214.md)口径，每端共 1,368 次动态场景，包含 24 次 systemd 离线工具测试。PID 1 超时单列。另通过 D-Bus、Alpine、外部终端、管道、进程和等待回归。
- 每端各恢复 8 次双核快照，检测出快照及加载后的向量损坏。静态单核和双核、抢占、时钟、持锁暂停和向量负例在持久卷打开修正前通过。修正后重建并检查六种 AArch64 镜像，amd64 整型与 SIMD 镜像也通过指令审计。
- macOS 与 Linux 各通过 trames-kernel-files 101 项、trames-vfs 122 项，以及通用文件层 Clippy 和 VFS 全特性构建。macOS 另通过 trames-vfs 库及测试的 Clippy 检查。macOS 的一条网络测试因本地连接权限失败，开放本地连接后单独重跑通过。

## 边界

本次接入面向 AArch64 单执行 CPU 的动态引导环境。每个挂载最多 4,096 对，Guest 对已入队输入按 4,096 字节计费，空 EOF 也占一个单位。仍不支持非零 VTIME、强制夺取其他会话的控制终端、非会话首进程单独脱离控制终端和 devpts 绑定挂载。下一步处理 cgroup2 和挂载接口。没有切换产品后端或测量 WHPX、Firefox。

## 复现

按[前批说明](common-kernel-guest-arm-tmpfs-20261214.md#复现)编译探针，将名称换成 pty。原生 AArch64 Linux 可加 `--native`。PID 1 单独使用 systemd 根目录运行。

```sh
a=target/aarch64-unknown-none-softfloat/release
b=target/aarch64-unknown-none/release
python3 -B tests/abi/guest/arm_pty.py "$runner" "$root" target/pty-probe \
    "$a/arm.ram" "$b/arm.ram" "$b/clobber/arm.ram"
python3 -B tests/abi/guest/arm_systemd.py --pid1 "$runner" "$systemd_root" "$a/arm.ram"
```
