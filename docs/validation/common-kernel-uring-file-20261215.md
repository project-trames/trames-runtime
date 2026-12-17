# 通用内核 io_uring 同步、空间分配和截断

[通用内核计划](../roadmap/trames-kernel-tramix-20261213.md#guest-内核同步与互斥锁) · 2026-12-15

实现提交 `cab143da`。

## 文件控制的共享边界

- [通用文件操作](../../crates/trames-kernel-files/src/io.rs)把普通 ftruncate、fallocate、fsync、fdatasync、sync_file_range 和 [SQE 参数](../../crates/trames-kernel-files/src/uring/request.rs)归一成四类命令。保留 64 位文件长度、偏移和分配长度。普通系统调用的模式和标志按 32 位读取。Hosted 的原始执行者、单进程执行路径和 Guest 使用相同的 SQE 解码。注册探测表增加 SYNC_FILE_RANGE。
- 对照 Linux 7.0 的[同步及分配准备](https://github.com/torvalds/linux/blob/v7.0/io_uring/sync.c#L23-L91)与[截断准备](https://github.com/torvalds/linux/blob/v7.0/io_uring/truncate.c#L21-L32)，在文件查找前拒绝不适用的字段、非法 FSYNC 标志和负同步偏移。文件类型、范围、写权限、封印和配额由对应文件操作检查。普通 VFS、映射写回和 FUSE 共用范围参数检查。
- [Guest 文件元数据](../../guest/common/metadata.rs)移入 guest/common。普通调用和 [ring 执行](https://github.com/project-trames/trames-runtime/blob/829a37fa9dd5ed0467e5d172e63924bed7150bec/guest/common/uring/execution.rs)复用打开文件、挂载视图、文件大小、共享映射和文件通知逻辑。存储响应在提交者恢复时作为该请求的终态处理，避免把已经执行的变更重发。等待其他请求归还存储槽时保留原始描述。
- AArch64 Guest 接入普通系统调用 84。当前 Guest 的 RAM 文件直接共享驻留数据，外部存储采用写穿方式，不支持可写共享存储映射。范围同步的等待位可等待已有外部写操作，写回位无需额外提交元数据刷新。若未来增加可写共享存储映射，须接入按范围写回和错误收集。

## 对照与回归

- [同一组原始请求](../../tests/abi/guest/arm_ring_file.h)在 ARM64 Linux 7.0.0-44-generic、Hosted 1 核与 4 核、HVF 和 KVM 专用镜像上均通过。核对八种范围同步标志组合、溢出和保留字段、普通分配及 KEEP_SIZE、位置保持、截断后重新增长的零填充、封印、管道错误和关闭原 fd 后的固定文件操作。
- [存储程序](../../tests/abi/guest/arm_ring_pages.c)链接向量写、保留大小分配、扩展分配、截断、范围同步、数据同步和 NOP。第二批跨越 SQ 末尾，外部配额拒绝后返回 ENOSPC，软链接截断返回 ECANCELED。重启后逐字节核对 12,345 字节的原始内容。写入阶段共 9 次存储交接，冷读 3 次，交接和完成计数相等。HVF 与 KVM 各验证标量、SIMD、寄存器覆写三种镜像。
- 通用文件层 137 项和 Clippy 通过，AArch64 与 x86_64 裸目标编译、链接和指令检查通过。macOS 和 Linux 各通过定向测试 564 项及会话测试 44 项，定向计数包含两种配置的重叠测试，跳过手工计时。两端 guest-amd64 会话构建及 21 项内核一致性测试通过。
- 六种普通镜像布局通过。HVF 与 KVM 各通过 450 次普通镜像回归，包括文件分配与同步 24、inotify 63、tmpfs 180、配额 21、映射 78、memfd 48、地址空间 15、稀疏内存 21 次。

## 仍待完成

FSYNC 的合法子范围目前通过刷新整个文件满足。Guest 文件分配沿用普通文件层支持的模式 0 和 KEEP_SIZE，其他模式返回 EOPNOTSUPP。上述验证没有覆盖物理设备断电后的持久性。普通镜像仍关闭 425–427。直接描述符更新与安装、路径和套接字操作、跨环引用、后台进度和完整用户参数仍需继续接入。
