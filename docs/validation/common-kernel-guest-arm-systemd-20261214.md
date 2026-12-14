# AArch64 Guest Debian systemd 工具与 PID 1 早期挂载

[通用内核计划](../roadmap/trames-kernel-tramix-20261213.md#guest-内核同步与互斥锁) · 2026-12-14

## 实际启动位置

代码版本 `e970cd4c`。使用 Debian 13 arm64 的 systemd 257.13-1~deb13u1、libsystemd-core、libsystemd-shared 和原版依赖。[验收脚本](../../tests/abi/guest/arm_systemd.py)区分启动管理器和离线工具两条路径。

**PID 1 仍在早期挂载阶段冻结。** 单 vCPU HVF 与 Linux 嵌套 KVM 的整数镜像均直接运行 `/usr/lib/systemd/systemd --system --unit=trames.service --log-level=debug`。最初记录的未实现调用为 40、167、264、291。接入 statx 后，程序不再回退到 264 name_to_handle_at。这个调用本身仍未实现。处理 167 的 PR_SET_NAME 后，两端本次运行都只记录到 40 mount。五秒看门狗到期前的控制台输出如下。

```text
Failed to mount sysfs (type sysfs) on /sys (MS_NOSUID|MS_NODEV|MS_NOEXEC ""): Function not implemented
Failed to mount devtmpfs (type devtmpfs) on /dev (MS_NOSUID|MS_STRICTATIME "mode=0755,size=4m"): Function not implemented
Freezing execution.
```

这两次诊断均以失败退出，没有计入通过数。控制台尚未出现启动服务的证据。本次执行只能说明到达此处前观测到的缺口，后续阶段还有待验证。下一批按挂载子系统处理挂载、卸载、对象生命周期、挂载点识别与文件系统视图。/run/systemd 在测试卷中预先存在，/tmp 仍是单独的可写卷。真正启动服务还需可写运行目录等支持。

**离线工具通过。** 每端三种镜像各运行 8 组。由 dash 启动非 PID 1 的 systemd --version，比较 systemctl 和 systemd-analyze 的版本输出，再验证列出服务、查询启用状态、校验单元、路径条件和版本比较。严格检查输出、退出状态、Guest 异常、内核栈和未实现调用。原生 Linux 使用相同二进制和加载器，离线操作使用临时根目录，verify 关闭生成器与手册查询。原生环境不启动系统管理器。

## 实现范围

- [只读引导卷](../../guest/aarch64/memory/address.rs)继续兼容 10 MiB 旧卷。大卷按 2 MiB 对齐，最大 64 MiB，使用 192 至 256 MiB 之间的独立物理地址范围。运行器以文件实际长度限制只读授权，Guest 核对并自行发布 EL1 只读、不可执行的页表项。此次 systemd 归档 20,715,520 字节。EL0 地址空间、目录规模和可写卷限制未提高。
- [通用 statx](../../crates/trames-kernel-files/src/statx.rs)复用 Hosted 的标志校验和 256 字节编码。常规入口、直接查询、io_uring 和 Guest 使用同一规则。[Guest 文件属性](../../guest/aarch64/files/stat.rs)统一 fstat、newfstatat 和 statx 对象选择。支持相对目录、链接跟随策略、空路径、同步标志、设备号、挂载根和唯一挂载标识，不声明不可用的创建时间。当前每个挂载有独立设备号，后续引入绑定挂载时需要独立分配挂载身份。
- [任务名](../../crates/trames-kernel/src/task/name.rs)使用固定 16 字节。Hosted 与 Guest 在读到 NUL 或 15 字节时停止，读取失败不发布。Guest 创建线程与进程时复制值，exec 成功后取可执行路径末段。跨页冷映射只预取实际需要的输入。
- [运行器](../../tests/abi/guest/arm.c)在非终端动态测试显式打开 TRAMES_GUEST_TIMEOUT_REPORT 时，超时输出未实现调用位图与 4 KiB 控制台页。诊断脚本将其解码为错误，不改变看门狗期限。

## 验证

- 原生 Linux 通过 8 组 systemd 对照与 6 组 [statx 和任务名探针](../../tests/abi/guest/arm_statx.c)。Guest 另验证 exec 成功与失败、跨页文件映射。HVF 和 KVM 各通过 1,023 次动态场景，含 24 次 systemd 离线工具、24 次属性与任务名、上批 975 次回归。另通过 D-Bus、终端、管道、进程、Alpine、存储等待和旧运行器兼容检查。
- 两端分别验证刚超过 10 MiB 和恰好 64 MiB 的卷，拒绝越过授权的长度、过小、未对齐及超过上限的镜像。六个 ARM 镜像通过指令审计与用户程序比较，静态单核和双核、抢占、持锁暂停、计时器、内存压力与向量负例在两端通过。amd64 线程和双核并行镜像通过构建和指令审计。
- Apple 与 Linux 各通过 trames-kernel-files 95 项、通用任务名 1 项、Hosted 文件布局与属性及任务名 10 项。trames-kernel-files Clippy 和 trames-linux 全特性构建检查通过。未进行 Windows WHPX 和 Firefox 性能测试。

## 复现

沿用[存储运行器](common-kernel-guest-arm-store-20261214.md)与 [Debian D-Bus 引导目录](common-kernel-guest-arm-dbus-20261214.md#覆盖与复现)，重新构建运行器与 ARM 镜像。在同一发行版引导目录中增加 systemd、libsystemd-shared、libblkid1、libcrypt1、libmount1、libssl3t64、libpam0g、libseccomp2、zlib1g、libzstd1 的 usr 内容。按 D-Bus 的探针编译命令将名称改为 statx。前两项可在 Linux arm64 加 --native，最后一项独立运行以保留真实失败。

```sh
a=target/aarch64-unknown-none-softfloat/release
b=target/aarch64-unknown-none/release
set -- "$a/arm.ram" "$b/arm.ram" "$b/clobber/arm.ram"
python3 -B tests/abi/guest/arm_statx.py "$runner" "$root" target/statx-probe "$@"
python3 -B tests/abi/guest/arm_systemd.py "$runner" "$root" "$@"
python3 -B tests/abi/guest/arm_alpine.py --grants "$runner" "$alpine" "$@"
python3 -B tests/abi/guest/arm_systemd.py --pid1 "$runner" "$root" "$a/arm.ram"
```
