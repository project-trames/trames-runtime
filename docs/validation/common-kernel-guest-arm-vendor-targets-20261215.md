# AArch64 Guest 挂载通知与 Debian 默认目标树

[通用内核计划](../roadmap/trames-kernel-tramix-20261213.md#guest-内核同步与互斥锁) · 2026-12-15

## 结果

Runtime `c40d3c0f`。M6 单 vCPU 动态镜像首次使用 Debian 13 arm64 软件包自带的 `default.target -> graphical.target` 和依赖树完成启动、卸载、关机及持久卷读回。启动仍处于降级状态。进入 graphical.target 只说明目标事务已完成，本轮没有安装显示管理器或启动图形桌面。

此前 HVF 对照中 mount 命令成功，PID 1 却出现 6 次 `Failed to drain libmount events: Invalid argument`。Guest epoll 拒绝注册挂载表，管理器未能及时更新挂载状态。修复后 PID 1 识别已存在的 /tmp，成功挂载 /run/lock，关机时分别执行 /usr/bin/umount 并完成两个停止作业。6 份控制台日志均无上述报错。

## 通知和生命周期

- Hosted 与 Guest 复用 proc 事件掩码。Guest 的 /proc/self 与数字进程目录下 mounts、mountinfo 按打开描述记录代次。dup 和继承共享进度，独立打开各自确认。正常可读，变化时额外报告 POLLERR 和已请求的 POLLPRI。
- 注册沿用 Guest 事件等待队列。嵌套 epoll 只查询内层状态，在内层成功写出事件后确认。写出失败可以重试。现代挂载接口组装游离树时不唤醒当前命名空间。持久卷等待同步和最后一次引用检查均通过后才通知。
- 当前 Guest 只有一个挂载命名空间。尚未覆盖多 vCPU 并发修改、跨命名空间传播或 Windows WHPX。

## 复现与覆盖

以先前 Debian systemd 测试根目录为基础，在第二个目录解出同一软件仓库的 mount、util-linux、kmod、systemd-sysv、dbus、dbus-system-bus-common 及其动态库的 usr 子树。软件包按 Packages 索引核对 SHA256。运行 `python3 -B tests/abi/guest/arm_default.py RUNNER ROOT OVERLAY IMAGE...`。脚本保留供应商单元、生成器和别名，提供最小 /etc 配置、账户和一个 After=graphical.target 的验收服务。没有安装完整 Debian，也没有执行软件包安装脚本。

- HVF 与本机 Linux 虚拟机内的嵌套 KVM，各覆盖软浮点、SIMD 和主动破坏 SIMD 寄存器三种镜像。每种都运行控制台和无终端两种模式。12 次均由 Guest 的 systemctl 逐一确认 sysinit、basic、multi-user、graphical、run-lock.mount 和 tmp.mount 处于 active，写入 /tmp，触发正常 poweroff 并在独立引导中读回。控制台另核对启动顺序、失败作业集合、实际卸载和最终关机。
- 先前的管理器、持续订阅、系统总线、关机事务共 48 次通过。每端 42 组相关回归通过，其中 arm_mount 每镜像 19 项，共 114 项，含嵌套、边沿、进程间唤醒、游离树和延迟同步失败。
- macOS 和 Linux 各通过 trames-kernel-files 97 项与 trames-vfs 挂载筛选 239 项。六种 Guest 构建及布局检查通过。

## 剩余失败

六份控制台日志均记录 10 个不同的失败启动单元。脚本允许这些已知失败消失，出现新的失败启动作业时会报错。

- dbus、systemd-journald 在执行前以 206/OOM_ADJUST 退出，systemd-journal-flush 也失败。
- systemd-tmpfiles-setup-dev-early、systemd-tmpfiles-setup-dev、systemd-tmpfiles-setup 以 243/CREDENTIALS 退出。
- systemd-initctl.socket 创建 FIFO 返回不支持。ldconfig 为 203/EXEC，systemd-logind 启动时报路径缺失，systemd-random-seed 退出码为 1。尚需区分最小根目录缺件和内核行为。
