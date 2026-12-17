# Debian 默认目标在原 Session 上的整机启动

[通用内核计划](../roadmap/hosted-kernel-nostd-20261216.md) · 第 395 批 · 2026-12-17 · 代码提交 `08e6e1ac`

## 迁移边界

| 范围 | 公共实现与调用者 | 处理 |
| --- | --- | --- |
| systemd 启动 | [原发行版初始化](../../crates/trames-distro/src/systemd.rs)供 Hosted 和 [Guest 适配](../../guest/common/init.rs)调用 | 镜像策略 1 保留容器环境、只读 sysfs 和既有登录策略。策略 2 使用整机环境，按发行版配置启动 logind 和控制台。两者共享设备、容量、机器标识和 PID 1 凭据验证。 |
| 命名空间 | [VFS 命名空间句柄](../../crates/trames-vfs/src/linux_namespace.rs) | 取消捕获句柄的重复枚举，保留挂载投影升级。已支持的初始命名空间按 Linux 保留 inode 展示。内部对象编号、挂载命名空间排序与计费不变。 |
| 移动挂载 | [挂载入口](../../crates/trames-vfs/src/mounts.rs)和 [move_mount](../../crates/trames-vfs/src/mounts/fd.rs)复用[传播计划](../../crates/trames-vfs/src/mounts/propagation.rs) | 在原命名空间结构修改许可内处理。移动保留原树 ID，只计入新增副本。先核验所有接收方额度，随后建立各级对等组和从属关系。非共享目标直接重接原挂载。 |
| 文件名解析 | [VFS 路径遍历](../../crates/trames-vfs/src/namespace_lookup.rs) | 继续执行的路径查找与普通查找共用虚拟节点来源。递归绑定后仍遵循 procfs 和 sysfs 的实际挂载身份。 |

## 为什么之前只到达了部分服务

1. 去掉容器环境标识后，systemd 仍根据 PID 命名空间 inode 判定处在容器内。对照 Linux 初始命名空间的链接、stat 和内核头文件，修正了对外可见编号。容器启动仍显式声明自身身份。
2. 整机启动时多个服务在准备凭据时以 243/CREDENTIALS 退出。实际失败的是将挂载从 /dev/shm 移入 /run/credentials 的 MS_MOVE。原实现对有传播关系的移动一律返回 EOPNOTSUPP。修复后 journald、sysusers、sysctl 和 tmpfiles 继续执行。
3. logind 随后以 226/NAMESPACE 退出。它用文件描述符指定挂载目标，用路径选择绑定源。可恢复遍历选中了磁盘里的同名空目录，普通遍历却选中了 procfs。回归测试在修复前明确得到 Root，修复后两种遍历指向相同的挂载对象。未关闭原厂服务的命名空间保护。

## 复现

沿用 [Debian 默认服务用例](../../tests/abi/guest/arm_default.py)的包目录、配置和验收脚本。准备目标架构的 Debian 13 systemd、D-Bus、dash、coreutils、mount、util-linux、相应动态库与 libc-bin 的 ldconfig。ARM64 和 amd64 均使用四个 vCPU、1 GiB 内存和临时持久盘。在 Runtime 根目录执行下列命令。监控器沿用[上一批](common-kernel-session-systemd-20261217.md)的磁盘设备选项。支持实时终端的监控器还可追加 `--live`。

```sh
python3 -B tests/abi/guest/session_default.py "$dir" --prepare "$kernel" "$root" "$overlay" "$ldconfig"
python3 -B tests/abi/guest/session_default.py "$dir" --monitor "$monitor"
python3 -B tests/abi/guest/session_default.py "$dir" --check
```

[验收程序](../../tests/abi/guest/session_default.py)按顺序启动四个独立实例。只有第一次启动带根目录归档。第二个实例检查首次关机的落盘结果，更新 /usr 目录时间戳来模拟发行版更新。第三个实例直接从同一块盘再次启动默认目标，第四个实例验证再次关机后的文件。两次都检查随机种子文件非空、权限 0600。摘要只由虚拟机中的进程写入受限文件并在比较后删除，测试不输出内容和摘要。

- 保留原厂 `default.target` 到 `graphical.target` 的链接。测试增加一个在默认目标之后执行的验收单元，逐项检查服务状态、FIFO、目录与缓存，成功后请求关机。根目录本身可写，因此无需旧只读板为 /etc、/var 和 /root 模拟的独立暂存挂载。仍要求 /tmp 和 /run/lock 的实际挂载和卸载、两次文件系统同步、完整关机及新实例读盘。
- 检查 PID 1 就绪、D-Bus、journald、journal-flush、logind、initctl、三组 tmpfiles、随机种子与 ldconfig 的执行记录。拒绝启动或停止失败的任务。原测试将 PID 1 对随机种子单元的所有 cgroup 诊断也计为种子保存失败。整机检查将已知 cgroup ID、监视移除和内存属性提示分开记录，继续拒绝种子读写、服务、进程退出及任务失败。用本地日志注入 7 种错误检验拒绝路径，另核验 7 种启动记录编码与非法输入。
- macOS、Linux 各验证了 162 个不同的 VFS 用例和 6 个发行版初始化用例，按测试名去重并以最后一次结果为准。覆盖 nsfs 的链接和打开文件、路径继续执行、移动整棵挂载树、从属组接收、跨命名空间后续挂载及资源不足回滚。另发现从属挂载移至主挂载同一位置时，传播回原位置的副本会错误覆盖移动结果。文件描述符测试在修正前得到父挂载 ID，修正后目标保留原 ID，从属位置得到副本，卸载后两端均恢复。

## 结果与边界

本批使用同一版 Debian systemd 257.13-1~deb13u1。两个镜像的静态检查分别覆盖 ARM64 的 3,675,858 条指令和 amd64 的 4,022,866 条指令。前者未发现 hypercall，后者未发现 Linux 调用。HVF 实时终端另通过容器模式服务管理和重开，核对 12 个任务。

表中单位为秒。每格取该实例的监控器计时，首次整机运行包括导入根目录，第二次从持久盘启动。两次整机计时都包含调试输出、验收服务和关机。每次读盘也需要新建实例。各后端的硬件、嵌套关系和并行负载不同，这些单次计时不能作为桌面响应或后端排名依据。

| 四核后端 | 控制台 | 首次整机 | 读盘 | 第二次整机 | 复核 |
| --- | --- | ---: | ---: | ---: | ---: |
| ARM64 HVF | 实时 | 7.525 | 0.163 | 2.469 | 0.145 |
| ARM64 嵌套 KVM | 实时 | 117.060 | 1.753 | 122.636 | 1.732 |
| amd64 KVM | 捕获 | 19.408 | 0.453 | 15.308 | 0.453 |
| amd64 WHPX | 捕获 | 15.273 | 0.287 | 5.497 | 0.288 |

上述四组运行都完成了两次启动、关机和冷盘检查。16 个实例退出码均为零，8 次整机启动的失败任务集合均为空。WHPX 两次启动中 systemd 自报启动时间为 4.300 和 4.163 秒，口径不含完整的导入和关机流程。

- ARM64 嵌套 KVM 最初在捕获模式触发 150 秒监控器超时，当时没有中间控制台记录。改用实时终端后，两次 systemd 自报启动耗时约 99 秒和 107 秒，均在同一时限内完成整个启动和关机过程。随后单独重跑首次捕获启动，监控器观察时限设为 240 秒，147.163 秒后通过，记录 268,659 次抢占。单次结果距离原时限不到 3 秒，首次超时的具体原因仍未确认。测试支持通过 `--timeout` 指定每个监控器的观察时限，未改动发行版服务超时和内核调度参数。
- 日志中仍有 cgroup ID、memory 控制文件、inotify 监视移除与 PR_SET_MM 的兼容性提示。logind 的 incoming 目录首次绑定报 ENOENT 后由 systemd 重试成功。测试没有使用私有 /run、屏蔽服务或替换发行版二进制来取得成功。
- 本次接管了原 Session 的 Debian 默认服务路径，精简目录没有安装桌面环境。`graphical.target` 到达只证明该目录内的目标依赖和测试服务成功。真实登录会话、完整发行版镜像、Docker、桌面、WHPX 渲染及 Hosted 性能仍需验收。
- [旧 ARM 板](../../guest/aarch64/main.rs)仍通过 [root](../../guest/common/root.rs) 使用独立挂载状态，承担独立存储、故障注入和图形等尚未迁完的场景。本批保留旧版只读归档和独立 /var/lib 卷的测试，未向该板增加新语义。生产 Session 的整机启动只用原 trames-vfs，未删除仍有调用者的旧挂载模块，也未将其记录为清理完成。
