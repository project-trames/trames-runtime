# AArch64 Guest 挂载表与持久卷卸载

[通用内核计划](../roadmap/trames-kernel-tramix-20261213.md#guest-内核同步与互斥锁) · 2026-12-15

代码 `3d850419`。接续[定时信号等待和 Debian 关机](common-kernel-guest-arm-shutdown-20261215.md)。单 vCPU 动态 AArch64 Guest 继续使用同一组隔离单元、Debian 13 的 systemd 257.13 和独立持久盘。没有新增系统调用号。

## 从枚举到卸载

上批已经能执行停止服务与同步操作，但关机程序两次读不到 /proc/self/mountinfo。增加实际挂载表后，PID 1 发现 /tmp 持久卷，先后尝试只读重挂载和卸载，两个操作最初都返回 EINVAL。卷支持只读切换后仍无法卸载，最后定位到通用卸载标志校验拒绝 MNT_FORCE。本批最终验收要求日志依次出现只读重挂载 /tmp、卸载 /tmp、All filesystems unmounted 和第二次同步，并拒绝挂载表解析、同步、卸载或收尾失败。

- [挂载表](../../guest/common/mount_list.rs)从当前命名空间生成 /proc/self/mountinfo、/proc/self/mounts 和数字 PID 入口，/proc/mounts 相对链接到 self/mounts。读到一半时保留本次快照，从偏移零重读时刷新。输出父子挂载编号、设备、绑定源目录、挂载点、挂载属性与传播组，转义空格、制表符、换行和反斜杠。隐藏匿名共享内存、分离子树和未发布的挂载。扩大内部编号间隔以保留原有 813 个进程目录记录的上限。
- [持久卷](../../guest/common/store.rs)使用现有异步存储同步请求。发出前和完成后都检查引用，避免等候期间新开的文件或新进入的工作目录失效。同步失败时保留原挂载。切换只读后拒绝修改，statfs 和挂载表同时反映属性变化。卸载时恢复归档中被覆盖的目录，向卷内监视者发送 IN_UNMOUNT 并移除监视，随后产生 IN_IGNORED。
- [通用标志校验](../../crates/trames-kernel-files/src/mount.rs)允许 MNT_FORCE。本地文件系统没有需要强制中断的远端连接，该标志仍执行普通占用检查。未实现网络文件系统强制断连。启动卷为固定单一授权，忙卷即使请求延迟卸载也返回 EBUSY，卸载后的卷需要新启动才能重新接入。动态挂载的原有延迟分离机制保持不变。

## 验证

| 检查 | Apple HVF | Linux 嵌套 KVM |
| --- | ---: | ---: |
| Debian 有序关机和重启读回 | 6/6 | 6/6 |
| 其中有完整控制台卸载日志 | 3/3 | 3/3 |
| 原有服务管理和两种持续订阅 | 18/18 | 18/18 |
| 最终挂载测试，17 项 × 三种镜像 | 51/51 | 51/51 |
| 相关 Guest 回归，包含挂载测试原有用例 | 39/39 组 | 39/39 组 |

[挂载测试](../../tests/abi/guest/arm_mount.c)检查快照重读、statx 编号、嵌套与绑定、路径转义、隐藏延迟分离子树、只读拒写、描述符与 cwd 占用、卸载通知和目录恢复。两组延迟回包用例让子进程在同步期间打开缓存文件。只读切换与卸载均返回 EBUSY，子进程继续使用原描述符。关机读回还检查 ExecStop 写入的最后一行及跨重载订阅事件。两端各 97 项 trames-kernel-files 单测及 239 项 Hosted VFS 挂载相关测试通过。六种内核构建和布局检查通过。

复用[监听器和运行器](common-kernel-guest-arm-subscriptions-20261215.md)，在产品仓库根目录执行下列命令。Linux 在 Lima 中将运行器换成 /mnt/trames-output/common241/store-kvm。

```sh
(cd runtime && clang --target=aarch64-linux-gnu -Wall -Wextra -Werror -O2 -ffreestanding -fno-stack-protector -fpie -c tests/abi/guest/arm_mount.c -o target/mount244.o && "$(rustc --print target-libdir)/../bin/rust-lld" -flavor gnu -m aarch64elf -z max-page-size=4096 -pie --dynamic-linker /lib/ld-linux-aarch64.so.1 target/mount244.o ../target/common193/root/usr/lib/aarch64-linux-gnu/libc.so.6 -o target/mount244-probe)
cd runtime
python3 -B tests/abi/guest/arm_mount.py target/store241-hvf ../target/common193/root target/mount244-probe target/aarch64-unknown-none-softfloat/release/arm.ram target/aarch64-unknown-none/release/arm.ram target/aarch64-unknown-none/release/clobber/arm.ram
python3 -B tests/abi/guest/arm_systemd.py --shutdown target/observer242-probe target/store241-hvf ../target/common212/root target/aarch64-unknown-none-softfloat/release/arm.ram target/aarch64-unknown-none/release/arm.ram target/aarch64-unknown-none/release/clobber/arm.ram
cargo test --locked -p trames-kernel-files --lib
cargo test --locked -p trames-vfs --lib mount
```

使用的是单一 Guest 挂载命名空间，挂载源显示文件系统类型，未输出全部文件系统专有选项。控制台成功表示 systemd-shutdown 选中的文件系统已完成卸载，内建归档和内核虚拟文件系统仍由实例销毁回收。关机仍记录 ENOSYS 167、220、230、280。未验证多 vCPU、完整 Debian 默认启动树、Windows WHPX 或真实掉电恢复。
