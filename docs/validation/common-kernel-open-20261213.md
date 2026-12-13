# 打开参数、目录边界与 io_uring 恢复

2026-12-13 · Runtime `e27e66d5` · [通用内核 M3](../roadmap/trames-kernel-tramix-20261213.md#8-开发顺序)

## 已提交的打开请求使用哪个目录

在两个目录分别写入 `/a/leaf` 和 `/b/leaf`，内容为 a 与 b。向 io_uring 提交 OPENAT2，目录 FD 指向 `/a`，路径是 `/leaf`，设置 RESOLVE_IN_ROOT。导入后关闭目录 FD，复用同一个编号打开 `/b`。

旧实现按首字节斜杠跳过目录保留，执行时从新目录读到了 b。现在[导入](../../crates/trames-linux/src/uring.rs)先取得打开参数，再判断是否要保留目录。IN_ROOT 在绝对路径上仍需要原目录。普通绝对路径继续忽略目录 FD。已接受的请求保留原对象、路径字节和解析约束。[共享执行](../../crates/trames-linux/src/direct/uring/actor_file.rs)与[原对象执行](../../crates/trames-linux/src/uring/execute.rs)使用同一份已校验参数。

回归分别验证直接恢复和链式提交。后者用 eventfd 暂停前置读，排队期间替换目录 FD、覆盖用户路径并清空用户提供的解析标志。恢复后两条路径均读到 a。这两项是 Trames 内部生命周期测试。

## 打开参数和错误顺序

在 Linux ARM64 7.0.0-44-generic 上运行 [19 组原生对照](../../tests/abi/linux-open-how.py)。在修改生产代码前额外复现了四项失败，涉及传统调用拒绝未知位、两种调用先返回路径错误和缓存回退掩盖参数错误。[系统调用测试](../../crates/trames-linux/src/file_calls.rs)覆盖普通分派和路径快速入口。

| 条件 | 预期结果 |
|---|---|
| openat 传入未知高位 | 丢弃未知位，打开成功 |
| openat2 传入未知位或 BENEATH 与 IN_ROOT 同时出现 | EINVAL，优先于读取路径或缓存回退 |
| O_CREAT 与 O_DIRECTORY 同时出现，或 O_TMPFILE 缺少写访问 | EINVAL，优先于读取路径 |
| RESOLVE_CACHED 与创建或截断组合 | EAGAIN，优先于读取路径 |
| 只设置 RESOLVE_CACHED，路径地址无效 | EFAULT |
| O_PATH 与读写模式组合 | openat 忽略读写模式，openat2 返回 EINVAL |
| O_ASYNC 或只设置 O_SYNC 的高位 | 前者保留异步标志，后者补全 O_DSYNC |

[通用文件模块](../../crates/trames-kernel-files/src/open.rs)处理传统和严格两种参数格式。用户内存读取、open_how 扩展尾部及 amd64 标志转换仍由 Linux ABI 适配负责。已校验的参数不持有用户指针、宿主锁和文件句柄。

[普通路径解析](../../crates/trames-vfs/src/namespace_lookup.rs)与 [FUSE 恢复](../../crates/trames-vfs/src/fuse/mount/walk.rs)共用目录范围、跨挂载限制、符号链接预算与目标展开。IN_ROOT 将绝对路径与绝对链接目标定位到指定目录，在边界截住父目录查找。BENEATH 拒绝越界。组件展开保留未处理的父目录和尾斜杠的目录要求。挂载、inode、权限和命名空间变更检测仍由 VFS 提供。

当前 VFS 无法保证一次普通查找完全不触发外部 I/O，有效的纯缓存查找仍保守返回 EAGAIN。原生 Linux 可能命中缓存并返回文件。此批只校正缓存请求与其他错误的顺序。

## 验证

| ARM64 宿主 | 通用文件模块 | VFS 默认 | VFS amd64 定向 | trames-linux 默认定向 | trames-linux amd64 定向 | Session 去重后 |
|---|---:|---:|---:|---:|---:|---:|
| Linux | 25 | 1,306 | 468 | 177 | 183 | 24 |
| macOS | 25 | 1,306 | 468 | 177 | 183 | 24 |

两端通过名单逐项核对。VFS 默认测试各有一项平台特有检查，Linux 检查关闭 inode 后的原生 FD，macOS 检查原生时钟事件。其他各列的通过名单相同。默认 VFS 各忽略两个 iOS 测试数据生成器，系统调用测试每种配置各忽略一项手工订阅开销基准。Session 覆盖挂起与恢复、提交者权限、资源生命周期和 seccomp 入口决定等。

格式、执行依赖边界、通用文件模块、VFS、trames-linux 与 Session 的 Clippy 检查通过。无标准库目标 `aarch64-unknown-none-softfloat` 和 `x86_64-unknown-none` 通过库构建。iOS ARM64 编译检查通过。Android ARM64 解释器、JIT 的编译与特性选择检查通过。

amd64 列在 ARM64 宿主验证用户 ABI。此批未运行 amd64 硬件 Guest，未测量 WHPX 或 Firefox 性能。
