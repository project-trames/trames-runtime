# AArch64 Guest 文件锁与 SQLite 持久化

[通用内核计划](../roadmap/trames-kernel-tramix-20261213.md#guest-内核同步与互斥锁) · 2026-12-15

代码 `1f1be745`。针对[上批服务验收](common-kernel-guest-arm-family-20261215.md)中 `state.vscdb` 的 `SQLITE_IOERR_LOCK`，本批把通用文件锁接入 AArch64 动态 Guest。HVF 三种镜像的原版 code-server 均完成 HTTP 验收，未再记录 SQLite 错误。两份数据库均可在冷启动后打开。另用真实的 SQLite 写竞争和重启读回验证事务数据。

## 锁的所有权与释放

- [共用 LP64 ABI](../../crates/trames-kernel-files/src/locks/abi.rs)处理 32 字节的 `struct flock`，保留填充字节，区分无冲突、进程冲突和 OFD 冲突。Hosted 和 Guest 沿用各自的用户内存入口，复用相同的编解码、区间规范化、合并拆分、整文件锁转换和 POSIX 死锁图。
- [Guest 文件锁](../../guest/aarch64/files/locks.rs)接入 `F_GETLK / F_SETLK / F_SETLKW` 和 `F_OFD_GETLK / F_OFD_SETLK / F_OFD_SETLKW`，两组记录锁互相冲突。独立的 `flock` 支持共享、独占、转换、解锁和非阻塞操作。普通文件按设备与 inode 匹配，硬链接共享锁，删除后同名新文件独立。
- POSIX 记录锁归文件描述符表所有，按表保存可见 TGID 和持有的 inode。共享同一表的线程可更新已有锁。fork 或 `CLOSE_RANGE_UNSHARE` 复制的表不继承 POSIX 锁。关闭同一 inode 的任一普通描述符、dup3 覆盖、区间关闭、成功 exec 的 CLOEXEC 清理和最后一个表成员退出都会释放对应锁。OFD 和整文件锁随打开文件描述的最后一个引用释放，包括 mmap 持有的引用。
- 冲突等待使用[原有文件续体](../../guest/aarch64/files/wait.rs)，保留原始描述、已规范化区间和等待登记。按 inode 唤醒后重试。POSIX 等待按表检查死锁，信号可中断或按 SA_RESTART 重启。没有新增宿主锁、服务线程或轮询。仍限单 vCPU 动态 Guest，同一 inode 的区间数受通用层的 1,024 条上限约束，元数据不足时可能返回 ENOLCK。

## 应用结果

| 运行方式 | 结果 |
| --- | --- |
| HVF 整数、SIMD、寄存器破坏测试镜像 | 三次服务启动均成功，四个 HTTP 请求均返回 200，20,168,531 字节工作台脚本逐字节一致。仅记录 io_uring_setup 探测的 ENOSYS 425 |
| HVF 复用各自的服务卷重启 | [只读检查](../../tests/abi/guest/arm_code_storage.js)打开应用和共享存储两份 state.vscdb，六次 integrity_check 均为 ok。ItemTable 均为 0 行，此处只能证明数据库结构和可读性 |
| 原生 Linux、HVF 与嵌套 KVM | [发行包 Node 的 SQLite 测试](../../tests/abi/guest/arm_sqlite.js)在主进程未提交时由子进程读到旧值，子进程写入得到 SQLITE_BUSY。主进程提交、再次写入并回滚，第二次启动读回已提交值且完整性校验通过 |
| 嵌套 KVM 的原版服务 | 带客户端的整数镜像触发 30 秒看门狗，无应用输出，诊断位图仅有 425。未通过 HTTP 服务验收 |

初次复测沿用 8 KiB 文件预算，SQLite 能加锁后写入超出预算，出现 SQLITE_FULL 和 ENOSPC。最终测试改用 1 MiB 测试卷，产品配额未变。嵌套 KVM 的 SQLite 双进程测试曾触发普通五秒看门狗，最终使用现有的 30 秒服务测试看门狗。没有修改发行包或应用内超时。

HVF 仍有 `uv_interface_addresses` 错误 97。用同一 Node 在原生 ARM64 Linux 调用 `os.networkInterfaces()`，观察到 AF_NETLINK、SOCK_RAW、NETLINK_ROUTE，随后是 bind、getsockname、RTM_GETLINK 和 RTM_GETADDR 的分段应答及 NLMSG_DONE。当前 [Guest socket 入口](../../guest/aarch64/files/unix.rs)只接受 AF_UNIX。后续需基于 Guest 的接口状态处理路由查询。尚未验证浏览器编辑、长时间运行和 Windows WHPX。

## 回归与复现

- 嵌套 KVM 的[进程容量探针](../../tests/abi/guest/arm_process.S)初次运行有一次在检查上限时已成功创建第四个子进程，原本依赖第一个子进程睡眠 40 毫秒，整次运行耗时 461 毫秒。改用管道保持三个子进程存活，检查 EAGAIN 和 WNOHANG 后先释放两个，观察到退出且不消费记录，再释放指定等待的第三个。两端三种镜像均保留四次创建与四次回收断言并通过。
- 嵌套 KVM 的 192 MiB 只读归档边界检查触发过一次五秒看门狗。按原时限单独复跑失败及未执行的两种镜像均通过，未确认超时原因。

- Apple 与 Linux 的 trames-kernel-files 各 97 项通过。trames-linux 库测试按 lock 筛选各 39 项通过，其中 Mac 初跑有五项网络用例因权限失败，单独允许本地套接字后重跑五项通过。
- [锁探针](../../tests/abi/guest/arm_locks.c)在原生 ARM64 Linux 对照 15 组。Guest 增加 CLOEXEC 跨 exec 检查，每端三种镜像合计 48 次。覆盖负长度、文件尾、最大偏移、错误码、硬链接、解除映射、跨页输入输出、线程拆表、等待、信号、死锁和进程退出。
- 六种 ARM 镜像通过指令和布局检查。每端完成 1,923 次原有动态回归、30 次稀疏地址和调度检查、18 次线程组检查、21 次 Node 运行、三次 CLI 版本查询。systemd 每端三次服务检查、30 次关机和 30 次读回通过。常驻 PID 1 仍由默认看门狗结束，ENOSYS 记录为 bpf（280）。

本批同步更新了进程探针，需按[进程验证](common-kernel-guest-arm-process-20261214.md)重建 process-probe。沿用[服务镜像工具链](common-kernel-guest-arm-service-image-20261215.md#回归与复现)，按其他 arm64 动态探针的方式编译 arm_locks.c。原生对照在 ARM64 Linux 给前两个脚本添加 `--native`。服务先使用空白卷，再原地重新挂载同一卷。检查两次 RESULT 均为 `0x4d350000`，解码 OUTPUT 核对 HTTP 响应与两条 integrity ok，并检查没有 SQLite 或空间错误。

```sh
a=target/aarch64-unknown-none-softfloat/release
python3 -B tests/abi/guest/arm_locks.py "$runner" "$root" target/locks-probe "$a/arm.ram"
TRAMES_GUEST_SERVICE_TEST=1 python3 -B tests/abi/guest/arm_node.py --sqlite "$package" "$root" "$runner" "$a/arm.ram"
for mode in client check-storage; do
    python3 -B tests/abi/guest/arm_code_service.py "--$mode" "$package" target/service-files "$root" "$a/arm.ram" "target/$mode.ram"
    TRAMES_GUEST_SERVICE_TEST=1 TRAMES_GUEST_TIMEOUT_REPORT=1 "$runner" "target/$mode.ram" --store target/editor-disk 1048576
done
```
