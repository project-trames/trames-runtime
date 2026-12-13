# 用户命名空间映射与补充组权限

2026-12-13 · Runtime `1c236e92` · [通用内核 M3](../roadmap/trames-kernel-tramix-20261213.md#8-开发顺序)

## 改动范围

[通用内核](../../crates/trames-kernel-files/src/credentials/namespace.rs)现在管理用户命名空间的父子关系、创建条件、深度、属主授权、文件能力根的适用范围、UID/GID 映射及 setgroups 策略。VFS 保留命名空间句柄、配额、密钥和 proc 文件的生命周期。控制文件分别传入打开者和写入者的凭据，重新打开时才更新打开者。

[映射表](../../crates/trames-kernel-files/src/credentials/namespace/map.rs)写入时检查上下两侧的重叠、边界和父表覆盖范围。每个子区间必须完整落在同一个父区间中，随后转换为全局 ID。嵌套 32 层后，单个 ID 的正反向转换仍只查询当前表。读取 proc 时再按观察者的命名空间转换。挂载截取当时的映射副本，包括空表。

## 竞争和内存所有权

原来 `gid_map` 和 `setgroups` 共用 Hosted 互斥锁，锁内还会解析、分配并遍历父表。现在任务先在本地准备完整映射，最后通过[一个原子指针](../../crates/trames-kernel-files/src/credentials/namespace/slot.rs)一起发布映射和补充组策略。UID 与 GID 使用独立的槽。

| 先发生的操作 | 后续行为 |
|---|---|
| 未发布 GID 表时成功写入 deny | 禁用不可撤回。满足单 ID 自身映射条件的非特权任务可以提交，特权任务也必须保留禁用状态 |
| 特权任务先发布允许补充组的 GID 表 | 后续 deny 及任何第二次映射写入均返回 EPERM |
| 两个任务竞争首次映射 | 只有一个候选表能生效。失败方收回私有分配，读者不能看到半张表 |
| 解析、父区间或授权失败 | 不占用写入机会，不改变既有策略 |

空槽用空指针表示，禁用且尚无映射时指向只读静态标记。最终记录通过 release 发布，读者通过 acquire 获得不可变引用。记录直到槽独占析构时才释放。特权提交遇到先到的 deny 时最多再尝试一次，无需自旋等待。这里没有宿主线程唤醒、额外服务线程或全体暂停。其余 Hosted 资源仍有各自的同步机制。

## 原生对照

在 Linux ARM64 7.0.0-44-generic 测试虚拟机以 root 运行 [linux-userns.py](../../tests/abi/linux-userns.py)。每组都在新子进程自己的命名空间内测试。父进程通过子进程的 proc 文件操作，最后一组由子进程自行操作。

用同一批输入对照 `3d7565c9` 和 `1c236e92` 的 Hosted VFS。经打开、写入、定位和读回，比较每次写入结果和最后一个文件的内容。脚本默认只打印前 18 个字段，复核时展开了全部字段并读取子进程最终状态。文本比较忽略列间填充。36 组中，旧版有 9 组差异，新版全部一致。

| 差异 | 组数 | 已验证的 Linux 行为 |
|---|---:|---|
| 十进制字段有前导加号 | 3 | 三个字段都拒绝，返回 EINVAL |
| 字段超过 32 位 | 4 | 取低 32 位再检查区间和权限。截断后为 0 的父 UID 仍须通过映射根的权限检查 |
| 逆序提交 6 段和 340 段 | 2 | 按本地 ID 排序读回。最多 5 段保留提交顺序，第 341 段使整次写入失败 |

[通用模块回归](../../crates/trames-kernel-files/tests/user_namespace.rs)重放字段、范围和策略序列，另外检查 32 层边界、缺失区间、逆向查找、打开者与写入者分别降权、截断后根映射的授权。可运行 `cargo test --locked -p trames-kernel-files --test user_namespace`，无需 root。

[Hosted 回归](../../crates/trames-vfs/src/user_namespace.rs)让两个不同的 GID 映射和一次 deny 同时竞争。额外在 macOS 正常调度、Linux 绑定单个虚拟 CPU 的条件下，各运行 64 次，每次 32 轮。两端各 2,048 轮通过。测试核对返回值、最终映射和补充组权限，不限定获胜次序。另测跨父区间拒绝、失败重试、旧挂载不变及三个观察者的读回结果。

## 验证

| ARM64 宿主 | 通用文件模块及凭据 | VFS 默认 | VFS amd64 + HostFS 定向 | trames-linux 默认定向 | trames-linux amd64 定向 | Session 去重后 |
|---|---:|---:|---:|---:|---:|---:|
| Linux | 47 | 1,320 | 600 | 44 | 44 | 30 |
| macOS | 47 | 1,320 | 590 | 44 | 44 | 30 |

两端通用模块、两组系统调用和会话的通过名单一致。默认 VFS 各忽略两个 iOS 数据生成器，另有一项平台专用测试不同。HostFS 定向测试共用 587 项，Linux 另有 13 项，macOS 另有 3 项。

格式、执行依赖边界及通用文件模块、VFS、trames-linux 和 Session 的 Clippy 检查通过。通用内核在 `aarch64-unknown-none-softfloat` 和 `x86_64-unknown-none` 通过无标准库构建。iOS ARM64 编译、Android ARM64 解释器与 JIT 编译及特性选择检查通过。表中 amd64 指用户 ABI。本批未运行硬件 Guest，也没有测量 Windows、WHPX 或 Firefox 性能。

下一步处理命名空间创建额度和祖先计费。当前 Hosted 的 `UserNamespaceLimits` 仍用互斥锁保护各 UID 的使用量。需要验证并发创建不能超额、祖先额度不足时撤回已记账的层级、降低上限不撤销现有句柄，以及最后一个引用释放后归还额度。
