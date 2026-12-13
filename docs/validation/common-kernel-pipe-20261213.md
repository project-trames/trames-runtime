# 管道与 FIFO

[通用内核计划](../roadmap/trames-kernel-tramix-20261213.md#7-外部资源) · 代码 `ec0115a7`

文件内核的 PipeData 管理字节、端点计数、命名 FIFO 对端代际、读写就绪、挂断、容量调整和传输预留。VFS 继续拥有原始打开文件描述、每管道互斥锁和解锁后的通知。poll、epoll 和 io_uring 复用移入内核的同一套掩码和边沿判断。只在扩容超过普通限额时查询权限。

读预留隔离原前缀，其他写入仍可追加。写预留计入容量和缩容检查，成功时将预留转入已写字节，取消或失败由原租约归还。长度超过授权的完成返回 EIO，不挤占另一份预留。页传输仍要求整页空间，VFS 编译时核对模型和运行时页大小。

## 行为

Linux ARM64 的非阻塞匿名管道关闭读端后，忽略 SIGPIPE 并依次写入零字节和一个字节，分别得到 0 和 EPIPE。在基线 `713ed043` 加入新测试，两端 VFS 的零字节写均提前得到 EPIPE。已调整检查顺序，空写不改变状态。VFS 和直接描述符测试均通过。此结果仅覆盖文件对象层，未证明旧产品的所有系统调用入口都能触发。

单测覆盖短暂对端打开又关闭、挂断时仍有数据、原子短写、读写预留与取消、拒绝超额提交。独立内核事务新增 FIFO、写预留、短提交、关闭和读完数据后 EOF。Linux ARM64 原生及 x86-64 用户态 QEMU 均正常退出。最终 ELF 分别检查 11,098 和 14,011 条指令。

```sh
cargo test --offline --locked -p trames-kernel-files --lib -- pipe:: poll_mask::
cargo test --offline --locked -p trames-vfs --lib -- pipe fifo splice stream_transfer:: tee_ relay_ epoll::
python3 scripts/check-execution-boundaries.py --freestanding --instructions
```

macOS 和 Linux ARM64 各通过管道内核 3 项、VFS 53 项、解释器集成 31 项。按名称核对。格式、边界、受影响库 Clippy、iOS ARM64、Android ARM64 两种配置及特性检查通过。仍有宿主原生中继在管道锁内读写，后续单独验证解锁、重试和通知。
