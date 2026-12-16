# 通用内核生产依赖检查与 tmpfs 配额

[通用内核迁移计划](../roadmap/hosted-kernel-nostd-20261216.md) · 2026-12-16

代码提交 `60dcddc1`，第 365 批。

文件系统改动在 `ba41cf83`。本批继续 P1。原有部署方式保留，Guest 产品入口尚未切换。

## 构建与依赖

- Linux 调用层、Session、执行引擎、音频、Wayland 和 Vulkan 都显式选择共享库的部署特性。Hosted 保留原同步与设备依赖。裸目标下 Session 不再通过这些路径启用内核的 hosted 或共享库的 std-locks。原有协议栈仍在 VFS、Linux、Session 的生产依赖中。
- [依赖检查](../../tests/abi/kernel-std/src/graph.rs)分别解析两个裸目标的 ELF、引擎、网络、VFS 和 Linux。Session 另覆盖两个裸目标和六个 Hosted 目标，检查原有内核依赖、部署特性和 ABI。VFS 和 Linux 允许无特性的 trames-platform DXG ABI，继续检查其传递依赖。
- [运行方式](../../tests/abi/kernel-std/README.md)中新增 `--deployment` 汇总源码里的宿主依赖候选，覆盖上游错误挡住的模块。单独的测试文件和平台条件仍需复查。扫描器 12 项通过，执行边界检查通过。扫描 1,138 个源文件，当前可机械替换的 std 引用为零。该数字不包含待审的锁、设备和存储接口。
- 在 Runtime 根目录执行 `python3 tests/abi/kernel-std/check.py`。工具分开编译引擎、VFS 和 Linux 组合、完整 Session，保留各自日志。任何组失败都会返回非零。

| 裸目标生产构建 | ARM64 softfloat | x86_64 |
| --- | --- | --- |
| trames-engine | 通过 | 通过 |
| trames-vfs 与 trames-linux | VFS 80 条诊断，52 个文件 | VFS 80 条诊断，52 个文件 |
| trames-session | 18 个依赖包失败 | 18 个依赖包失败 |

两端的 VFS 诊断数与上一批相同。直接依赖包括对象锁、perf 的 parking_lot、宿主文件和 HostWait，另有下游类型错误。Linux 调用层尚未完成类型检查。完整 Session 还包含原生执行、音视频、桌面、压缩和加密依赖，特性合并会使部分公共依赖启用 std。未删除生产模块来绕过这些错误。

## tmpfs 和内部共享内存

- 对照 [Linux shmem 实现](https://github.com/torvalds/linux/blob/master/mm/shmem.c)，两个 LP64 目标按总页数的一半向下取整计算缺省块数和 inode 数。显式百分比按页向上取整。没有内存容量信息的独立 VFS 不引入额外挂载配额。
- [通用实现](../../crates/trames-kernel-files/src/tmpfs.rs)供 Hosted 的 mount、fsopen、fspick 和当前 Guest 挂载路径共用。重挂载保留省略项，拒绝低于用量的限额，也拒绝把已取消统计的维度重新设为有限。无限额维度在 statfs 中返回零。
- 删除 Guest 每挂载 4,096 槽位的位图和 4,065 个 inode 的截断。匿名文件按已占用的编号段管理回收，关闭时只标记待回收项，最后释放后移除空段。保留实际物理资源与现有挂载编号编码的约束。
- 两端 memfd 共用内部 shmem 的 statfs 编码。Guest 内部 shmem 不再继承用户挂载配额，Hosted 不再报告根盘容量。实际内存分配仍受资源管理约束。

## 定向验证

- 原生 Linux 7.0.0-44 的独立挂载空间内，总页数 2,026,100，默认块数和 inode 数均为 1,013,050，剩余 inode 1,013,049。取消两项配额后分别尝试恢复有限值均失败。memfd 写入前后块和 inode 统计均为零，标志为 32。
- Mac 与 Linux 各通过 6 项通用文件测试和 54 项 VFS 挂载相关测试。初次失败的绑定别名用例原本没有初始 RAM 容量，补充 256 MiB 测试容量后单独复验通过。随后各通过 9 项 memfd、配额及 statfs 定向检查，部分用例重叠。
- Hosted Session 在 Mac、Linux 和 Windows Dev 原生检查通过。Windows 使用 guest-amd64，随后增量检查更改后的 VFS 通过，临时目录已清理。Mac 交叉检查完整 Windows Session 时缺少 MSVC 的 C 头文件。三个原生构建均有既存的 `run_queue::Epoch<C>: Sync` 递归深度警告。
- ARM64 Guest 镜像指令检查通过。Mac HVF 上验证默认挂载、配额、预留、嵌套、策略、无外部存储请求和 4,100 个目录。剩余一个 inode 时打开匿名文件，确认新建返回 ENOSPC，关闭后立即新建成功。另验证 memfd 的基本行为、独立于挂载配额及 4,200 次回收和复用。

## 仍待完成

本批合并了配额和统计规则。Hosted Vfs 和实验 Guest Files 仍有各自的对象表。完整 VFS 接入后仍需切换调用方并删除旧表。独立内存根盘的存储策略不属于本批 tmpfs 挂载默认值。后续按对象处理等待与取消，隔离宿主磁盘和外部设备。完整 Guest 联网、多 vCPU、WHPX、Firefox 和 Vulkan 性能仍未验收。
