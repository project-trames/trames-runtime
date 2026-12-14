# AArch64 Guest 文件权限、所有权与跨引导持久化

[通用内核计划](../roadmap/trames-kernel-tramix-20261213.md#guest-内核同步与互斥锁) · 2026-12-14

## 覆盖范围

代码版本 `f5acb4d0`。M6 单 vCPU 动态入口在 Guest 内使用当前任务的文件系统身份、附加组和能力位。权限检查复用通用内核的文件访问规则。只有私有卷的冷路径查询和实际写回需要存储适配器参与。

| AArch64 调用 | 验证重点 |
|---|---|
| 52 fchmod、55 fchown | 已打开对象、删除后修改、O_PATH 拒绝直接操作、管道两端共享权限、套接字两端独立 |
| 53 fchmodat | 相对目录描述符、末级链接、Debian 原版服务为 /tmp/bus 设置 0777 |
| 54 fchownat、452 fchmodat2 | AT_EMPTY_PATH、AT_SYMLINK_NOFOLLOW、O_PATH、当前目录、无效标志和坏地址 |

本地原生 Linux arm64 上，空字符串配合 AT_EMPTY_PATH 可操作描述符，空指针返回 EFAULT。Guest 的这两个元数据调用采用该结果。原有 newfstatat 行为不变。修改链接自身的权限返回 EOPNOTSUPP，修改链接属主可成功。epoll 和 eventfd 拒绝修改元数据。只读归档返回 EROFS。

## 持久化与并发

- 旧适配器拒绝非零属主和特殊权限位，Guest 也会拒绝非 root 创建。现在从 v4 读取 /tmp 自身和子节点的属主、属组与权限。新节点继承创建者身份，设置 SGID 的目录传递属组。可写卷继续按 nosuid 执行。
- 私有测试协议升级到 `TRMOBJ08`。请求头从 72 字节扩展到 80 字节，目录记录固定部分从 34 字节扩展到 42 字节。操作 17 和 18 使用原有带代数的句柄。修改文件和截断时，存储层在同一事务中处理需要清除的 set-ID 位。临时调整仅影响隔离 VFS 的虚拟凭据，操作失败也会恢复。磁盘格式不变，测试运行器与镜像需要配套重建。
- 硬链接共用 inode。符号链接与套接字节点保留不跟随链接的路径描述符。存储回包成功后才发布元数据，等待期间另一线程复用原描述符不会改变写回目标。覆盖了同名替换、过期句柄、延迟回包、父子并发和提前中断。
- 验证普通用户在有权写入的目录创建文件、目录、链接，修改所属组和写入后清除 set-ID 位。验证 sticky 目录下删除、替换、跟随其他用户的末级链接及受保护的硬链接。重启后重新检查身份、权限和访问结果。

## 结果与限制

- macOS 与 Linux 各通过 71 项通用文件测试、11 项存储适配器测试、59 项 VFS 相关测试和 Clippy。六种 ARM 构建完成指令检查及用户程序二进制比较。
- HVF 和 Linux 嵌套 KVM 各用整数、SIMD、主动覆盖向量寄存器三种镜像执行 8 组元数据场景，共 48 次，最高内核栈占用 20,384 字节。原生 Linux 另对照路径、错误和匿名设备三组。
- 两端各完成 819 次场景运行，含元数据 24、文件系统信息 30、缓存 213、目录路径 132、UNIX 套接字 84、事件等待 93、Debian 应用 39、身份权限 21、描述符 21、Alpine 可写卷 162。另通过终端、进程、管道、Alpine 应用和存储等待回归。
- HVF 主动覆盖向量寄存器构建的存储等待场景 5 首次并发回归时失败一次。Guest 运行 334 ms，退出时两次等待只完成一次。单请求队列的三个请求合计耗时 461 ms，包含退出后排空队列的时间。结果与固定计算循环先结束相符，未确定延迟来源。未调整循环上限和超时，存储等待整组复测通过，单独重复该场景 12 次均通过，最长 219.41 ms。
- [Debian D-Bus 诊断](common-kernel-guest-arm-dbus-20261214.md) 移除了系统调用 53 和套接字权限警告的容许项。两端共 12 次运行都完成两个客户端调用与进程回收。抽象地址和路径地址均只报告 26 与 434。inotify、pidfd 和描述符上限仍阻碍严格验收。未验证多 vCPU 动态入口、产品卷、Windows WHPX 或 Firefox 性能。

## 复现

按[存储适配器构建步骤](common-kernel-guest-arm-store-20261214.md)重建运行器，使用[Debian 引导目录](common-kernel-guest-arm-debian-20261214.md)，按[第 205 批编译命令](common-kernel-guest-arm-dbus-20261214.md)将 name 设为 metadata。在 Runtime 根目录执行以下命令。原生 Linux arm64 可额外传入 --native。

```sh
a=target/aarch64-unknown-none-softfloat/release
b=target/aarch64-unknown-none/release
python3 -B tests/abi/guest/arm_metadata.py "$runner" "$root" target/metadata-probe \
    "$a/arm.ram" "$b/arm.ram" "$b/clobber/arm.ram"
```
