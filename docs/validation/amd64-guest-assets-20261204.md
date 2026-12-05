# 按构建 profile 选择 guest CLI 与发行版资产

2026-12-04，独立 research/amd64-kvm，基于 dda76d92。

trames-distro 新增 guest-amd64 feature。默认 profile 继续读取 target/guest-cli；
amd64 profile 读取 target/guest-cli/amd64。producer 新增 --arch amd64，原无参数
命令不变。两个目录分别保留清单与静态 ELF；Distro 构建脚本在嵌入前验证目标三元组、
ELF64 little-endian 头与 e_machine、源码摘要和产物 SHA256，不根据输入文件自动
切换 guest ISA。重用缓存也核对目标和 ELF 机器类型。

同一 feature 选择 Alpine 3.22.6 的官方 x86_64 URL/SHA256、musl loader/alias 路径，
以及 rootfs 命令校验和 musl 安装使用的 GuestAbi。默认 ARM 产物与 ABI 保持原选择。
Android 的既有 Waydroid 冷包合同明确使用 AArch64；该数据校验不表示 amd64 可执行
ARM Android。Linux 产品仍只应将同架构 CPU 与 task profile 配对。

两份 CLI 来自相同源码摘要：
422616c011b2a7dcb7885195a63a8d209e31405acdfc4e04e5489c16cae14b80。
amd64 静态 CLI SHA256 为
667938a079a05eb5aa9c7ad921e5df2480360b997241d76d59049c2faa24ccfb；
默认 ARM CLI 为 a4b9b27406c93d524a3bbebfe3ec5c50caf5ef3f6dc2003979d3e915eba5da8e。
两次 producer 的后续调用均重用各自资产，没有覆盖另一份。

本地 Distro 双 profile 各 50 项测试通过，覆盖 CLI 安装、重复安装和注入 ELF 机器类型，
选定 ABI 的 rootfs/脚本链校验及 Android 固定合同。Apple 双 profile 严格 clippy、
Linux ARM Distro 检查和 Python 语法检查通过。真实构建脚本在隔离副本中接受匹配的
amd64 清单/ELF；拒绝 ARM target 的清单，也拒绝伪称 amd64 target 且 SHA256 正确的
ARM ELF。没有改动生产资产来执行反例。

[记录目录](amd64-guest-assets-20261204/) 保存最终测试、构建与反例输出、清单和源摘要。
初次 Android 测试还暴露了旧断言依赖 ARM64 文案的问题；现按实际 aarch64 ABI 名称
检查，架构拒绝行为仍保留。Linux 常规 CLI 的硬件验收在配套产品提交中单独记录；
本记录本身不宣称这些新 CLI 产物已经在 KVM guest 内执行。

接入产品默认环境时，发现共享 Components 默认要求 Vulkan=true；amd64 profile
现改为 auto，交给产品现有能力解析，避免尚未接通的 trampoline 阻止普通命令启动。
默认 ARM 的 true 保持。该跟进的环境测试 10 项与严格 clippy 通过，另存源摘要。
