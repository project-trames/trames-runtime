# 原 Session 在真实虚拟机内安装和重开持久根目录

[通用内核计划](../roadmap/hosted-kernel-nostd-20261216.md) · 第 392 批 · 2026-12-17 · 代码提交 `8e0f700d`

## 磁盘所有权和启动顺序

1. Hosted 的 `Vfs::open_disk` 和 Guest 的 [启动入口](../../guest/common/launch.rs)都进入[原 VFS 恢复流程](../../crates/trames-vfs/src/storage.rs)。Linux 路径、inode、打开文件、权限、逻辑配额、清单、日志和恢复全部由运行中的这份 VFS 处理。一个宿主磁盘同时只有一个所有者。
2. [共用设备接口](../../crates/trames-vfs/src/storage/provider/device.rs)传递物理对象键、偏移、长度和数据。[宿主端](../../crates/trames-vfs/src/storage/provider/device/host.rs)复用 Native 目录适配器。设备表按打开分配独立编号，关闭后不复用。先保留句柄再释放表锁，磁盘访问不占用整张表的锁。共享游标按对象保护。目录分批验证并返回，回调可重入。断开时先回收句柄再释放独占锁。
3. [监控器](../../tests/abi/guest/session_disk.h)从启动者获取目录和授权模式，拒绝镜像自带的设备授权。首次安装使用独立空目录、TRAMESR1 和原 `populate_staged`。安装失败时启动者须丢弃该临时目录，禁止提升为正式环境。重开使用 TRAMESD1，输入只含参数、环境和标准输入，禁止重新导入文件。无磁盘授权时保留原内存根目录与裸 ELF 启动。正常退出前等待原 VFS 同步结果。
4. [Guest 设备](../../guest/common/disk.rs)每个 vCPU 有单独窗口，位置由监控器在运行前确定。每次只交付当前窗口，设备从不解引用 Guest 提供的地址。监控器每核提供 64 KiB，传输层自动拆分大请求。短返回、EOF 或已完成部分写入后的错误在实际进度处停止。ARM64 使用 MMIO，amd64 使用端口写入。两个架构共用命令、句柄、错误、读写循环和生命周期。

## 容量和兼容性

- 原 VFS 新建磁盘不再默认限制为 16 GiB 和 131,072 个节点。逻辑配额未设置时按有符号文件偏移和清单的 32 位计数字段表示范围处理。按需分配对象。普通存储报告宿主卷的总空间和可用空间，独立于稀疏文件逻辑长度。部署方显式提供的容量快照、字节配额和已有磁盘记录继续生效。
- 清除打开时 262,144 个节点和回收条目数限制。恢复时按持有独占租约的实际清单和日志长度申请内存，检查溢出、事务顺序、完整性、校验和与短尾。原 128 MiB 清单上限和从它推导的日志大小上限已移除。当前仍需把元数据读入内存，不能保证任意大小的卷在较小内存下恢复。
- 原磁盘格式继续使用 v3–v5 清单和现有两种 WAL。**旧客户端兼容性**有范围限制。旧 Runtime 对节点配额大于 262,144 的清单会拒绝读取，旧版 iPad 文件提供器也曾限制在 100 万。新建或上调配额后的磁盘应配套更新读取器。未批量重写用户已有磁盘，未尝试自动猜测哪些历史配额可取消。
- iPad 文件提供器的只读快照同步按实际编码字节数检查节点和路径数量，校验计数、记录长度和摘要。Xcode 下的独立 macOS Swift 包运行原 RootfsSnapshotTests 共 8 项，全部通过。只将测试资源定位替换为 SwiftPM 的 Bundle.module。未运行真机扩展。

## 验收方法

[磁盘脚本](../../tests/abi/guest/session_disk.py)使用原版 Alpine 3.22.6 minirootfs，512 MiB RAM、四个 vCPU。每个后端独立使用一份全新临时目录。首次安装后保留磁盘，销毁整台虚拟机。向 WAL 追加八个字节模拟未完成的下一帧，并确认重复初始化被拒绝。随后两次启动均不提供归档，必须从磁盘加载 /bin/sh、动态链接器和命令。覆盖稀疏文件、硬链接、符号链接、权限、重命名、删除后打开句柄继续读取、名称复用与同步。17 GiB 偏移写入 4 KiB 后，重开读到逻辑长度 18,253,615,104 字节，删除后第三次启动确认名称消失。另一个带空洞的文件三次读回 SHA-256 一致。

| 后端 | 首次安装 | 无归档重开 | 再次重开 | 拒绝重复初始化 |
| --- | --- | --- | --- | --- |
| ARM64 HVF | 通过 | 通过 | 通过 | 通过 |
| ARM64 嵌套 KVM | 通过 | 通过 | 通过 | 通过 |
| amd64 KVM | 通过 | 通过 | 通过 | 通过 |
| amd64 WHPX | 通过 | 通过 | 通过 | 通过 |

- 最终裸目标检查分别覆盖 ARM64 的 3,585,997 条指令和 amd64 的 3,919,411 条指令。未发现 ARM64 hypercall 或 amd64 Linux 系统调用指令。HVF 另用 `--controls` 验证未授权磁盘启动、缺失目录、伪造授权字段均被拒绝，原内存根目录可独立启动。
- macOS 通过 599 项、Linux 通过 600 项 VFS 定向回归，两端各忽略两项用于导出 iOS 测试数据的任务。macOS 首轮回环绑定返回权限错误，仅重跑该项通过。覆盖存储、日志、权限、共享对象、FUSE、epoll、inotify、命名空间、挂载、perf 和 PTY。原 VFS 迭代共用有序映射的键或值，快照正反向遍历另与 BTreeMap 对照通过。
- 磁盘专项含 127 字节传输窗口上的 131,073 字节读写、打开后删除、只读句柄、目录分批与回调重入、故障和短写前缀、保存超过旧上限的配额及显式 16 GiB 配额拒绝越界。独立 Mac 构建通过 VFS 全特性检查，VFS 库和两个磁盘示例通过 Clippy（no-deps、拒绝警告）。

**跨部署互通。** HVF 同时授予存储和[上批网络](common-kernel-session-wan-20261217.md)，从 Alpine 官方仓库通过 HTTPS 取回索引，完成 apk 签名检查。退出后[Hosted 读取器](../../crates/trames-vfs/examples/session_disk_host.rs)直接用原路径入口打开磁盘，将下载内容与独立样本逐字节比对，再以另一个文件名写回。关闭 Hosted 后，Guest 离线、无归档重启，两个文件摘要均为 `053908505896d02d0e2879aef03acfdcbbf44e405bb670dc48cab7051fc1a97b`，长度 501,528 字节。网络使用宿主现有代理，仓库更新后需重新取样。

## 复现

在 Runtime 目录使用已配置的项目工具链，先构建 [Rust 静态适配器](../../crates/trames-vfs/examples/session_disk.rs)和同架构监控器。以下为 macOS 命令。OUT 指向本次构建目录，ROOTFS 指向上述 ARM64 归档。

```sh
cargo build --locked -p trames-vfs --example session_disk --example session_disk_host
cc -O2 -pthread -DSESSION_BOOT -DSESSION_DISK -DSESSION_STREAM -Wl,-dead_strip \
    -framework Hypervisor -framework Foundation -framework CoreFoundation -framework CoreVideo \
    tests/abi/guest/arm.c target/debug/examples/libsession_disk.a -o "$OUT/hvf"
codesign -f -s - --entitlements tests/abi/guest/hvf.plist "$OUT/hvf"
python3 -B tests/abi/guest/arm_session.py "$OUT/arm" --cpus 4
python3 -B tests/abi/guest/session_disk.py --monitor "$OUT/hvf" --kernel "$OUT/arm/kernel" --rootfs "$ROOTFS"
```

联测时在最后一条命令后增加 `--gateway`、`--hosted`、`--reference`，依次指向 session_gateway、session_disk_host 和同架构仓库索引样本。Linux 使用同架构的静态库与 pthread、libdl、libm 链接，ARM64 选择 arm.c 和 SESSION_BOOT，amd64 选择 kvm.c。Windows 使用 MSVC、whpx.c 和 session_disk.lib。所有监控器都需定义 SESSION_DISK 才能授权磁盘。

## 剩余工作

- 当前是验证监控器。产品默认启动路径、正式环境的安装提升、设备异步队列和故障中断、后台回收、多核磁盘竞争仍待接入和验收。每次物理请求会同步暂停发起它的 vCPU。此次没有验证磁盘吞吐、尾延迟或整机掉电恢复。
- 当前生产 Session 没有进入旧单核实验内核的 /tmp 文件服务。旧 guest/common/store.rs 与 guest_store 示例仍被独立的旧启动、TTY、挂载及延迟与故障注入用例依赖。迁移这些入口和验证场景后才能删除，不能将旧实现计为共用内核已经接管的功能。
- 本批未增加 gVisor 计数，未测试完整 Debian、Docker、Firefox、code-server、Vulkan、移动端执行性能和 JIT 高地址内存直通。
