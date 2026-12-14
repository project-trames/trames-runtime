# AArch64 Guest 电源管理与 systemd 主动关机

[通用内核计划](../roadmap/trames-kernel-tramix-20261213.md#guest-内核同步与互斥锁) · 2026-12-15

源码 `671aafde`。单 vCPU 动态 AArch64 Guest 接入 reboot（142）。Debian systemd 257 在有终端和无终端两种情况下都能完成指定的 oneshot 服务，主动关闭 Guest，随后从新实例读回服务写入的 cgroup 路径。

## 退出与重启

- [公共策略](../../crates/trames-kernel/src/power.rs)先检查 CAP_SYS_BOOT，再检查两个魔数和命令的低 32 位。未知命令返回 EINVAL。嵌套 PID 命名空间的电源动作、kexec 和休眠返回 EOPNOTSUPP。Hosted 会话仍只接受 HALT 和 POWER_OFF。
- [Guest 实现](../../guest/aarch64/power.rs)将 CAD_ON 和 CAD_OFF 保存在当前实例内，冷启动默认开启。没有接入物理键盘组合键。RESTART2 在权限和命令校验通过后才调入冷页，复制到首个 NUL，至多 255 字节。读错返回 EFAULT，不提交重启。
- HALT、POWER_OFF、RESTART、RESTART2 分别返回实例终止码 `0x4d350100` 至 `0x4d350103`，与普通程序退出码分开。内核释放映射引用、文件和任务，再检查堆。运行器关闭存储队列并等候已提交的请求，随后销毁虚拟机。[运行器](../../tests/abi/guest/arm.c)从保留报告区读取调用者 PID、CAD 状态和长度受限的参数，按十六进制输出参数字节。没有调用宿主电源接口。
- [测试适配器](../../tests/abi/guest/arm_power.py)在两组重启验收中核对事件后，用同一启动镜像和卷重新启动一次。参数只作数据传递，不解释为宿主命令。产品环境的自动重启策略尚未接入。

## systemd

原来的无终端 `--pid1` 在两端仍由五秒看门狗结束。HVF 临时跟踪看到 PID 1 早期发出 CAD_OFF，最后停在 epoll_pwait。常驻管理器可以在服务完成后继续等待，超时本身无法判断服务是否成功。

新增 [`--poweroff`](../../tests/abi/guest/arm_systemd.py) 让 trames.service 检查自身属于 `0::/system.slice/trames.service`，将实际路径写入临时卷，再 exec Debian 的 /bin/true。仅在成功后由 systemd 的 `SuccessAction=poweroff-immediate` 触发 POWER_OFF。验收要求调用者为 PID 1、CAD 已关闭、无内核故障、新实例读回完整路径。有终端时还检查子进程退出、作业完成、启动完成和关机日志。

每端三种镜像各通过两种终端配置，共六次关机与六次独立读回。原有 `--service` 另各通过三次。窗口内仍有 keyctl（219）、name_to_handle_at（264）和 bpf（280）返回 ENOSYS。没有覆盖发行版默认目标、完整停服和卸载流程、WHPX 或 Firefox，产品默认后端未切换。

## 回归

1. [电源探针](../../tests/abi/guest/arm_power.c)在 macOS HVF 与 Linux 嵌套 KVM 各通过 42 次，最大内核栈用量 16,560 字节。覆盖失去能力、魔数、命令、跨页读错、空串、无终止符上限、子进程关机、两种重启后的卷保留和状态重置。RESTART2 的参数从偏移 8,188 跨两个冷块，授权时各读一次，拒绝时没有读取数据块。
2. 延迟存储完成，父进程等待写入时由子进程关闭实例。每次退出前均有两次请求、一次 Guest 完成，运行器等到第二次回执后才释放内存。两端各三次冷启动均读回单字节 A。
3. 沿用[上一批](common-kernel-guest-arm-memfd-20261215.md)统计口径，每端通过 1,659 次动态场景，含 42 次电源探针，PID 1 单独计数。另通过 D-Bus、终端、管道、进程、Alpine、存储等待、静态多核、抢占、向量负例及各八次双核恢复和损坏检测。
4. 六种 AArch64 与两种 amd64 镜像通过指令审计。AArch64 最小保护页间距 57,608 字节，常量区最少余 9,248 字节。macOS 和 Linux 各通过公共内核默认配置三项、无默认特性两项电源测试、内核 Clippy 和 trames-session 全特性检查。

## 复现

按[存储运行器说明](common-kernel-guest-arm-store-20261214.md)重新链接本批 arm.c，存储协议仍为 TRMOBJ10。沿用[探针编译方式](common-kernel-guest-arm-dbus-20261214.md#覆盖与复现)，源文件与产物分别使用 arm_power.c 和 power-probe。电源探针仅在隔离 Guest 内运行。

```sh
a=target/aarch64-unknown-none-softfloat/release
b=target/aarch64-unknown-none/release
set -- "$a/arm.ram" "$b/arm.ram" "$b/clobber/arm.ram"
python3 -B tests/abi/guest/arm_power.py "$runner" "$root" target/power-probe "$@"
python3 -B tests/abi/guest/arm_systemd.py --poweroff "$runner" "$systemd_root" "$@"
python3 -B tests/abi/guest/arm_systemd.py --service "$runner" "$systemd_root" "$@"
```
