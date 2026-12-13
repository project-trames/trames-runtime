# 批量消息传输与长度写回

[通用内核计划](../roadmap/trames-kernel-tramix-20261213.md#8-开发顺序) · 代码 `a5936303`

[通用批量进度](../../crates/trames-kernel-net/src/batch.rs)供[普通分派](../../crates/trames-linux/src/network_batch.rs)、[IP](../../crates/trames-linux/src/direct/ip_message.rs) 和 [Unix socket](../../crates/trames-linux/src/direct/local_message/batch.rs) 使用。消息头地址按 64 字节步进，发送批次上限 1024。导入向量时保留请求总长和检查顺序。MSG_WAITFORONE 在收到首条消息后才启用非阻塞读取。

每次传输完成先记录待写长度，包括零长度。msg_len 写回成功才能增加完成计数，短发送计入本批后结束。如有缺页，保留原传输结果，恢复时继续写回。不可恢复的错误优先返回已经发布的消息数。计时来源、报文对象、文件引用和用户内存重放留在调用方。

## 验证

零长度 UDP 发送测试在 msg_len 跨页时让第二页延迟就绪。已写的前两个字节由测试改写。分别完成缺页和撤销映射后，检查返回一条成功记录或 EFAULT，重试均保留改写过的前缀，发送回调只执行一次。该用例使用真实的消息与缺页状态机和可计数的发送回调。

macOS 和 Linux ARM64 各通过通用网络 19 项、默认 ABI 相关系统调用 76 项、guest-amd64 筛选 45 项及解释器集成 9 项。Linux 默认 ABI 的 76 项包括先运行的 75 项和单独追加的零长度回归。两组 ABI 筛选有重叠。amd64 测试在 ARM64 宿主执行 ABI 逻辑，未启动 KVM 或 WHPX。

格式、Clippy、执行边界、两个无标准库目标、iOS ARM64 和 Android ARM64 两种配置与特性检查通过。
