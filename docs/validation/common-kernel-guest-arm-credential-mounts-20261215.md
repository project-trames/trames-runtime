# AArch64 Guest 的 systemd 凭据目录挂载传播对照

[通用内核计划](../roadmap/trames-kernel-tramix-20261213.md#guest-内核同步与互斥锁) · 2026-12-15

## 两组结果

测试提交 `eb374297`，Guest 内核沿用 [上一批](common-kernel-guest-arm-oom-score-20261215.md)。arm_default.py 增加独立的 `--private-run` 控制组。它通过 Guest 里的 Debian mount 命令为 /run 设置私有传播，并让 journald 和三个 tmpfiles 单元在该操作后启动。未更改产品启动策略、内核挂载检查或单元自身的安全配置。

| 条件 | 启动失败单元 | journald | 三个 tmpfiles 作业 |
| --- | ---: | --- | --- |
| Debian 默认传播 | 9 | 243/CREDENTIALS | 均在凭据准备阶段退出 |
| 仅测试时设 /run 为私有传播 | 6 | 228/SECCOMP | 均完成，两个退出码 0，一个 65 |

在 HVF 和嵌套 KVM 上使用软浮点、SIMD、主动破坏 SIMD 寄存器镜像，分别运行带控制台和无终端模式。两组各 12 次，全部通过各自的启动、D-Bus、卸载、关机和新引导读回断言。具体失败原因按每组 6 份控制台日志统计。两个 setup-dev 服务退出码均为 0，systemd-tmpfiles-setup.service 的 65/DATAERR 属于 Debian 单元的 SuccessExitStatus。作业完成不能证明 tmpfiles 配置全部处理成功。

## 定位

额外使用带文件调用日志的本地 HVF 诊断镜像。PID 1 递归设置共享传播。服务进程在 /run/systemd/temporary-credentials 下挂载 tmpfs，重挂载只读后用 MS_MOVE 将其移动到 /run/credentials。源挂载的父挂载为共享，Guest 的 move_tree 检查返回 EINVAL。原有 arm_propagation.c 的 moves 用例要求保留此限制。

诊断镜像还分别试验了只让 fsconfig 识别 noswap、以及同时让传统 mount 识别该参数。后者可以直接建立临时 tmpfs，随后的 MS_MOVE 仍然出现同一错误。这两个仅用于定位的改动均未合入，未添加 noswap 支持。

## 复现与边界

使用[默认目标树](common-kernel-guest-arm-vendor-targets-20261215.md)相同的 Debian 软件包目录和原始 Guest 镜像。对照命令为 `python3 -B tests/abi/guest/arm_default.py --private-run RUNNER ROOT OVERLAY IMAGE...`，去掉开关即为默认组。私有组在 Guest 内逐一检查传播准备服务及三个 tmpfiles 单元处于 active。控制台拒绝 243/CREDENTIALS，并检查 journald 就绪或已知的 228/SECCOMP。

此结果表明默认环境下的凭据准备受挂载传播影响。仍需处理默认环境的挂载隔离，并将通用内核已有的 seccomp 策略安装、进程继承和系统调用入口检查完整接入 Guest。未验证 Windows WHPX 或图形桌面。
