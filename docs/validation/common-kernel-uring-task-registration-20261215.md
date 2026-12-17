# 通用内核 io_uring 任务注册与跨环克隆

[通用内核计划](../roadmap/trames-kernel-tramix-20261213.md#guest-内核同步与互斥锁) · 2026-12-15

实现提交 `854c9e57`。

## 共享协议

- [任务私有环表](../../crates/trames-kernel-files/src/uring/registered.rs)独立于普通文件表。任务按需建立上下文，注册槽保存原始打开文件。即使共享文件表、关闭 fd 或复用编号，任务的注册槽也保持独立。每任务 16 个环索引沿用 Linux 的 IO_RINGFD_REG_MAX，普通 fd 容量仍由文件表及进程限制决定。
- [注册和注销](../../crates/trames-kernel-files/src/uring/control.rs)按记录处理。注册时先取得目标文件，选择索引，再回写用户记录。回写成功后发布当前槽，后续错误返回已完成数量。没有上下文的任务注销有效数量的索引时直接返回 0。参照 Linux [注册与注销](https://github.com/torvalds/linux/blob/v7.0/io_uring/tctx.c#L265-L350)及[目标环解析](https://github.com/torvalds/linux/blob/v7.0/io_uring/register.c#L902-L927)。
- 克隆先检查标志、目的表占用和填充，随后解析源环。两个环校验地址空间与计费账户，共用固定页引用。覆盖时先取得整个源区间的快照，再替换目标、释放旧标签，退出临界区后释放被替换的引用。自克隆只借用一次，允许重叠和空洞。对应 Linux [范围与计费校验](https://github.com/torvalds/linux/blob/v7.0/io_uring/rsrc.c#L1082-L1122)和[查找次序](https://github.com/torvalds/linux/blob/v7.0/io_uring/rsrc.c#L1187-L1223)。
- [资源导入记录](../../crates/trames-kernel-files/src/uring/replay.rs)按观察次序保存已读字节、已绑定文件及完成的页引用。等待后重走结构解码，已完成的部分从记录恢复。相同地址的多次读取各自保留。PROBE 和 PBUF_STATUS 分页输出，已写出的页不再覆盖。大数组频繁等待时仍有重复解码开销，尚无性能数据。

## 部署边界

[Hosted](../../crates/trames-linux/src/direct/uring/registration.rs)保留文件表、图引用、页等待及有序锁。[Guest](https://github.com/project-trames/trames-runtime/blob/829a37fa9dd5ed0467e5d172e63924bed7150bec/guest/common/uring/registration.rs)使用现有的单 vCPU 文件所有者、调度槽和存储等待路径，未新增宿主锁或服务线程。操作保留原目标环和导入进度，等待前释放所有临时借用。成功 exec 和退出均清理任务私有环表和挂起的注册操作。

Guest 取实际 NOFILE 和 MEMLOCK，按创建者的 IPC_LOCK 权限选择是否计费。取消了上一批测试注入的 64 MiB。地址空间标识取自页表的 generation 字段，复用执行槽不会沿用旧地址空间的身份。[分步固定](https://github.com/project-trames/trames-runtime/blob/829a37fa9dd5ed0467e5d172e63924bed7150bec/guest/aarch64/memory/address/pin.rs)保留当前向量已完成的物理页和计费，全部获得后才能发布。

## 验证

- [新增原始 ABI 用例](../../tests/abi/guest/arm_ring_context.h)与现有 arm_uring.c 在 ARM64 Linux 7.0.0-44-generic、Hosted 1 CPU 和 4 CPU 均返回 0。第二条记录跨入只读页时，第一项保留且第二槽可重用。另覆盖子进程隔离及普通 fd 复用后通过注册索引注销自身。
- [通用层测试](../../crates/trames-kernel-files/src/uring/registration_tests.rs)注入跨页等待，验证文件和页引用、已写前缀、未读尾部、无上下文注销、任务号复用和克隆输入。通用文件层 128 项、Clippy、AArch64 和 x86_64 裸目标检查、链接及指令检查通过。
- [Guest EL1 用例](https://github.com/project-trames/trames-runtime/blob/829a37fa9dd5ed0467e5d172e63924bed7150bec/guest/common/uring/fixture.rs)通过正常文件操作驱动注册。覆盖只读尾页、16 槽满、原 fd 关闭后跨环克隆、重叠自克隆、fork 跨地址空间拒绝、分步固定期间重新映射，以及挂起引用释放。HVF 与 KVM 各通过标量、SIMD 及寄存器覆写三种专用镜像。普通镜像每个后端通过 maps 78、memfd 48、asid 15 和 sparse 21 次，六种布局均通过检查。
- macOS、Linux 各通过 421 项定向测试和 44 项完整会话测试，通过 guest-amd64 会话构建检查。定向计数包含两个构建配置的重叠用例，跳过手工计时。另通过 21 项内核一致性测试。

## 仍需完成

Guest 425–427 继续整组关闭。专用镜像在 EL1 驱动注册，跨页等待由通用测试注入。尚未用普通 Guest 应用验证真实冷文件页经外部存储返回的全过程。接下来需要接入请求执行、等待、取消、任务退出及环的最终清理，再整组验证用户入口。未验证多 vCPU Guest、WHPX 或 Firefox 性能。
