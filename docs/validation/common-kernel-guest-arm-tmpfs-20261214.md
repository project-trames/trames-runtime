# AArch64 Guest 临时文件系统与可写共享映射

[通用内核计划](../roadmap/trames-kernel-tramix-20261213.md#guest-内核同步与互斥锁) · 2026-12-14

## 范围

AArch64 动态 Guest 的单 vCPU 引导环境现在可以挂载可写 tmpfs，并在 devtmpfs 的固定设备之外创建子目录。Debian 的 dash 可以在挂载后做管道和文件重定向。将原版动态 ELF `/bin/true` 写入 tmpfs、赋予执行权限并从中执行也已通过。

- Hosted 和 Guest 共用 [tmpfs 挂载参数](../../crates/trames-kernel-files/src/tmpfs.rs)。Guest 以启动时的元数据区容量为百分比基数，默认上限取该区的一半。配额是上限，按稀疏文件已分配的 4 KiB 页计费，底层空间不足仍可提前返回 ENOMEM。每挂载最多 4,064 个动态名称。
- [Guest 文件对象](../../guest/common/ramfs.rs)独立于目录项。硬链接、打开的文件、映射和延迟卸载保持对象身份。目录操作、Unix 套接字路径、权限、通知、同步、statfs 和截断在 Guest 内完成。挂载覆盖的持久卷仍用原存储协议。
- tmpfs 上可写的 MAP_SHARED 直接引用文件持有的页帧。映射前先取得全部页帧并核对配额，私有写仍按页复制。已有页帧与 read、write、截断、重新扩展及 fork 共享数据。读到自身映射时先在内核取一页快照。仍可恢复写权限的共享映射会阻止只读重挂载，即使描述符已关闭。只读挂载下旧描述符不能新建共享写映射。

## 验证

- macOS HVF 和 Linux 嵌套 KVM 各通过 1,239 次动态场景。沿用[上批](common-kernel-guest-arm-mounts-20261214.md)的 1,059 次，增加 [60 组 tmpfs 场景](../../tests/abi/guest/arm_tmpfs.py)各三种镜像，含 48 组复用的路径、元数据和 inotify 用例。每端新增场景中，174 次未发出存储请求，另外 6 次各有一次显式全局 sync 且授权收支相等。新增场景的内核栈峰值为 21,008 字节。
- 稀疏文件、链接、映射、fork 和共享页读写 5 组还在原生 Linux 临时目录通过。未在宿主运行挂载用例。另行通过 D-Bus、终端、管道、进程、Alpine 和存储等待回归。
- 六种 ARM 镜像通过指令审计与用户代码一致性检查。两端通过静态单核、双核、抢占、时钟、持锁暂停和向量负例。amd64 线程和双核并行镜像通过构建及指令审计。
- macOS 与 Linux 各通过 trames-kernel-files 98 项、Hosted 挂载 74 项、trames-kernel-files Clippy 及 trames-vfs 全特性构建检查。

## 剩余差异

1. 原版 systemd 的离线工具在两端各通过 24 次。PID 1 单独运行均在 5 秒超时，缺失调用记录为 fsopen（430）。本批中间版本的 HVF 临时跟踪观察到 /dev/shm、/run 挂载成功及 /run/systemd、/run/credentials 创建成功，devpts、cgroup2 和 cgroup 传统挂载返回 ENODEV。跟踪只保留有限的路径前缀和最近调用，尚不能确定最终停点。没有启动服务。
2. 共享写映射提前为文件长度内的空洞计费，可能在 mmap 时返回 ENOSPC。尚未逐次跟踪用户写映射造成的时间戳和通知变化。可写卷的共享写回、可写挂载的 bind 和修改配额的 remount 未接入。
3. Debian cat 直接在两个普通文件间复制时会尝试 copy_file_range（285）。实测用户态回退后内容正确，但严格测试检测到了 ENOSYS。上表只计入经过管道的重定向用例。文件直接复制仍需按系统调用语义补齐。
4. 该批没有切换产品后端，也没有测量 Windows WHPX 或 Firefox 的性能。

## 复现

使用[引导目录与运行器](common-kernel-guest-arm-systemd-20261214.md#复现)，依照 [D-Bus 探针的编译命令](common-kernel-guest-arm-dbus-20261214.md#覆盖与复现)生成 tmpfs、path、metadata、inotify 四个探针。仅在原生 AArch64 Linux 上给 arm_tmpfs.py 加 `--native`。最后一条是独立诊断，预期保留失败退出码。

```sh
a=target/aarch64-unknown-none-softfloat/release
b=target/aarch64-unknown-none/release
set -- "$a/arm.ram" "$b/arm.ram" "$b/clobber/arm.ram"
python3 -B tests/abi/guest/arm_tmpfs.py "$runner" "$root" target/tmpfs-probe "$@"
python3 -B tests/abi/guest/arm_systemd.py "$runner" "$root" "$@"
python3 -B tests/abi/guest/arm_systemd.py --pid1 "$runner" "$root" "$a/arm.ram"
```
