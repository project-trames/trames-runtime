# 默认内存策略与共享哈希容器

[通用内核计划](../roadmap/trames-kernel-tramix-20261213.md#guest-内核同步与互斥锁) · 2026-12-16

## 修正验收条件

上一批给 readv 手动配置了 4 GiB，掩盖了默认配置的失败。基线 `583ab645` 在 1 和 4 CPU 下都能复现 `ReadvTestNoFixture.TruncatedAtMax` 退出 137。进程默认 512 MiB、会话默认 1 GiB，缺页时触发了 Trames 自设的额度。用同一份 ELF 验证本批时不传任何内存参数。历史 gVisor 脚本的显式配额不能作为默认行为的证据。

| 原有入口 | 共享实现 | 行为和边界 |
| --- | --- | --- |
| 内存、会话、命令行、FFI 和移动端 | `7e58aec6` 的 MemoryLimits 和 trames-memory | 未配置时不设额外的提交页额度，地址上界只作表示，不预分配。默认 RLIMIT_AS 无限。单设进程额度保留系统管理的总量，单设总量同时约束单进程。显式额度校验非零、页对齐、顺序和 ABI 上界。 |
| 系统统计、内存压力和独立进程入口 | 原 FFI 的采样逻辑移入 trames-shared，平台调用在 Hosted 侧 | macOS 和 iOS 用系统及 Mach 统计，Linux 和 Android 用 sysinfo，Windows 用 GlobalMemoryStatusEx。按需读取，容量不充当分配门槛。显式总量沿用原计费。 |
| Android 环境、Swift 会话 | 产品入口传递相同的可选配置 | Android 的 auto 经编辑、重开仍为 auto，取消按可用量折半和固定的选择范围。iOS 真机仍有原有的应用剩余额度保护。 |
| HashMap、HashSet、散列器和流表 | `1d0db599` 的 trames-shared 集合、hash 和 flows | Hosted 继续用标准库，裸目标用关闭默认特性的 hashbrown 和带密钥的 SipHash-1-3。原流表、五元组、NAT 地址选择及 IPv6 流标签逻辑复用。锁与等待不变。 |

动态 ARM Guest 在启动时取 16 字节私有熵，每个新表只需一次原子取号。裸目标依赖固定 nightly 的 hashmap_internals。静态 amd64 镜像目前没有使用该随机表，首次使用前还要接入启动熵。裸链接探针的固定种子只用于测试。

## 同一 ELF 对照

macOS Hosted 解释器分别用 1 和 4 CPU 对照原生 AArch64 Linux，逐名核对。网络走内部虚拟回环。以下每列为一次配置的结果。

| 套件 | Linux | 默认 1 CPU | 默认 4 CPU |
| --- | --- | --- | --- |
| readv | 32 通过 | 32 通过 | 32 通过 |
| memfd | 20 通过，1 跳过 | 20 通过，1 跳过 | 20 通过，1 跳过 |
| msync | 110 通过 | 110 通过 | 110 通过 |
| udp_bind | 12 通过 | 12 通过 | 12 通过 |
| socket_ip_udp_loopback_non_blocking | 12 通过 | 12 通过 | 12 通过 |

唯一跳过项为 `MemfdTest.TmpfsFilesHaveSealSeal`。正式 CLI 单跑 TruncatedAtMax 默认退出 0，分别显式设置 512 MiB 单进程或总量时均退出 137。这个负对照只证明显式限制仍生效，未验收耗尽后的所有 Linux 错误路径。直接使用 macOS 宿主回环时，udp_bind 的 5 个跨地址族用例和 Linux 有差异，基线和本批相同，仍需处理。

## 其他验证

- macOS 解释器内核测试 639 通过、7 忽略。原生 Linux 实测 F_SEAL_EXEC 成功后封印值 62，未知位 64 返回 EINVAL。`6f5fa767` 据此更正测试，未改生产封印逻辑。
- 内存库 macOS 415、Linux 452 通过，各 5 忽略。共享库 Hosted 两端分别 52 和 53 通过，裸配置 16 通过。会话 ARM 与 x86 ABI 分别 45 和 46 通过。CLI 和 FFI 内存相关测试 17 通过。
- Windows Dev 原生检查 7 个库及测试目标，实时内存采样通过。Swift 7 项和 Android 宿主应用 10 项通过，覆盖 Alpine 会话。Android Java debug 构建和 ARM64 NDK 检查通过。没有移动端真机验收。
- 两种架构的裸链接探针均执行。Hosted HVF 和 KVM 映射撤销通过。ARM Guest 在 HVF 和 KVM 各通过 51 个随机、36 个事件和 33 个环形队列场景。amd64 普通与 SSE 镜像仅构建。上述 ELF 对照在 Hosted 执行，尚未开展全量 gVisor、WHPX 桌面和 Firefox 性能验收。
- 依赖扫描、执行边界、裸目标 Clippy 与格式检查通过。显式 std 路径 2,354 处，普通库文件候选 734 处，含同步 561 处。memory、net、vfs、linux、session 仍依赖 std。

## 后续边界

继续排查页描述符和映射长度限制，区分虚拟地址保留、实际提交与真正的资源耗尽。保留用户明确选择的预算和平台实际内存约束。正常启动和回归用例均先验默认配置，额外配额只用于专项验证。
