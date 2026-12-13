# 控制台输出进度

[通用内核计划](../roadmap/trames-kernel-tramix-20261213.md#7-外部资源) · 代码 `f11bab73`

## 所有权

`ConsoleOutput` 在无标准库文件内核中拥有已取走的主端字节和当前偏移。同步适配器和原 I/O 池共用 advance。计数超出剩余长度时保留进度并返回 EIO。有未写完的数据时禁止重新取数。恢复时消费该对象，只把未确认后缀放回队首。原生工作项成功、出错或被拒绝时均把整份进度交还，适配器无需再次按返回计数推进。

原回调和宿主通知保持在 Hosted 适配器，写入外部设备时不持有终端锁。保留每次工作至多 16 次写入、每次至多 4 KiB 的调度上限。未引入额外线程、队列或宿主同步。不能从设备报错推断未确认的写是否生效，本批没有实现设备故障后的跨 VM 恢复。

## 验证

新用例在首次完整写入 4 KiB 后只接受接下来的两个字节，随后返回 EAGAIN，再拒绝下一次工作。会话恢复只取回最后两个字节，顺序位于较晚的输出之前。另测覆盖超大完成计数、重复填充、读取失败和零进度。macOS 和 Linux ARM64 各通过 12 项终端内核、23 项 VFS、25 项解释器集成测试，按名称核对。

```sh
cargo test --offline --locked -p trames-kernel-files --lib -- terminal:: console::
cargo test --offline --locked -p trames-vfs --lib -- pty:: console::
python3 scripts/check-execution-boundaries.py --freestanding --instructions
```

两端采用优化构建、系统分配器外层计数。关闭输出后处理，先填满 65,536 字节，重置计数，再每次取 4,096 字节并逐块核对内容，连续两轮。比较 `71f4a6be` 的 master_data 与新路径 refill、master_data_into 和 advance。旧路径两轮分配及重分配各 16 次，新路径首轮 1 次，第二轮 0 次。这里只计主端结果缓冲，不含队列预填、宿主请求、唤醒或设备成本。内核单测固定检查 16 次读取共用同一地址。

格式、边界、两种无标准库 ELF 的指令检查、受影响库 Clippy、iOS ARM64、Android ARM64 两种配置及特性检查通过。本批未进行虚拟机启动或应用性能测试。
