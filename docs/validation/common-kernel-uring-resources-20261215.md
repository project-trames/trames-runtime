# 通用内核 io_uring 固定资源与释放通知

[通用内核计划](../roadmap/trames-kernel-tramix-20261213.md#guest-内核同步与互斥锁) · 2026-12-15

[上一批公共队列](common-kernel-uring-queues-20261215.md)之后，`75ecd07f` 把固定资源的注册、替换、注销和标签释放迁入 [no_std 资源表](../../crates/trames-kernel-files/src/uring/resources.rs)。[Hosted 适配器](../../crates/trames-linux/src/uring/resources.rs)继续提供用户内存、原始文件描述和固定页。Guest 还没有接入 425–427。

## 资源生命周期

- 旧版文件和缓冲区注册、注销、FILES_UPDATE 与 FILES2、FILES_UPDATE2、BUFFERS2、BUFFERS_UPDATE 共用表实现。空槽不创建资源节点。文件表受 RLIMIT_NOFILE 和 1,048,576 项上限约束，缓冲区表最多 16,384 项，每个有效区间最多 1 GiB。对照 [Linux 7.0 资源表](https://github.com/torvalds/linux/blob/v7.0/io_uring/rsrc.c#L31)及[注册入口](https://github.com/torvalds/linux/blob/v7.0/io_uring/register.c#L692)。
- 初次注册失败时整表撤销，不发出未生效的标签。批量更新遇到用户地址错误或无效资源时保留成功前缀。文件槽先移除原描述，再取得新 fd，所以无效 fd 会清空当前槽。缓冲区新页固定成功后才替换旧页。跳过、空槽和非零标签的约束遵循[更新顺序](https://github.com/torvalds/linux/blob/v7.0/io_uring/rsrc.c#L199)。
- 通过 [IORING_FEAT_RSRC_TAGS](https://github.com/torvalds/linux/blob/v7.0/include/uapi/linux/io_uring.h#L601) 公布能力。注销或替换时，仍在使用的槽位等到最后一项请求完成或取消才投递标签。标签通过原 CQ、溢出队列和 eventfd 路径发布。资源析构在释放环锁之后执行。
- 取消固定缓冲区的 64 MiB 总量常数。创建环时根据 IPC_LOCK 权限选取用户计费账户，同一环境同一 UID 的非豁免环共享原子页计数。非页对齐区间按覆盖的 4 KiB 页计入 RLIMIT_MEMLOCK，最后一个固定引用释放时归还。缺页暂停时保留已取得的原始文件、已读片段和已固定的页。现有固定页提供者仍有后备类型限制，没有新增对任意文件映射或大页合并的支持。

## 验证与发现

1. [AArch64 原始 ABI 程序](../../tests/abi/guest/arm_uring.c)先在 Linux 7.0.0-44-generic 上验证错误顺序、标签和上限。Hosted 首次执行未返回，采样发现重复进入原地址空间的缓冲区注册路径。[调度预检](../../crates/trames-session/src/structural.rs)和[原地址空间执行](../../crates/trames-session/src/process_lifecycle_mapping.rs)之前只识别操作 0、22。现在两处共用 0、15、16、22 的判断。修复后的同一静态 ELF 在原生 Linux 与 Hosted 1、4 CPU 分别返回 0。
2. Apple 和 Linux 各通过 181 项定向测试，分别为 trames-kernel-files 4 项、启用 guest-amd64 的 trames-linux 161 项、trames-vfs 16 项。按 uring 名称和受影响的 poll、IPC 所有权测试筛选，包含名称带 during 的用例，未跑手工订阅计时。覆盖第 1,048,576 个文件槽、两个未完成固定读的正常结束与取消、CQ 溢出、同一用户跨环计费。新增缺页测试首次复用了 setup 返回的参数，保留字段非零触发 EINVAL，清零 32 字节输入后验证暂停时无可见前缀、地址复用后恢复仍取原页。
3. Apple 上 kernel-conformance 通过 16 项。扩展[结构调用测试](../../crates/trames-session/src/process_structural_tests.rs)覆盖单执行槽、4 和 12 CPU、seccomp 和高 32 位非零参数。macOS 产品侧 HVF 原始请求、元数据、事件图和信号回归全部 4 项通过。
4. aarch64-unknown-none-softfloat、x86_64-unknown-none 的公共文件库编译和 Clippy 通过。Linux ARM64 宿主编译 trames-session 的 guest-amd64 配置通过。

## 后续范围

本批覆盖固定文件和缓冲区表。提供式缓冲池、克隆注册缓冲区、直接描述符分配、资源操作执行以及阻塞唤醒仍需继续统一。Guest 需要把环映射、地址空间撤销、原始描述、任务退出与事件投递一起接通后再开放系统调用。没有在 WHPX 或 Firefox 上测量性能变化。
