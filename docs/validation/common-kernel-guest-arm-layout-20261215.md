# AArch64 Guest 常量区与 PID 1 控制台诊断

[通用内核计划](../roadmap/trames-kernel-tramix-20261213.md#guest-内核同步与互斥锁) · 2026-12-15

## 引导诊断

Debian systemd 257 作为 PID 1 启动时，在 macOS HVF 与 Linux 嵌套 KVM 上都报告无法挂载 cgroup v1 层级，随后打印 `Freezing execution.`。[上一批](common-kernel-guest-arm-mountfd-20261215.md)临时跟踪已观察到 cgroup2 创建与传统挂载均返回 ENODEV。本批 HVF 临时跟踪记录到回退时对 cgroup 的 mount 返回 ENODEV，之后调用 sync、close_range、waitid，最后进入没有文件描述符的 ppoll。诊断代码在单独的源码副本构建，没有进入正式镜像。

[systemd 运行器](../../tests/abi/guest/arm_systemd.py)现在可分别采集两种信息。原有 `--pid1` 报告的 ENOSYS 列表仍为空。新增 `--pid1-console` 使用现有终端和临时磁盘，标准输入通过管道给出 EOF，保留五秒看门狗。两个后端均在控制台看到 /sys/fs/cgroup/systemd 挂载失败。更早还出现 RLIMIT_CORE、kmod 和共享挂载传播不支持的提示，随后仍继续执行。

两种诊断都以超时退出，未通过服务引导验收。接下来应实现 cgroup2 及真实进程归属。尚不能断言修复后即可启动测试服务。

## AArch64 地址布局

[链接脚本](../../guest/aarch64/kernel.ld)分别生成代码、可写数据、只读常量和零初始化段。[镜像构建器](../../tests/abi/guest/arm.py)把常量放在启动输入末尾与用户程序之间的 64 KiB 窗口 `[0x170000, 0x180000)`。只映射实际占用的整页，EL1 只读，PXN 与 UXN 均置位。原有栈、保护页、用户程序、常驻堆、BSS 和信号返回页地址不变。amd64 继续使用原有段序。

六种 AArch64 镜像中，可写数据末端最大为 `0xe0008`，距第一道栈保护页 `0xef000` 从 8,184 字节增加到 61,432 字节。只读区最少剩余 15,896 字节。两者分开计算，扩展各段仍需注意页对齐。

## 验证

- [布局检查](../../tests/abi/guest/arm_layout.py)核对六种镜像的常量内容、完整页表权限与两道栈保护页。每种都拒绝缺失、可写、可执行、截断、侵入输入、隐式补零和越过用户映像边界七种错误。六种 AArch64 和两种 amd64 镜像通过指令审计。
- [EL0 探针](../../tests/abi/guest/arm.S)与[异常检查](../../tests/abi/guest/arm_check.py)新增常量区读、写、执行三种拒绝路径。HVF 与嵌套 KVM 在整型、SIMD 和向量破坏检查镜像上均通过全部 11 种保护检查。两端通过静态单核和双核、抢占、时钟、压力、持锁暂停和向量负例，各恢复 8 次双核快照并识别损坏。
- 按上一批口径，两端各通过 1,410 次动态场景，含 24 次 systemd 离线工具测试。另通过 D-Bus、Alpine、终端、进程、管道和等待回归。未变更产品默认后端，未测试 WHPX 和 Firefox。

## 复现

在 Runtime 目录使用已构建的镜像与支持存储的运行器。最后两条为独立诊断，当前均预期超时。

```sh
a=target/aarch64-unknown-none-softfloat/release
b=target/aarch64-unknown-none/release
python3 -B tests/abi/guest/arm_layout.py "$a/guest-kernel" "$a/pause/guest-kernel" \
    "$b/guest-kernel" "$b/pause/guest-kernel" "$b/negative/guest-kernel" "$b/clobber/guest-kernel"
python3 -B tests/abi/guest/arm_systemd.py --pid1 "$runner" "$systemd_root" "$a/arm.ram"
python3 -B tests/abi/guest/arm_systemd.py --pid1-console "$runner" "$systemd_root" "$a/arm.ram"
```
