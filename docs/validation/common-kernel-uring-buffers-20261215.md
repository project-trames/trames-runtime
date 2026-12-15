# 通用内核 io_uring 提供式缓冲区

[通用内核计划](../roadmap/trames-kernel-tramix-20261213.md#guest-内核同步与互斥锁) · 2026-12-15

## 迁移范围

实现提交 `2d42b110`。M6 的[通用缓冲池](../../crates/trames-kernel-files/src/uring/buffers.rs)接管提供、移除、注册、查询、注销、选择、提交和释放。Hosted 继续使用原环锁和原地址空间的页所有权。公共代码依赖 core 与 alloc，不创建宿主线程或新锁。

- 按 [Linux 7.0 的提供和移除规则](https://github.com/torvalds/linux/blob/v7.0/io_uring/kbuf.c#L450-L559)取消 256 组和全环 65,536 槽的限制。普通缓冲池覆盖全部 16 位组号。每批用一个连续区间保存首地址、起始编号、步长和数量。一个组可保留 65,535 个缓冲区。一次请求 65,536 个可成功加入前 65,535 个，再向已满组追加返回 EOVERFLOW。部分移除保留原始步长，选择长度独立受 MAX_RW_COUNT 限制。
- 支持[注册描述符环](https://github.com/torvalds/linux/blob/v7.0/io_uring/kbuf.c#L577-L697)的用户固定页、内核分配映射和增量模式。每环 1 到 32,768 个条目，数量为二次幂。两种存储与固定缓冲区共用按用户的锁页额度。只锁描述符页，数据页继续按请求访问。仅在读取生产者尾指针时使用对齐的 16 位 acquire 读。
- READ、RECV 共用长度选择。增量模式下，部分消费更新地址和剩余长度，完成项携带 BUF_MORE。全部消费只写零长度并推进队头，保留编号和生产者尾指针。已暂停的请求按组的原始身份提交，注销和同号重建不会改写新环。
- [描述符页面](../../crates/trames-vfs/src/uring/provided.rs)保留原始打开描述和映射。按 [Linux 映射选择规则](https://github.com/torvalds/linux/blob/v7.0/io_uring/memmap.c#L220-L300)先解码偏移再查组，不能将所有 16 位组号都假设为可用 mmap 偏移。私有映射沿用 Runtime 的私有页机制。过短映射返回 EFAULT，超出的虚拟页在访问时触发 SIGBUS。

## 验证

1. [AArch64 原始系统调用程序](../../tests/abi/guest/arm_uring.c)在 Linux 7.0.0-44-generic、Hosted 1 和 4 CPU、Apple HVF 1 和 4 CPU 均返回 0。检查分两次读取 5 字节、队头与标志、重复注册、注销后保留的旧映射、高位偏移、私有写入和跨组容量。另用 Linux 子进程确认超长映射的尾页实际收到 SIGBUS。HVF 使用临时测试入口，原有四项硬件回归一并通过。
2. Apple、Linux 各通过 246 项定向测试。按 uring、publication、pinned 以及相关所有权和 poll 测试筛选，包含名称中有 during 的用例，跳过三项手动计时。覆盖全部 65,536 个组号同时建立满组、跨批移除、16 位队头回绕、等待和注销并发、跨环锁页额度及原内存页保留。满组测试只创建区间元数据，没有分配对应的数据页。
3. Apple 的 kernel-conformance 通过 16 项。公共文件库通过 Clippy 和 aarch64-unknown-none-softfloat、x86_64-unknown-none 编译。Linux ARM64 构建检查启用 guest-amd64。内存库交叉构建 x86_64 Linux 与 Windows MSVC 通过。

## 执行器与原始内存视图的差异

第一版私有映射测试直接调用原地址空间的读写，通过后扩展到同一个静态 ELF。Hosted 与 HVF 都返回 179，对应共享别名写入后首次读取私有映射仍得到旧值。并行视图在创建时提前复制了尚未访问的可写私有描述符页。现在[共享匿名页与描述符页](../../crates/trames-memory/src/backing.rs)共用保留原始页的 PageSource，执行器首次访问时才取字节。[回归测试](../../crates/trames-linux/src/uring/resource_tests.rs)也改为在并行视图内写共享页、首次读取私有页、写私有页，并在合并后复核双方的字节。

私有可写映射沿用现有并行执行器在首次访问时取副本的策略。首次读取之后、私有写入之前，其他别名再次写入时的可见性仍受该策略限制。生产者发布描述符使用 MAP_SHARED。

## 后续范围

Guest 仍未开放 425、426、427。下一步统一直接描述符、克隆注册资源、操作执行和等待唤醒，再将入口、地址空间和退出清理整组接通。沿用 Trames 的地址空间归属检查、异常生产者尾指针检查及已有固定页后备限制。本批未测试 WHPX 或 Firefox 性能。
