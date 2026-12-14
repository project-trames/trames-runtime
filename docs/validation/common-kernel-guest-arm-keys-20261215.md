# AArch64 Guest 会话密钥环与 systemd 共享模式

[通用内核计划](../roadmap/trames-kernel-tramix-20261213.md#guest-内核同步与互斥锁) · 2026-12-15

源码 `01f15d51`。M6 在单 vCPU 动态 AArch64 Guest 和 Hosted 接入 add_key、request_key、keyctl。Debian systemd 257 的服务能在 exec 后读到自己的会话环和用户环链接。上一批 PID 1 测到的两个 ENOSYS 中，keyctl 已消失，bpf（280）仍缺失。日志还提示挂载传播、netlink 和部分 sysctl 等功能缺口。未验证完整发行版启动、WHPX、Firefox 或 code-server，未切换产品默认后端。

## 对象与系统调用

- [公共文件层](../../crates/trames-kernel-files/src/keyrings.rs)持有实例内的对象、命名空间、权限和链接。Hosted 继续使用对象互斥锁，修改有向图时沿用实例索引锁防止相反方向的并发链接形成引用环。[Guest](../../guest/aarch64/process/keys.rs) 的单执行槽采用 RefCell，静态多核配置没有开放这组动态接口。两者都不接入宿主密钥库。fork 复制会话选择，保留环的共享引用。exec 保持会话选择，退出释放任务引用。
- [调用入口](../../crates/trames-kernel-files/src/keyrings/syscall.rs) 对应 AArch64 217–219、Hosted amd64 248–250。支持 keyring、user、logon 三种类型，logon 数据不可读。支持会话、用户和用户会话特殊 ID。keyctl 实现查找、加入、更新、撤销、设置权限、描述、清空、链接、解除链接、搜索、读取和失效，其他命令返回 EOPNOTSUPP。request_key 搜索当前会话可达图，支持将结果链接到目标环，未接入外部构造助手、线程环、进程环和超时回收。
- 参考 Linux [系统调用与拷贝规则](https://github.com/torvalds/linux/blob/v7.0/security/keys/keyctl.c)、[用户数据类型](https://github.com/torvalds/linux/blob/v7.0/security/keys/user_defined.c) 和 [对象分配](https://github.com/torvalds/linux/blob/v7.0/security/keys/key.c)。按 UID 统计对象和有效载荷，未逐字节计入描述和链接开销。单实例 Guest 最多 256 个存活对象。失效时立即移除链接，Linux 可能先返回已撤销，再由异步回收移除链接。
- Hosted 延续任务级输入缓存和输出游标。Guest 在进入对象操作前处理冷输入，输出等待只保留已接受的字节、地址、返回值和对象引用，不跨调度保留锁守卫。短缓冲区返回所需长度，不写前缀。

## 验收

1. AArch64 Linux 普通用户在私有匿名会话用合成数据对照九组行为，覆盖权限不足、撤销、失效、嵌套链接、读写及 fork。两端三种镜像各运行 [15 组用例](../../tests/abi/guest/arm_keys.py)，另含 exec、连续更换 300 次会话及冷页场景。偏移 8,188 处的跨块输入和输出各只读数据块 0 与 8,192，查找失败不触碰输出页。
2. HVF 与本地 Linux 嵌套 KVM 各通过 1,758 次动态场景，含密钥环 45 次。另通过 D-Bus、终端、管道、Alpine、存储等待、静态多核、抢占、向量负例及每端八次双核恢复和损坏检测。
3. 每端另有三次常驻服务归属验证。默认模式及显式 KeyringMode=shared 各六次主动关机和重新挂卷读回，均覆盖有终端和无终端。显式共享模式要求子进程见到独立于用户会话环的会话环，且成员确实包含用户环，服务成功后才触发关机。单独常驻的 `--pid1` 诊断仍由五秒看门狗结束，窗口内和主动关机均只记录 ENOSYS 280。
4. macOS 和 Linux 各通过公共文件层 91 项、VFS 6 项、Linux 默认配置 9 项、amd64 配置 10 项和 Session 44 项测试，含跨页取消、输出等待期间更新及解除链接、原生 x86 编号和二进制载荷。macOS 的回环监听测试首次因端口绑定受限失败，放行后单独重跑通过。公共文件层 Clippy、Session 全特性检查和六种 AArch64、两种 amd64 镜像指令审计通过。

## 内核尺寸与短调用

仅将 AArch64 验收镜像的最终 rustc 优化级别从 O3 调为 O2，保留 thin LTO、两套 64 KiB 栈和保护页。最终源码用 O3 构建普通 SIMD 镜像，保护页前余 16,576 字节。O2 六种镜像最少余 78,008 字节，常量区最少余 8,352 字节。

同一源码、相同用户程序，按 [arm_check.py](../../tests/abi/guest/arm_check.py) 的选择器 6 在 HVF 交替运行整数和 SIMD 两种 O2、O3 镜像，每轮每种组合启动 24 次，每次 128 批，每批 256 次调用。下表记录两次空闲复测的 gettid，单位为纳秒。中位数取各次启动中位数的中位数，P99 按所有批次的单次均摊时间计算。

| 模式 | O2 中位数 | O3 中位数 | O2 批次 P99 | O3 批次 P99 |
| --- | --- | --- | --- | --- |
| 整数 | 40.69 / 40.93 | 41.02 / 41.18 | 58.76 / 51.60 | 63.96 / 60.87 |
| SIMD | 72.10 / 71.94 | 71.94 / 72.10 | 103.84 / 102.38 | 101.56 / 103.35 |

并行回归期间的首轮整数 P99 为 O2 63.31、O3 50.29。空闲时未复现这一方向的差异。三轮中同一模式的中位数差都小于 1%。该测试只覆盖短调用，不能推断实际应用性能。

## 复现

沿用[文件句柄批次](common-kernel-guest-arm-handle-20261215.md#复现)的运行器、根文件系统和构建方法。动态探针使用 arm_keys.c 和 keys-probe。原生 AArch64 Linux 对照可在第一条命令增加 `--native` 并省略镜像。O3 对照在独立输出目录为 arm.py 调用的 kernel_inputs 指定 opt_level=3。

```sh
a=target/aarch64-unknown-none-softfloat/release
b=target/aarch64-unknown-none/release
set -- "$a/arm.ram" "$b/arm.ram" "$b/clobber/arm.ram"
python3 -B tests/abi/guest/arm_keys.py "$runner" "$root" target/keys-probe "$@"
python3 -B tests/abi/guest/arm_systemd.py --poweroff "$runner" "$systemd_root" "$@"
python3 -B tests/abi/guest/arm_systemd.py --poweroff --keys target/keys-probe "$runner" "$systemd_root" "$@"
```
