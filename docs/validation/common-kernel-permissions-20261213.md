# 文件访问权限、POSIX ACL 与创建继承

2026-12-13 · Runtime `98f184f3` · [通用内核 M3](../roadmap/trames-kernel-tramix-20261213.md#8-开发顺序)

## Linux 原生对照

在 Linux ARM64 7.0.0-44-generic 上运行 [ACL 对照脚本](../../tests/abi/linux-posix-acl.py)，检查 15 次 setxattr 的返回值、读取结果以及两种文件创建方式。修改前有五项 [VFS](../../crates/trames-vfs/src/acl/tests.rs) 和 [HostFS](../../crates/trames-vfs/src/hostfs/posix_acl/tests.rs) 回归用例失败，修改后均通过。

| 操作 | 旧行为 | Linux 与修正后的结果 |
|---|---|---|
| 首次写访问 ACL，设置 REPLACE | ENODATA | 成功。已有默认 ACL 也可用 CREATE 更新 |
| 已有 ACL，用 CREATE 写入损坏的字节串 | EEXIST | EINVAL |
| 普通文件用 REPLACE 写非空默认 ACL | ENODATA | EACCES |
| ACL 不存在，REPLACE 写空值 | ENODATA | 成功，保留权限位 |
| Linux HostFS 转换按 UID 降序排列的命名用户 | EINVAL | 保留输入顺序，转换映射后的 ID |

ACL 接受 CREATE、REPLACE 及两者组合，未知标志位仍返回 EINVAL。普通扩展属性保留原有的存在性检查。HostFS 继续拒绝与授权属主映射冲突的 ID。

同一父目录的默认 ACL 按 151、150 的顺序包含两名用户。以模式 0666、umask 0077 创建具名文件和 O_TMPFILE 匿名文件，两者的实际模式均为 0642。fchmod 至 0601 后，访问 ACL 的组掩码从 4 变为 0。两名用户的顺序和原始权限不变，父目录的默认 ACL 逐字节不变。

## 通用内核与适配层

[访问判断](../../crates/trames-kernel-files/src/permission.rs)按挂载点可见的属主和组计算。属主检查直接使用权限位，其他调用者按需读取 ACL，普通权限不足时才检查能力。未映射的属主或组不能通过写检查。普通文件没有任何执行位时，DAC_OVERRIDE 也无法授予执行权限。

[ACL 模块](../../crates/trames-kernel-files/src/acl.rs)区分后端字节解码与写入校验。多个匹配组不能拼接权限，匹配组被拒绝后不能回退到其他用户权限。目录继承原始默认 ACL，访问 ACL 按创建模式裁剪。可完全用模式位表达的访问 ACL 无需额外分配。

[通用测试](../../crates/trames-kernel-files/src/acl/tests.rs)遍历 512 种权限位和 8 种访问请求，并覆盖映射、组匹配、FUSE 回复不完整、SGID 继承和粘滞目录。[系统调用回归](../../crates/trames-linux/src/direct/namespace.rs)在原对象与 worker 路径分别设置、修改并读回 ACL。

通用模块不持有宿主锁或文件句柄。VFS 仍管理 inode、挂载映射、元数据事务及同步。FUSE 的请求等待和缓存、HostFS 的原生文件操作留在适配层。

## 验证

| ARM64 宿主 | 通用文件模块 | VFS 默认 | VFS amd64 + HostFS 定向 | trames-linux 默认定向 | trames-linux amd64 定向 | Session 去重后 |
|---|---:|---:|---:|---:|---:|---:|
| Linux | 31 | 1,311 | 441 | 62 | 64 | 25 |
| macOS | 31 | 1,311 | 431 | 62 | 64 | 25 |

VFS 默认测试各忽略两项 iOS 数据生成器。Linux 多一项原生 FD 回收检查，macOS 多一项时钟事件检查。启用 HostFS 的定向测试有 429 项相同，Linux 另有 10 项 POSIX ACL 和 2 项符号链接扩展属性检查，macOS 另有 2 项原生扩展属性检查。Session 两端名单一致，覆盖凭据刷新、命名空间、打开操作与 seccomp 等。

格式、执行依赖边界和通用文件模块、VFS、trames-linux、Session 的 Clippy 检查通过。无标准库目标 `aarch64-unknown-none-softfloat` 和 `x86_64-unknown-none` 通过库构建。iOS ARM64 编译检查、Android ARM64 的解释器、JIT 编译和特性选择检查通过。amd64 列在 ARM64 宿主验证用户 ABI。此批没有运行硬件 Guest 或测量 WHPX 和 Firefox 的性能。

## 下一批的基线

另对普通文件、FIFO 与目录分别设置 06755 和 06745，再执行 chown，分别保持两个 ID 不变、仅传当前 UID 或仅传当前 GID。Linux 对非目录清除 SUID，设置组执行位时也清除 SGID，目录保留原模式。在此版本的普通存储上，18 项中有 8 项与 Linux 不同。普通文件在两个参数均为 -1 时保留了特权位，FIFO 在三种参数组合下均保留。这些差异留给后续的属主变更与特权撤销迁移。
