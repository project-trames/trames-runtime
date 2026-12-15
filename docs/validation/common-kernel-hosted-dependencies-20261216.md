# 从 Session 依赖图检查内核移植范围

[通用内核计划](../roadmap/trames-kernel-tramix-20261213.md#guest-内核同步与互斥锁) · 2026-12-16

## 实际构建范围

Runtime `df390453` 的[检查工具](../../tests/abi/kernel-std/README.md)从 trames-session 解析 Cargo 正常依赖。覆盖两个裸目标、Apple 桌面与 iOS、Android、Linux 两种架构和 Windows。每个目标独立解析，amd64 启用相应 ABI，排除测试依赖、构建脚本和过程宏。新增本地 trames-* 依赖默认进入检查，平台和设备后端单列并保留扫描结果。

| 范围 | 结果 |
| --- | --- |
| 两种裸目标的实际选择 | AArch64 有 21 个本地库，amd64 有 22 个。两者均启用 trames-kernel 的 hosted 和 trames-shared 的 hosted、std-locks |
| 自动迁移范围 | 14 个库，1,062 个源文件。扩展后识别 43 处可机械替换路径及 3 个仍有隐式 std 预导入的根模块。处理后这两项均为零 |
| 单列适配库 | platform、native、accel、audio、video、wayland、vulkan 和 x86_64。通过 --adapters 输出显式 std 引用，保留专用宿主实现的审查范围 |

执行后端接口使用 core、alloc 和原时间接口。设备桥和图像资源使用同一份集合、错误与时钟接口。Hosted 保持原有时钟类型和原生资源，锁守卫、设备句柄仍显式依赖 std。未改同步语义、协议限额和 CPU 热路径。图中出现某个特性只表明 Cargo 选择了它，能否链接要靠裸目标构建确认。工具不将通过扫描视为移植完成。

## 本批验证

- 检查工具 9 项通过，按 8 个目标生成特性清单。检查前后均从 Runtime 根执行，避免误用其他工作区。
- 设备桥 13、执行接口 3、图像资源 3，macOS 和 Linux 各 19 项通过。macOS 的 Metal 共享用例在限制环境中返回 95，单独在原生环境复测通过。
- 仅对这三个库检查 Windows amd64、Android arm64 与 iOS arm64。三者均通过。上一批 Windows 原生产品编译针对 ELF 改动。未重跑其他产品、硬件和应用验收。

## 下一处阻塞

内核必须能让原有 Memory、VFS、Linux 和 Session 在没有宿主依赖的构建中继续提供同一份实现。优先沿 Cargo 依赖边界隔离外部能力，并对真正的执行入口做裸编译。跟踪同步时同时检查 parking_lot、TLS 和回调，不以 std 文本命中数代替锁审查。本批没有新增 Guest 实现。
