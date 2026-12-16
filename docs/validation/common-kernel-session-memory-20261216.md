# 原 Session 的内存容量、页表和根目录导入

[通用内核计划](../roadmap/trames-kernel-tramix-20261213.md#guest-内核同步与互斥锁) · 2026-12-16

代码提交 `98619815`，第 384 批。

## 迁移范围

| 原调用方 | 共用实现和删除项 | 仍由部署提供 |
| --- | --- | --- |
| ARM64 和 amd64 的原 Session、旧启动测试 | [同一堆](../../guest/common/arena.rs)使用授予范围内的描述符、按大小分组的空闲页段和小对象位图。移除了 32 个小块、5 个大块和独立伙伴区的固定分区。空闲相邻段合并，页框从另一端取得，扩容优先原地完成 | 启动期间独占的可写范围、页表格式和启动 CPU。仍禁止其他 vCPU 分配，持有禁止抢占区时也不得进入分配器 |
| 两种 ISA 的特权页表 | [通用页表](../../guest/common/cpu.rs)与[原 Session 适配](../../guest/common/session.rs)共享页框所有权和物理地址换算。RAM 中偏移大于等于 3 GiB 的部分从物理地址 4 GiB 继续，保留中断控制器和设备区域。页表、用户页与映射文件使用相同规则 | ARM64 使用 TTBR1，amd64 将高半区直映与最后 2 GiB 的链接地址分离。只向进程页表复制内核半区，用户权限仍由原 Memory 决定 |
| 启动器和 HVF、KVM、WHPX 监控器 | [打包器](../../tests/abi/guest/arm_session.py)仅写启动前缀，按区间选择大页或普通页，保留栈两端保护页。[共同校验](../../tests/abi/guest/session_memory.h)检查版本、容量、文件长度、输入和输出区间 | 各监控器负责映射真实 RAM 和补充随机页。128 MiB 是小镜像的默认值，可以显式缩小或扩大。启动前缀格式有变，监控器和镜像需要配套更新 |
| Hosted 和 Guest 的内存根目录、发行版导入、普通文件 | [原 VFS](../../crates/trames-vfs/src/storage.rs)按平台物理内存或启动时的可分配容量计算默认值。移除 16 MiB 和 1024 节点上限，保留显式配额与持久盘校验。索引已知长度交给[原暂存流程](../../crates/trames-vfs/src/import_work/stage.rs)，短读不发布。弱引用在增长或接近配额时回收，导入通常无需逐项清点全部 inode | 默认容量是上界，不预占 RAM。内核对象、进程页和文件竞争同一批页。启动内存通过原内存压力接口提供给 procfs，不把物理内存容量写成进程的 RLIMIT_AS |

### 风险和现场复现

- Hosted JIT 的 [34 位直通窗口](../../crates/trames-jit-v2/src/native/fastmem.rs)、地址生成和用户态布局保持原样。新的高地址只在 VM 内核使用。本批没有测 JIT 吞吐或设备回退。
- 首次大文件实验在根目录容量检查处失败。解除默认限制后，129 MiB 文件的连续追加仍会将内存缓冲区扩到约 256 MiB。在同一 ARM64 HVF 实验中，432 MiB 板的可用堆为 286,564,352 字节，分配峰值达到 286,541,104 字节，shell 启动 head 返回 126。额外内存对照能启动。修复后已知长度只预留一次，普通大文件增长保留四分之一的扩容余量，预留失败则按请求本身重试。

## 验证结果

相同 432 MiB 配置和原 129 MiB 文件复测，分配峰值降到 149,536,272 字节，减少 47.8%，读首部、追加和读尾部都成功。这里的峰值统计按分配档位取整的同时存活字节，不是宿主 RSS。程序状态各不相同，不能外推为桌面性能提升。

| 实际执行 | ARM64 HVF | ARM64 嵌套 KVM | amd64 KVM | Windows Dev WHPX |
| --- | ---: | ---: | ---: | ---: |
| 静态程序、权限、异常和抢占寄存器 | 9/9 | 9/9 | 11/11 | 11/11 |
| Alpine 3.22.6 | 22/22 | 22/22 | 22/22 | 22/22 |
| Debian 动态程序与 memfd 选例 | 15/15 | 15/15 | 未测 | 未测 |
| [容量和 I/O](../../tests/abi/guest/session_memory.py) | 5/5 | 5/5 | 5/5 | 5/5 |

- 每端分别在 48、173、3136 MiB 下验证 Alpine 版本、MemTotal 和无限制的 ulimit -v。3136 MiB 的高端页框位于物理 4 GiB 以上。512 MiB 板上用 cat 逐字节验证 48 MiB 二进制输入输出。自动容量导入包含 129 MiB 文件和额外 1,100 个目录的根目录，核对目录、首尾与追加内容。
- 双架构离线走查页表，覆盖 ARM64 接近 63 GiB 和 amd64 跨 512 GiB，包含两端栈保护页、权限、设备区间跳过和上边界。ARM64 两端拒绝 4 类无效配置和 6 类破损前缀。Release 审计 ARM64 3,525,821 条指令，amd64 3,970,877 条。原启动镜像保留 HVF、amd64 KVM 和 WHPX 回归。
- [分配器](../../guest/common/arena_tests.rs) 6 项通过，包括多段授予、分裂合并、超过页大小的对齐、重分配失败与混合负载。首次 VFS 库及根目录测试 macOS、Linux 各通过 1,430 项，另各忽略 2 项。macOS 中 15 项网络和时钟测试需在正常系统权限下单独重跑。修复大文件增长后，复测受影响的 VFS、根目录及发行版导入，macOS 227 项和 Linux 228 项通过，各有 1 项忽略。
- amd64 KVM 和 WHPX 的 48 MiB 二进制回显单次分别为 699 和 392 毫秒，大根目录用例分别为 732 和 476 毫秒。时间从进入虚拟处理器到最后返回，包含内核启动及根目录导入，不含创建 VM、打包和宿主侧输出核对。两台机器不同，不能横向比较虚拟化开销。

## 范围和后续

本批完成启动时按容量配置和堆内按需分配。没有实现运行时向宿主增减 RAM、跨 vCPU 页表失效、并发堆、完整内存回收和内存不足处置。连续大对象仍可能受碎片影响。旧启动路径的独立文件和任务状态仍有依赖外部资源和多核的调用方，须等原 Session 接管这些场景后按模块删除。产品默认部署未切换。保留现有网络栈，本批没有验收联网、完整 Debian 桌面、Docker、Firefox、code-server、Vulkan 和移动端。

### 复现

在 Runtime 根目录按[上一批](common-kernel-session-amd64-20261216.md)构建同架构的 Session 和监控器，C 头文件需包含新增的 session_memory.h。下例使用已解包工具链和匹配的 Alpine 3.22.6 压缩包。

```sh
rustc --edition=2021 -Dwarnings --test guest/common/arena.rs -o target/arena-tests
target/arena-tests
cargo test --locked -p trames-vfs --lib --test rootfs
python3 -B tests/abi/guest/arm_session.py target/session-x86 --amd64 --memory-mib 173
python3 -B tests/abi/guest/session_memory.py "$alpine_x86_64" --kernel target/session-x86/kernel --monitor ./session-kvm
```

ARM64 构建时移除 --amd64，使用 ARM64 根目录和带 SESSION_BOOT 的监控器。跨主机可由构建端生成输入前缀，在目标机用 --capture 采集并逐字节比较。
