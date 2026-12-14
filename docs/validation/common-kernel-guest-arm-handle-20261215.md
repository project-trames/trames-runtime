# AArch64 Guest 文件句柄与 cgroup 身份

[通用内核计划](../roadmap/trames-kernel-tramix-20261213.md#guest-内核同步与互斥锁) · 2026-12-15

源码 `db17c77b`。单 vCPU 动态 AArch64 Guest 同批接入 name_to_handle_at（264）和 open_by_handle_at（265）。Debian systemd 257 已能取得 cgroup ID。两端各三轮终端关机测试里，上一批累计出现 18 条获取 ID 失败的日志，本批均为零。测试会拒绝该日志和新增的 ENOSYS。

## 接口与生命周期

- [公共文件层](../../crates/trames-kernel-files/src/handle.rs)负责标志、长度、类型和编解码，参照 [Linux 文件句柄接口](https://github.com/torvalds/linux/blob/v7.0/fs/fhandle.c)、[kernfs](https://github.com/torvalds/linux/blob/v7.0/fs/kernfs/mount.c) 和 [shmem](https://github.com/torvalds/linux/blob/v7.0/mm/shmem.c)。支持 128 字节上限、空路径、显式跟随符号链接、只比较身份、唯一挂载 ID 与可连接句柄。普通和唯一挂载 ID 与 statx 一致。容量不足返回 EOVERFLOW，写回挂载 ID 和所需长度，保留负载区。
- [Guest 端](../../guest/aarch64/files/handle.rs)从路径、工作目录或已打开的文件取身份。句柄本身不保持文件存活。重新打开时重新检查挂载描述符、CAP_DAC_READ_SEARCH、对象和打开标志。O_PATH 描述符可作为取句柄的空路径目标，用作重开的挂载描述符返回 EBADF。重开复用原有打开路径的权限、只读、截断、通知和描述符安装逻辑。
- cgroup2 和 sysfs 的 kernfs 句柄携带 64 位节点编号。可连接句柄按调用者给出的起点限制子树。删除后重建同名 cgroup 或重新启用 pids 控制器，旧句柄返回 ESTALE。tmpfs 和内部 shmem 的句柄携带实例代次与 64 位 inode。绑定挂载之间共享对象，读写限制取自当前挂载。硬链接和重命名保留身份。删除最后一个名字后仍可通过存活的打开引用重开，最后一个引用释放后失效。
- [对象查找](../../guest/common/mounts.rs)只使用所选挂载中的对象，不把外部提供的数值用作表下标或存储令牌。tmpfs 反查先核对对象，再在该实例的有限目录项中选择有效别名，最坏仍需遍历该实例。日常读写与取句柄不增加反向索引维护。
- 引导归档和持久卷没有稳定的反向打开接口。普通导出返回 EOPNOTSUPP，AT_HANDLE_FID 可返回只供比较的身份，使用它重开返回 ESTALE。没有导出宿主文件系统句柄。未接入 Hosted 系统调用分派、嵌套用户命名空间或专用 pidfs、nsfs 锚点。

## 验证

1. [探针](../../tests/abi/guest/arm_handle.c)在 macOS HVF 和 Linux 嵌套 KVM 各通过三种镜像、18 个场景，共 54 次。每端 30 次本地场景没有提交存储请求，最大内核栈使用 20,872 字节。原生 AArch64 Linux 7.0.0-44-generic 使用独立 tmpfs 目录及只读 cgroup 根目录，对照 ABI、错误顺序、重开、能力、边界、kernfs 和 inotify 七组场景。
2. [冷页验收](../../tests/abi/guest/arm_handle.py)把句柄放在偏移 8,188 处。跨块读入及写回各只取两个数据块。旧启动的 tmpfs 句柄无法重开新实例中的同号对象。无权限和无效描述符只读取头部所在块。路径不存在时不读取输出缓冲区。短缓冲区的 8 字节头和 kernfs 的 16 字节结果恰好止于块尾时都只取一个块。输出等待保留已选身份和目标地址，不保留文件表借用。
3. [systemd](../../tests/abi/guest/arm_systemd.py) 每端三次常驻服务归属验证、六次主动关机和六次重新挂卷读回通过。单独的常驻 `--pid1` 仍由五秒看门狗结束。该观察窗口和主动关机场景均记录 keyctl（219）、bpf（280）返回 ENOSYS。未验证完整发行版启动、WHPX 或 Firefox，产品默认后端未切换。
4. 沿用[上一批](common-kernel-guest-arm-power-20261215.md)统计口径，每端 1,713 次动态场景，含 54 次句柄测试，PID 1 单独计数。另通过 D-Bus、终端、管道、进程、Alpine、存储等待、静态多核、抢占、向量负例以及各八次双核恢复和损坏检测。开发期间两轮与动态回归并行的 KVM 测试各有一个镜像未采到带等待任务的 EL1 暂停。单独重跑静态验收，保留原有要求，三种镜像分别采到 70、70 和 84 次带等待任务的 EL1 暂停，均通过。
5. macOS 和 Linux 各通过 91 项公共文件层测试、Clippy 及 trames-session 全特性检查。六种 AArch64 与两种 amd64 镜像通过指令审计。AArch64 保护页最小间距 41,224 字节，常量区最少余 9,072 字节。

## 复现

沿用[上一批运行器与镜像构建方式](common-kernel-guest-arm-power-20261215.md#复现)，存储协议仍为 TRMOBJ10。探针源文件与产物使用 arm_handle.c 和 handle-probe。在具备 CAP_DAC_READ_SEARCH、tmpfs 和 cgroup2 的原生 AArch64 Linux 上可为第一条命令增加 `--native`，省略镜像参数即可单独运行原生对照。

```sh
a=target/aarch64-unknown-none-softfloat/release
b=target/aarch64-unknown-none/release
set -- "$a/arm.ram" "$b/arm.ram" "$b/clobber/arm.ram"
python3 -B tests/abi/guest/arm_handle.py "$runner" "$root" target/handle-probe "$@"
python3 -B tests/abi/guest/arm_systemd.py --poweroff "$runner" "$systemd_root" "$@"
python3 -B tests/abi/guest/arm_systemd.py --service "$runner" "$systemd_root" "$@"
```
