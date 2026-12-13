# 命名空间配额与跨任务访问

2026-12-13 · Runtime `5c8e3d6e` · [通用内核 M3](../roadmap/trames-kernel-tramix-20261213.md#8-开发顺序)

## 命名空间配额

[通用配额模块](../../crates/trames-kernel-files/src/credentials/namespace/quota.rs)按直接创建者的 UID 向父命名空间计费。每一层祖先继续使用创建上一级时保留的计数器。某一层额度不足时返回 ENOSPC，自动撤回本次已经记入的额度。降低上限只限制新建，已有命名空间保留到最后一个引用释放。

每个命名空间为首个合法 UID 固定一个内嵌原子计数器。该 UID 创建子命名空间和所有祖先计费都不查账户表。其他 UID 在直接创建及最后释放时需要访问本命名空间的账户表。计数归零后，删除前再次核对对象身份和计数，以覆盖同时重新创建的情况。

[Hosted 适配](../../crates/trames-vfs/src/user_namespace.rs)仍用对象级互斥锁保护额外 UID 的账户表。各层不嵌套持锁。表操作可能分配内存，Guest 接入时应交给可睡眠的对象同步，不能在自旋锁中执行。[通用测试](../../crates/trames-kernel-files/tests/namespace_quota.rs)用禁止查表的适配器检查单 UID 路径，另测多层回滚、两组 UID 争抢额度、最后释放与新建重叠。

在 Linux ARM64 7.0.0-44-generic 测试虚拟机中以 root 运行 [linux-userns-quota.py](../../tests/abi/linux-userns-quota.py)。只修改私有命名空间的上限。保留两个同级或两个嵌套命名空间都能耗尽祖先的两份额度，降低上限不撤销现存引用，关闭最后一个嵌套句柄后两层恢复可用。外层上限前后均为 28543。

## 跨任务访问

[通用访问规则](../../crates/trames-kernel-files/src/credentials/inspection.rs)区分两种身份。proc 链接及内存使用文件系统 UID、GID 和有效能力。pidfd、跨进程内存传输、ptrace 附加和 perf 使用实际 UID、GID 和许可能力。两条路径都检查 Landlock 域关系，并处理同线程组例外、额外能力要求和不可转储映像的原始用户命名空间。自愿跟踪单独处理。

[凭据发布](../../crates/trames-vfs/src/credentials.rs)把目标凭据和相关资源放进同一把 Hosted 读写锁。发布前准备新凭据，解锁后释放旧值。读者不会拿旧身份授权新映像。perf 先取得调用者快照，再读取目标，避免发布者等待时重入读锁。

以普通用户运行 [linux-inspection.py](../../tests/abi/linux-inspection.py)，只访问直接子进程继承的 `/dev/null` 描述符。分别改变 fork 前共享域、调用者后加限制、子进程后加限制，规则只处理 TRUNCATE。对照两个版本 Hosted VFS 的 proc 链接读取和 pidfd 描述符接收结果。

| 情况 | 组合数 | Linux | 旧版 `37375cb5` | 本版 |
|---|---:|---|---|---|
| 调用者未单独加限制 | 4 | 两项成功 | 两项成功 | 两项成功 |
| 调用者单独加限制 | 4 | 链接 EACCES，取描述符 EPERM | 链接 EACCES，取描述符成功 | 链接 EACCES，取描述符 EPERM |

[Hosted 回归](../../crates/trames-vfs/src/landlock.rs)还检查 proc 内存、跨进程传输、跟踪和同线程组。上述原生对照只覆盖表中的两项操作。

## 验证

| ARM64 宿主 | 通用文件模块 | VFS 默认 | VFS amd64 + HostFS 定向 | trames-linux 默认 / amd64 定向 | trames-kernel 定向 | Session 去重后 |
|---|---:|---:|---:|---:|---:|---:|
| Linux | 53 | 1,323 | 281 | 24 / 24 | 31 | 75 |
| macOS | 53 | 1,323 | 271 | 24 / 24 | 31 | 75 |

两端各额外重复 16 轮配额和跨任务访问定向测试。默认 VFS 各忽略两个 iOS 数据生成器，另有一项平台专用测试不同。HostFS 定向用例共用 268 项，Linux 另有 13 项，macOS 另有 3 项。表中 amd64 指用户 ABI。

格式、Clippy 和执行依赖边界检查通过。通用内核通过 `aarch64-unknown-none-softfloat` 与 `x86_64-unknown-none` 构建。iOS ARM64 编译、Android ARM64 解释器与 JIT 编译及特性选择检查通过。本批未启动硬件 Guest，未测量 WHPX 或 Firefox 性能。
