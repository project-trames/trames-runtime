# 通用内核直接依赖原有内存库

[通用内核计划](../roadmap/trames-kernel-tramix-20261213.md#guest-内核同步与互斥锁) · 2026-12-16

代码提交 `14600ae7`。原 trames-memory 成为 trames-kernel 的普通依赖，关闭默认特性。依赖检查和镜像构建对两个裸目标均要求这份内存库，继续拒绝 std、平台库和额外依赖。完整链接测试不再额外指定内存库。

## 共享范围

- 用户内存界面、输入片段、拷贝错误、clone 和 clone3 参数导入、信号备用栈访问、amd64 arch_prctl 及 rusage 输出直接使用原来的 CpuMemory。errno 使用原 VFS 重导出的同一个 trames-kernel-files 类型。clone3 的结构上限来自内存库页大小。
- rseq 的注册、信号和恢复使用原有 RseqFor 和同一套访问适配器。Hosted 保留原互斥锁，Guest 可指定原有的本地短锁。不得持有注册锁进行用户内存读写。
- 查询的生产任务和子进程数据仍由 Hosted 取样。已持有的快照经 Call::from_snapshot 进入同一复制、取消、缺页和恢复流程。测试使用同一个可注入缺页的内存对象。
- 现有 Guest 仍通过 UserMemory、CloneFor::decode、RseqFor 和 Snapshot 访问其硬件地址空间。这些策略已有共同实现。本批未替换真实 Guest 页表、进程映射或 VFS，不删除仍负责地址翻译、任务安装及调度的适配层。原同步导入的失败规则保持不变，完整出生事务的异步缺页仍需结合执行器验收。

## 验证

- macOS 和 Linux ARM64 各 76 项相关单测通过。另以关闭内核默认特性、启用 guest-amd64 的配置运行 34 项通过。Clippy、项目边界以及 1088 文件的标准库引用审计通过。
- AArch64 和 x86-64 静态程序分别检查 427359 和 448053 条指令，均在 Linux 用户态执行成功。新用例在真实内存对象上检查 clone3 正常与跨页失败、rseq 注册和注销、备用栈及 amd64 TLS。另让健壮链表查询的第二处写入发生等待，改写第一处结果后恢复，确认第一处未重复写入。
- 两种 Guest 镜像均完成链接和指令检查。重新构建的 Debian ARM64 ABI 程序在原生 Linux、本机 HVF 和嵌套 KVM 各通过一次，覆盖信号、文件映射、健壮链表、rseq、clone 与 vfork。amd64 Guest 仅检查镜像，未做 WHPX 性能验收。
