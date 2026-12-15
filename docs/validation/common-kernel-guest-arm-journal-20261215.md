# AArch64 Guest 的文件预分配、UTS 变更与 journald 就绪

[通用内核计划](../roadmap/trames-kernel-tramix-20261213.md#guest-内核同步与互斥锁) · 2026-12-15

实现提交 `b21ee228`。在 Debian 13 私有 /run 对照中，journald 发出 READY 并进入 running，journal-flush 正常完成。启动失败单元从六个降到四个。默认传播组仍有九个失败单元，产品配置和挂载限制未改变。

## 文件分配

- [Guest 文件操作](../../guest/aarch64/files/metadata.rs)接入 AArch64 fallocate。与 Hosted 一样支持普通分配和 KEEP_SIZE，其他模式返回 EOPNOTSUPP。校验有符号范围、描述符、文件类型、只读挂载、密封和配额。调用保留已有字节和共享打开描述的偏移。
- [稀疏页](../../crates/trames-kernel-files/src/tmpfs.rs)只为尚未拥有的页申请存储。失败时回收本次新增的页，保留原数据和 EOF。[内存卷](../../guest/common/ramfs.rs)在共享映射可以访问页时转交预留额度。截断至相同长度也会释放 EOF 外的预留。memfd 与 tmpfs 无须外发请求。
- 原生 Linux 子进程对照发现 Hosted 的密封判断有两处偏差。F_SEAL_GROW 下越过 EOF 的 KEEP_SIZE 返回 EPERM，F_SEAL_WRITE 下保留已有字节的分配成功，普通写仍返回 EPERM。两端现共用[同一个判断](../../crates/trames-kernel-files/src/memfd.rs)。
- [持久卷请求](../../guest/common/store_abi.rs)升级为 TRMOBJ11。以带代次的句柄、起点和排他终点提交，提供方调用现有 VFS。成功回复后才更新 inode 长度、时间与通知。运行器和镜像需要配套重建，磁盘格式不变。
- 在两个宿主重现了先读三个字节、再扩到 4096 字节、重读仍只有三个字节的问题。[文件缓存](../../crates/trames-vfs/src/file_data.rs)现在按旧 EOF 刷新增长覆盖到的页。[额度检查](../../crates/trames-vfs/src/storage.rs)扣除已有预留，回归使用恰好 4096 字节的额度。

## journald 路径

单独的 HVF 诊断镜像记录到 PID 9 对 /run/systemd/journal/seqnum 执行 fallocate 成功，接着打开 /proc/sys/kernel/hostname 返回 ENOENT。补齐后 PID 1 在处理文件描述符时先尝试 fcntl 命令 1027，再回退到 kcmp。跟踪代码未纳入提交。

- [UTS 文件](../../guest/aarch64/process/uts.rs)包含 hostname、domainname、ostype、osrelease 和 version。可写项与 uname、sethostname、setdomainname 共享初始 UTS 命名空间。每个打开描述分别记录通知进度，重复描述符共享进度。挂载表和 UTS 复用 poll、epoll 的变更通知机制。
- F_DUPFD_QUERY 比较两个描述符当前指向的打开对象。独立打开同一个 inode 仍可区分。诊断中的回退不再触发，未新增 kcmp。
- [启动验证](../../tests/abi/guest/arm_default.py)要求私有 /run 下的 journald、刷新服务和三个 tmpfiles 作业均处于 active。控制台还要依序出现 READY、running、启动作业完成和刷新进程成功退出。拒绝前两批的失败日志，以及删除 READY、修改刷新退出码、伪造启动失败的三种记录。无控制台组也用 Guest 内的 systemctl 核对状态。

## 验证与限制

- macOS 和 Linux 各通过通用文件层 98 项、VFS memfd 14 项、tmpfs 26 项、文件缓存 9 项和存储适配器 14 项。后续修改按受影响范围复验。六种镜像通过布局检查。
- 原生 AArch64 Linux 对照 5 个分配场景和 6 个描述符场景。HVF 与嵌套 KVM 各在整数、SIMD、主动破坏向量寄存器镜像验证 8 个分配场景，共 48 次。包含父子共享映射、配额失败、文件重开和冷启动后重新挂卷读回。
- HVF 和 KVM 各通过 46 组回归，包括 Node、SQLite、code-server 版本命令、文件操作和事件通知。另有管理器、通知、系统总线和关机四组共 48 次。并发运行两个 KVM 套件时，向量破坏镜像的 halt 测试被 SIGALRM 结束，SIMD 无控制台观察组在读回事件记录时触发看门狗。停止并行运行后，在原时限下串行复验两项和后续组均通过。两次超时的根因尚未确定。
- 默认组和私有 /run 对照合计 24 次启动，均检查 D-Bus、持久标记读回、卸载与关机。两个后端的六份私有组控制台日志均观察到 READY、WATCHDOG 和 journal-flush 退出码 0。运行器在两组均只记录 ENOSYS 167、220、230、280。
- 私有组剩余 ldconfig、systemd-initctl.socket、systemd-logind、systemd-random-seed 失败。tmpfiles-setup 的 65/DATAERR 被单元列为成功退出。默认组仍有 243/CREDENTIALS，详见[传播对照](common-kernel-guest-arm-credential-mounts-20261215.md)。未验证日志跨重启保存、长时间运行、WHPX 或 Firefox。

## 复现

按[存储运行器说明](common-kernel-guest-arm-store-20261214.md)重新构建 guest_store 和运行器。沿用[探针编译方式](common-kernel-guest-arm-dbus-20261214.md#覆盖与复现)，分别编译 arm_fallocate.c、arm_descriptors.c、arm_sysctl.c。前两项可在支持 F_DUPFD_QUERY 的原生 AArch64 Linux 上添加 `--native`。Debian 目录沿用[前批](common-kernel-guest-arm-seccomp-20261215.md#复现)。

```sh
for name in fallocate descriptors sysctl
do
    python3 -B "tests/abi/guest/arm_$name.py" "$runner" "$root" "target/$name-probe" "$integer" "$simd" "$clobber"
done
python3 -B tests/abi/guest/arm_default.py "$runner" "$systemd" "$overlay" "$integer" "$simd" "$clobber"
python3 -B tests/abi/guest/arm_default.py --private-run "$runner" "$systemd" "$overlay" "$integer" "$simd" "$clobber"
```
