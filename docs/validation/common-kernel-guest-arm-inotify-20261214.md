# AArch64 Guest 文件事件与 inotify 监听

[通用内核计划](../roadmap/trames-kernel-tramix-20261213.md#guest-内核同步与互斥锁) · 2026-12-14

## 实现范围

代码版本 `189499a5`。本批覆盖 M6 的 AArch64 单 vCPU 动态入口。Hosted VFS 和 Guest 共用 [inotify 队列](../../crates/trames-kernel-files/src/inotify.rs)，包括掩码更新、相邻相同事件合并、单次监听、溢出标记和完整记录读取。Hosted 保留原来的锁、宿主目录监听和回声过滤。Guest 在本地投递事件和唤醒任务，无需为事件通知新建宿主请求。

| 接口 | 语义与验证 |
|---|---|
| 26 inotify_init1 | NONBLOCK、CLOEXEC、无效标志、描述符继承和关闭 |
| 27 inotify_add_watch | 路径解析、可读权限、符号链接、仅目录、硬链接复用、掩码替换与追加。冷目录查询期间保留已接受的监听实例 |
| 28 inotify_rm_watch | 无效编号、移除后的 IN_IGNORED、单次监听和最后一个实例引用释放后的索引清理 |
| read、readv、FIONREAD、poll、epoll | 完整记录、短缓冲、单个向量容纳完整记录、非阻塞与阻塞等待、边沿通知、信号中断和用户缓冲区按需调页 |

## 事件顺序和对象寿命

- [Guest 监听索引](../../guest/aarch64/files/inotify.rs)按 inode 路由到监听实例，另按目录项保留已打开对象的父目录和名称。重命名后更新路径，跨目录交换生成两对 cookie。删除一个硬链接时，其他别名继续使用同一监听。
- 可写卷在成功提交后通知目录和文件。验证创建、截断、读写、属性修改、同名替换及删除。删除后继续写入的目录通知遵守 IN_EXCL_UNLINK。
- 描述符复制、进程继承、文件映射和当前目录都能延长对象寿命。验证关闭描述符后分段解除映射、已删除的当前目录，以及 execve 期间程序和动态加载器的打开、读取与最终关闭。
- 每个实例最多 8,192 个监听和 16,384 个普通排队事件。队列分块分配，溢出标记读出前不重复入队。Guest 元数据空间不足时可提前报告溢出。未实现跨实例的 Linux 用户级配额。私有存储协议仍为 `TRMOBJ08`，磁盘格式不变。

## 结果

- Apple 与 Linux 各通过通用文件测试 73 项、存储适配器测试 11 项、VFS 通知相关测试 44 项及 Clippy。六种 ARM 构建通过指令检查和用户程序二进制比较。
- [原生 Linux arm64 对照](../../tests/abi/guest/arm_inotify.c)通过 16 组。Guest 增加写入后重启、冷查询、配额、跨页用户缓冲区和读取失败注入，共 21 组。HVF 和 Linux 嵌套 KVM 各在整数、SIMD、主动覆盖向量寄存器三种镜像运行，合计 126 次，最高内核栈占用 20,368 字节。掩码与溢出场景未发起存储请求。读取失败时保留待取事件。
- 两端各通过 882 次场景运行，含 inotify 63、元数据 24、文件系统信息 30、缓存 213、目录路径 132、UNIX 套接字 84、事件等待 93、Debian 应用 39、身份权限 21、描述符 21、Alpine 可写卷 162。另通过终端、进程、管道、Alpine 应用和存储等待回归。
- [D-Bus 诊断](../../tests/abi/guest/arm_bus.py)删除了对调用 26 和文件监听警告的容许项。两端两种地址合计 12 次运行均取得两次客户端回复并完成回收。严格验收仍受 434 pidfd_open 缺失、描述符上限 64 无法提升到 65,536 影响。本批未验证多 vCPU 动态入口、产品卷、Windows WHPX 或 Firefox 性能。

## 复现

按[存储适配器构建步骤](common-kernel-guest-arm-store-20261214.md)重建运行器，使用[Debian 引导目录](common-kernel-guest-arm-debian-20261214.md)，按[第 205 批编译命令](common-kernel-guest-arm-dbus-20261214.md)将 name 设为 inotify。在 Runtime 根目录执行以下命令。原生 Linux arm64 可额外传入 --native。

```sh
a=target/aarch64-unknown-none-softfloat/release
b=target/aarch64-unknown-none/release
python3 -B tests/abi/guest/arm_inotify.py "$runner" "$root" target/inotify-probe \
    "$a/arm.ram" "$b/arm.ram" "$b/clobber/arm.ram"
```
