# R0 挂载与启动回归

2026-12-20 · [重构计划](../roadmap/common-kernel-native-execution-20261220.md)目标 1–3 · 父提交 `50054ec5` · 修正、测试和本记录同提交。改前版本与构建错误见[进度表](common-kernel-native-progress.md#版本和复现)。

## 改动与反例

- [挂载表](../../crates/trames-vfs/src/mounts.rs)通过默认哈希器和可失败的预留消除 no_std 的 E0599。路径缓存预留失败时，沿已有挂载关系计算绝对路径。用容量溢出强制走失败分支，比较递归绑定树全部路径。此项只覆盖缓存预留失败，未模拟整机耗尽内存。
- [子挂载索引](../../crates/trames-vfs/src/mounts/children.rs)复用公共 Catalog 和持久有序树。删除在短锁内增长、遍历和清理弱引用数组的旧路径。Guest 在锁外准备并回收版本，读者固定快照后在锁外匹配。最近的子挂载直接保存，其他条目按注册顺序逆向查找，重新登记时去重。移动、卸载和 FUSE 失效解除旧索引，废弃草稿的弱引用在增长时清理。最终匹配仍依赖子挂载的真实父关系。原先的分配保护保持开启。
- [WHPX](../../tests/abi/guest/whpx.c)区分能力查询和处理器计数器的返回长度变量，消除局部变量遮蔽。[KVM](../../tests/abi/guest/kvm.c)曾在同一镜像安装成功后拒绝前台启动，返回 2 且无输出。共用磁盘选项已识别 `--launch`，KVM 入口只认 `--capture`。现按磁盘启动标志选择 Session。普通前台命令沿用调用方的生命周期，捕获与诊断模式保留超时。

## 结果

| 平台或范围 | 实际运行与结果 |
|---|---|
| Apple Silicon Hosted | VFS 挂载 85 项、FUSE 失效与延迟卸载 2 项、systemd 6 项通过。包含约 6.5 万挂载的共享传播、mountinfo 和卸载，四个并发写者、回调内重入、弱引用清理、挂载额度失败后恢复。补强弱引用数量断言后单项复测通过 |
| Linux Hosted | x86_64 GNU 的 trames-kvm、trames-session（guest-amd64）release 检查和 session_disk 静态库构建通过 |
| freestanding | aarch64-unknown-none-softfloat、x86_64-unknown-none 的 trames-vfs 检查及四核生产内核链接通过。ARM64 检查 3,692,980 条指令，AMD64 检查 4,061,994 条指令。公共执行边界检查通过 |
| HVF 与 KVM | 各 4 vCPU、512 MiB。Alpine 初始化、同卷前台 echo、80 个同级 tmpfs 挂载、移动及卸载、再启动 echo 均通过。每次启动检查退出码 0、准确输出和空错误流。KVM 首次失败后只更换监视器，内核 ELF 相同 |
| Windows Dev WHPX | 4 vCPU、4096 MiB。正式脚本以 MSVC /W4 /WX 编译监视器通过。原有 Alpine 环境以 Guest 离线冷启动两次，/bin/echo 依次输出 before 和 after，均退出 0，错误流为空。验证后清理临时组件 |

Windows 沿用产品 `6bd1858` 与原有桌面服务库（Runtime `bae2d447` 环境），仅更新本次监视器和 Guest 镜像进行测试。未重建整包。没有更改默认部署，未重跑浏览器、完整 gVisor 或整机内存耗尽测试。历史 `0xbad9` 启动阻塞未再出现。性能收益尚未测量。

## 可回放产物

使用仓库固定 Rust 工具链，未启用诊断探针。以下为 SHA-256。HVF 和 KVM 测试用同架构 ELF 打包 512 MiB 模板，Windows 使用 4096 MiB 产品模板。

| 输入或产物 | ARM64 | AMD64 |
|---|---|---|
| Alpine 根文件系统 | `eaba4c90ec1fa3b6a62e35bcd1d1746921e07d7c6fea8346371fff2cab50165e` | `db51a7eed1b8ca650bfee2b664830d4b8ed09b77830edd59e008f9fa7d5b140e` |
| kernel ELF | `c2c78dbeafcf8d796966d386cf98738b71e7871bb9128c3893ed2ddf430abe4a` | `802918496af318db4429c251c509fec0c2e17552bfc781ebf441415e5cc16f69` |
| 512 MiB | `a79f2daed271c5b8b1af64c6880bdc2991c11fc4e6440fb6f17b6d13d398c20e` | `ae4c148a332b5cd1d0839733fd47ea76e9831da16d2c679784125556e511a24b` |
| 4096 MiB | `5adc10e764d657f400935b6aff4864662f9aad41fdba062573cc39dab6b8fc77` | `e4f849ae7a8fe020e1a7b4fb7f1b5c431d90c5ae409d56f81aadfc5e888a125d` |

在 Runtime 根目录执行。用支持 SESSION_DISK 的同架构监视器和 Alpine minirootfs。[回归脚本](../../tests/abi/guest/session_mounts.py)使用独立临时磁盘，支持先用 `--images` 生成用例，再将该目录和脚本一起放到匹配的机器运行。

```sh
cargo test --locked -p trames-vfs --lib mounts::
cargo test --locked -p trames-vfs --lib -- entry_invalidation_removes_mount_stacks entry_notification_after_lazy_unmount
python3 scripts/build-guest-cli.py
python3 scripts/build-guest-cli.py --arch amd64
cargo test --locked -p trames-distro --lib systemd::
python3 tests/abi/guest/arm_session.py "$OUT/arm" --product --cpus 4 --memory-mib 4096
python3 tests/abi/guest/arm_session.py "$OUT/amd64" --amd64 --product --cpus 4 --memory-mib 4096
python3 tests/abi/guest/session_mounts.py --kernel "$OUT/$ARCH/kernel" --rootfs "$ALPINE" --monitor "$MONITOR"
```
