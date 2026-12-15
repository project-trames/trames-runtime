# 通用内核 io_uring 注册环与缓冲区克隆

[通用内核计划](../roadmap/trames-kernel-tramix-20261213.md#guest-内核同步与互斥锁) · 2026-12-15

继[提供式缓冲区](common-kernel-uring-buffers-20261215.md)之后，`f5cd9296` 将每任务注册环、选择器和固定缓冲区克隆规则放进 [no_std 公共层](../../crates/trames-kernel-files/src/uring/registered.rs)。Hosted 已接入这组操作，Guest 内核还不能直接执行 425、426、427。

## 注册环的所有权

- 注册与注销（20、21）支持指定槽、自动分配、部分成功和回写失败回滚。普通 fd 关闭或复用后，原打开文件描述由注册槽继续持有。使用注册槽的 enter 和 register 都按当前任务查询。任务退出和 exec 清理其注册表。
- 每个任务有 16 个注册环槽。这个限制来自 [Linux 的任务表](https://github.com/torvalds/linux/blob/v7.0/io_uring/tctx.c#L225-L350)，只约束这个接口。普通 fd、固定文件表和挂载点不受它影响。原生 Linux 实测槽 15 可用，槽 16 和一次注册 17 个返回 EINVAL，满表自动分配返回 EBUSY。空槽返回 EBADF，有效的普通管道 fd 返回 EOPNOTSUPP。另见 [Linux 注册选择器](https://github.com/torvalds/linux/blob/v7.0/io_uring/register.c#L897-L927)。
- HVF 初测发现，回退路径用任务 0 注册，实际任务 1 随后查表得到 EBADF。[会话分派](../../crates/trames-session/src/profile.rs)现在给 ARM64 和 amd64 都传递真实任务编号。注册操作转入原地址空间时保留已接受的输入、文件引用、完成数和回写进度，缺页恢复不重复处理成功项。

## 固定缓冲区克隆

[克隆操作 30](https://github.com/torvalds/linux/blob/v7.0/io_uring/rsrc.c#L1082-L1227)支持普通和注册源环、全表与区间、稀疏空槽、目标替换和同环重叠。检查地址空间和计费账户，保留 16,384 项的固定缓冲区上限。[跨环事务](../../crates/trames-vfs/src/uring/registered.rs)按稳定地址顺序锁住两个环，同环只锁一次。覆盖前保留源范围，目标共享原固定页，不重新锁页或继承源标签。被替换资源的标签按原表释放，旧页引用在解锁后归还。

## 验证

- [ARM64 对照程序](../../tests/abi/guest/arm_uring.c)在原生 Linux 7.0.0-44-generic、Hosted 解释器和 Mac HVF 上返回 0。后两者各测 1、4 核。关闭两个环的普通 fd 后仍可通过注册槽克隆、注销源表并用目标表完成两次固定缓冲区读取。HVF 测试共 5 项通过，其中 4 项为已有执行器回归。
- Apple、Linux 各通过 250 项定向测试，各忽略 3 项。覆盖相反方向各 500 次并发克隆、不同地址空间及账户、按最后引用释放额度、标签通知、缺页恢复、任务隔离、映射撤销后回收。另有 16 项会话测试通过。
- 公共文件层通过 aarch64-unknown-none-softfloat、x86_64-unknown-none 编译检查及 Clippy。Linux 通过 guest-amd64 会话构建检查。

## 剩余范围

还需补齐直接描述符、NO_MMAP 与 REGISTERED_FD_ONLY 建环、SINGLE_ISSUER 等模式和无目标环的注册命令。Guest 侧共享映射、请求执行与等待取消接通后再整组开放系统调用。本批未测 WHPX、Firefox 或桌面性能。
