# 终端控制与多行可读字节

[通用内核计划](../roadmap/trames-kernel-tramix-20261213.md#7-外部资源) · 代码 `bfca387d`

## 规范模式

将 `canonical_fionread_counts_complete_lines_across_eof_and_partial_reads` 单独放回基线 `8adce14d`。输入 `a\nbc\npartial` 后两端报告 2，Linux 原生 PTY 报告 5。每次读取至多返回一行，FIONREAD 需要统计全部已经提交的行，未提交的编辑内容不计入。

沿用原输入容量计费，单独维护空 EOF 记录数。计数相减得到可读字节，无需遍历所有行。一个空 EOF 消耗一次读取机会和一份队列容量，贡献零字节。冲刷输入、信号清空、规范和原始模式切换均同步更新。主端仍查询实际输出队列。

## Linux 参考

Linux ARM64 临时 PTY，启用 ICANON，关闭 ECHO，VEOF 为 4，非阻塞读取。固定 Python 随机种子 61213，1,024 组输入，每组 1 至 11 个片段，各含 0 至 26 个字节，取自 `abcd12345` 和退格字符 DEL。每片段末尾随机追加 EOF、换行或回车，最后追加未提交的 `tail`。每组固定读取长度为 1 至 37 中的随机值。每次读取前调用 FIONREAD，直到 EAGAIN，空记录继续读。与优化构建的文件内核逐次比对，共 11,203 次成功读取及 12,227 次计数，差异为零。未覆盖长行溢出和 VTIME。

## 迁移与验证

属性、扩展波特率、窗口快照、控制参数长度和队列清空进入文件内核。查询快照按固定数组保存，直接执行和可恢复路径均在放开终端锁后复制到用户内存。标量仍保持单次写入语义。任务权限、前台组标识翻译和信号投递留在原调用方。兼容的 Vec 返回接口仍可用，内部查询使用固定快照。

```sh
cargo test --offline --locked -p trames-kernel-files --lib -- terminal:: console::
cargo test --offline --locked -p trames-vfs --lib -- pty:: console::
cargo test --offline --locked -p trames-linux --lib -- ioctl_control terminal pty:: tty_ fionread
python3 scripts/check-execution-boundaries.py --freestanding --instructions
```

macOS、Linux ARM64 各通过 15 项终端内核、23 项 VFS、37 项 Linux 控制和 25 项解释器集成测试，按名称核对。格式、边界、两种独立 ELF 指令检查、受影响库 Clippy、iOS ARM64、Android ARM64 两种配置及特性检查通过。未运行 WHPX 或移动端真机验收。
