# AArch64 Guest 的命名管道与 Debian initctl 监听

[通用内核计划](../roadmap/trames-kernel-tramix-20261213.md#guest-内核同步与互斥锁) · 2026-12-15

M6，Runtime `e81d7765`。Debian 默认挂载与私有 /run 两组均从四个失败作业降为三个。systemd-initctl.socket 已在 /run/initctl 监听。本批验证到监听就绪，未向 PID 1 发送运行级别切换请求。

## 命名管道

- [文件入口](../../guest/aarch64/files.rs)和[管道端点](../../guest/aarch64/files/pipe.rs)支持 mknodat 创建、归档导入、openat 和按句柄打开。O_PATH 只保留节点，普通打开按设备号与 inode 共享队列。硬链接、改名、删除后继续使用、同名重建、绑定挂载和挂载命名空间均按对象身份处理。
- [等待与恢复](../../guest/aarch64/files/wait.rs)在等待对端时保留描述符预订和打开对象。对端打开后即使马上关闭也能唤醒等待者。信号中断可以撤销预订或按 SA_RESTART 重试。共享描述符表上的 dup3 不能占用预订号，分离后的表能独立复用该号码。
- 与匿名管道共用 PipeData。按本次操作区分 O_RDWR 读写方向，支持向量读写、容量调整、FIONREAD、poll、epoll、断开后的 EOF、EPIPE 与 SIGPIPE。文件通知仍指向原节点。
- [存储协议](../../guest/common/store_abi.rs)升级为 TRMOBJ12，新增 MAKE_FIFO。[提供方](../../crates/trames-vfs/examples/guest_store.rs)仅持有路径句柄，普通写返回 EBADF。节点和权限可跨重启保留，队列字节、等待读写与唤醒都在 Guest 内。运行器与内核镜像需配套重建。
- 第一版为每个打开描述增加了一个指针，两个后端均在 65,536 个描述符的压力用例中提前耗尽内存。终端和 FIFO 现共用一个按需分配的端点字段，保留原有额度和分配大小等级。

## 验证

- macOS、Linux 各通过 15 项存储适配器测试。六种镜像通过布局检查。原生 AArch64 Linux 通过 [15 个对照场景](../../tests/abi/guest/arm_fifo.c)。
- HVF、嵌套 KVM 各用整数、SIMD、主动破坏向量寄存器三种镜像。每种镜像各跑 15 次 tmpfs、16 次持久卷和 6 次特殊场景，共 222 次 FIFO 验证。只有持久卷组提交存储请求，提交与完成数一致。六次冷启动重开均能找到 FIFO 且未读到旧字节。
- 两端各通过 49 组回归，包含描述符满表、内存压力后恢复、匿名管道、终端、文件通知、挂载、SQLite、Node 和 code-server 版本命令。另各跑 24 次管理器相关启动。
- [Debian 启停](../../tests/abi/guest/arm_default.py)共 24 次，覆盖有无控制台。Guest 内要求 systemctl 检查监听单元为 active、test -p 确认文件类型，重启读回成功标记。12 份控制台日志均按顺序出现监听和启动作业完成，journald 的 READY、WATCHDOG 和刷新成功仍存在。分别删除监听记录、修改启动结果、在成功后追加失败作业，36 份变体均被拒绝。运行器记录 ENOSYS 220、230、280。

## 尚未解决

剩余失败为 ldconfig、systemd-logind、systemd-random-seed。单独的 HVF 诊断中，random-seed 打开 /dev/urandom 返回 ENOENT，PID 1 报 logind 启动失败前读取 /proc/sys/kernel/random/boot_id 返回 ENOENT。后者还需验证因果关系。两个 Debian 输入目录均缺少 /usr/sbin/ldconfig。tmpfiles-setup 仍以单元允许的 65/DATAERR 退出，跟踪可见在只读目录创建文件失败。未验证 WHPX 和 Firefox 性能。

## 复现

沿用[存储运行器](common-kernel-guest-arm-store-20261214.md)的构建步骤，重新链接带 GUEST_STORE 的运行器。按[探针编译说明](common-kernel-guest-arm-dbus-20261214.md#覆盖与复现)编译 arm_fifo.c。Debian 目录和镜像参数沿用[前批](common-kernel-guest-arm-journal-20261215.md#复现)。在原生 AArch64 Linux 加入 `--native` 可同时执行原生对照。

```sh
cargo test --locked --offline -p trames-vfs --example guest_store
python3 -B tests/abi/guest/arm_fifo.py "$runner" "$root" target/fifo-probe "$integer" "$simd" "$clobber"
python3 -B tests/abi/guest/arm_default.py "$runner" "$systemd" "$overlay" "$integer" "$simd" "$clobber"
python3 -B tests/abi/guest/arm_default.py --private-run "$runner" "$systemd" "$overlay" "$integer" "$simd" "$clobber"
```
