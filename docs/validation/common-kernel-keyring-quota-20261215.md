# 通用内核密钥环额度与跨环移动

[通用内核计划](../roadmap/trames-kernel-tramix-20261213.md#guest-内核同步与互斥锁) · 2026-12-15

M6 实现 `40b45379`，接续[会话密钥环](common-kernel-guest-arm-keys-20261215.md)和[按用户管道页额度](common-kernel-pipe-quota-20261215.md)。

## 所有权与额度

移除 Guest 的 256 个存活对象上限。[公共层](../../crates/trames-kernel-files/src/keyrings/quota.rs)在每个实例中按内核 UID 维护对象数和字节数。两者用一个原子操作共同预扣，跨任务的最后引用释放无需再拿图锁。普通新增和更新不再为计算额度扫描所有对象。失效弱引用分批回收，Guest 在内存紧张时额外清理一次。正数序列号到达上界后跳过仍存活的编号再分配。

| /proc/sys/kernel/keys 下的控制项 | 默认值 | 用途 |
| --- | ---: | --- |
| maxkeys | 200 | 普通用户对象数 |
| maxbytes | 20000 | 普通用户字节数 |
| root_maxkeys | 1000000 | 全局 UID 0 对象数 |
| root_maxbytes | 25000000 | 全局 UID 0 字节数 |

四项均支持动态读写，允许取值 1 至 2147483647。参照 [Linux 默认值](https://github.com/torvalds/linux/blob/v7.0/security/keys/key.c#L23-L26)和 [sysctl 约束](https://github.com/torvalds/linux/blob/v7.0/security/keys/sysctl.c#L10-L45)。

- [对象描述及结尾零字节](https://github.com/torvalds/linux/blob/v7.0/security/keys/key.c#L233-L257)和有效载荷计入对象所有者。更新按差额扣除或退还。调低额度后仍允许原大小更新、缩小及清理，增长不足返回 EDQUOT。
- 新链接向父环所有者收取 4 字节，同名替换不重复计费。解除链接、清空和撤销分别释放对应额度。正在跨页复制的读取引用继续保留对象。仅查询长度及短缓冲区读取无需构造完整的成员列表。[Linux 链接预留](https://github.com/torvalds/linux/blob/v7.0/security/keys/keyring.c#L1237-L1245)
- [KEYCTL_MOVE](../../crates/trames-kernel-files/src/keyrings/links.rs)校验密钥的 LINK 权限和两环写权限，支持同环、独占移动和同名替换。先检查源成员与目标额度，再检查循环依赖，失败保留原链接并退还预扣。沿用图修改锁，发布时同时持有两个环的成员守卫。参照 [Linux 系统调用入口](https://github.com/torvalds/linux/blob/v7.0/security/keys/keyctl.c#L559-L590)和[移动过程](https://github.com/torvalds/linux/blob/v7.0/security/keys/keyring.c#L1488-L1531)。

## 验证

1. [密钥探针](../../tests/abi/guest/arm_keys.c)在 ARM64 Linux 私有匿名会话完成 10 项对照，包含跨环替换、独占冲突、环路、无权限和同环操作。另有 3 项原生 sysctl 和压力对照。未写入宿主 sysctl。
2. HVF 与 ARM64 KVM 各通过 51 项密钥场景和 57 项 [sysctl 场景](../../tests/abi/guest/arm_sysctl.c)，覆盖无 SIMD、SIMD、主动破坏 SIMD 寄存器三种镜像。大环同时保留 4097 个成员，检查长度、短缓冲区、完整读回、子进程清空和父进程可见性。Guest 独立配置下精确检查 19 字节额度、失败回滚和跨 UID 链接。
3. Apple、Linux 各通过 VFS 24 项、Linux 默认配置 15 项和 amd64 配置 16 项。会话筛选首次匹配 0 项，随后直接运行两个平台的全部会话测试，各 44 项通过。另有 13 项内核一致性测试通过。Hosted 解释器按 1 核和 4 核各执行 12 项密钥探针。两个平台的 amd64 会话构建检查通过。
4. [Hosted 额度测试](../../crates/trames-vfs/src/keyrings/quota.rs)同时保留 65536 个成员，达到设定的精确额度后拒绝新对象，清空后重新使用额度。Mac 上 32 线程同时申请增加 100 字节，总剩余额度 400 字节，每轮恰好 4 个成功。并发增长、双向链接和移动回滚连续 100 轮通过。
5. 公共文件层测试 112 项通过，Clippy、AArch64 和 amd64 的无标准库构建、静态链接与指令检查、六种 ARM Guest 镜像布局通过。首次并行执行镜像构建与静态链接检查时共用了构建目录，链接失败。分开执行通过。首次把 amd64 依赖和默认会话测试混编导致 ABI 不一致，后续分开验证。

## 边界

本批沿用现有的会话、用户和用户会话环及 keyring、user、logon 类型。失效立即移除链接，Linux 的异步回收时机可能不同。线程环、进程环、外部构造助手、过期回收、通知管道和密钥订阅仍待接入。Guest io_uring 系统调用组尚未开放，本批没有在 WHPX 上测量应用性能。
