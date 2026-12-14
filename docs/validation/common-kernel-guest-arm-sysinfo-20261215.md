# AArch64 Guest 系统统计与 proc 视图

[通用内核计划](../roadmap/trames-kernel-tramix-20261213.md#guest-内核同步与互斥锁) · 2026-12-15

## 实现与统计口径

源码 `9e5f4e6f`。单 vCPU 动态 AArch64 Guest 接入 sysinfo（179）与 /proc/meminfo、/proc/loadavg、/proc/uptime。Hosted 和 Guest 使用[同一份 112 字节 ABI 编码](../../crates/trames-kernel/src/system_info.rs)，Hosted 沿用原有会话统计。Guest 只读取虚拟时钟、调度队列和本地内存对象，未引入宿主采样、锁或定时线程。

- [Guest 统计](../../guest/aarch64/system_info.rs)按秒向上取整返回 uptime，proc 输出百分之一秒，空闲时间累计调度器等待唤醒的区间。负载按查询时的可运行任务数采样，按整秒计时，间隔达到五秒后更新，采用定点指数衰减。查询间发生又结束的负载可能漏记，未模拟 Linux 周期采样或不可中断睡眠权重。
- MemTotal 取四个用户地址空间的私有页容量、已提供的共享文件页池和内核堆可用容量之和。排除只读归档、页表、保留栈及 exec 暂存区。各池有独立用途和上限，空闲总量不代表单个进程可申请的额度。按 4 KiB 取整返回 MemFree，当前 MemAvailable 与它相同。无交换区，Cached 只计 tmpfs。AnonPages 统计私有驻留帧，含装入的 ELF 页和私有写时复制页。
- [地址空间](../../guest/aarch64/memory/address/pages.rs)在装入、缺页、写时复制、fork、替换、丢弃、截断和退出时更新计数。零页读取不扣减，文件池按占用的帧槽计费，含冷映射保留。tmpfs 按实例汇总，绑定挂载不重复计数。采样前沿用 statfs 回收已无引用的已删除文件。proc 分段读取沿用同一份快照，回到偏移零时刷新。
- SIMD 镜像曾触及第一个内核栈保护页。[链接布局](../../guest/aarch64/kernel.ld)把启动分配器元数据放到第二个向下增长的栈和启动参数之间，范围为 [0x112000, 0x11f000)。独立段仅允许 EL1 读写，禁止执行。两个 64 KiB 栈和保护页保持原位。该窗口当前恰好放下 52 KiB，超出会在链接时失败。

## 验证

1. [探针](../../tests/abi/guest/arm_sysinfo.c)在 macOS HVF 和 Linux 嵌套 KVM 各通过三种镜像的 18 次运行。每端 12 次本地运行没有提交存储请求。原生 AArch64 Linux 另通过 ABI、错误指针、只读跨页及 proc 字段对照。
2. 8 页匿名映射读零不占用私有帧，首次写入减少 32 KiB，丢弃、定址替换、解除映射后恢复。fork 加入睡眠子进程后可运行数和总数为 1/2，退出后恢复。覆盖绑定挂载、截断撤销私有页、已删除文件最后关闭和分段快照。冷卷重开后在偏移 8,184 处跨页写回，审计记录一次目录读取和两次数据块读取，原文件内容未变。
3. 沿用[上一批](common-kernel-guest-arm-times-20261215.md)口径，每端通过 1,572 次动态场景，含新增 18 次。另通过 D-Bus、终端、管道、进程、Alpine、等待、静态多核、抢占和向量负例。每端恢复 8 次双核快照并检出刻意损坏。修正最后关闭后的统计后，重跑系统统计、cgroup、tmpfs、statfs、proc 与 systemd 相关场景。
4. 六种 AArch64 和两种 amd64 镜像通过指令检查。[布局验证](../../tests/abi/guest/arm_layout.py)核对分配器及常量段的内容、页权限，并分别拒绝 7 类错误段。最小保护页间距 57,616 字节，常量区最少余 8,848 字节。
5. macOS 和 Linux 各通过通用内核 2 项、Hosted 默认和 guest-amd64 各 3 项相关测试，以及通用内核无默认特性检查、Clippy 和 trames-linux 全特性构建检查。macOS 另通过通用内核无默认特性的两项单测。
6. 每端三次 Debian systemd PID 1 服务归属与退出验证通过。非终端 `--pid1` 诊断仍在五秒后由看门狗终止，记录到 142、219、264、279、280 未实现。未验证完整启动和关机、WHPX 或 Firefox，产品默认后端未切换。

## 复现

沿用[上一批运行器和镜像构建步骤](common-kernel-guest-arm-times-20261215.md#复现)，重新链接 Guest，存储协议仍为 TRMOBJ10。探针源文件和产物改用 arm_sysinfo.c 与 sysinfo-probe。原生 AArch64 Linux 上可为探针命令增加 `--native`。

```sh
a=target/aarch64-unknown-none-softfloat/release
b=target/aarch64-unknown-none/release
python3 -B tests/abi/guest/arm_layout.py "$a/guest-kernel" "$a/pause/guest-kernel" \
    "$b/guest-kernel" "$b/pause/guest-kernel" "$b/clobber/guest-kernel" "$b/negative/guest-kernel"
set -- "$a/arm.ram" "$b/arm.ram" "$b/clobber/arm.ram"
python3 -B tests/abi/guest/arm_sysinfo.py "$runner" "$root" target/sysinfo-probe "$@"
python3 -B tests/abi/guest/arm_systemd.py --service "$runner" "$systemd_root" "$@"
```
