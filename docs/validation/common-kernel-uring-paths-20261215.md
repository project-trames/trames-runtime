# 通用内核 openat2 与 Guest io_uring 路径操作

[通用内核计划](../roadmap/trames-kernel-tramix-20261213.md#guest-内核同步与互斥锁) · 2026-12-15

实现提交 `e4c0d73c`，延续[直接描述符与管道](common-kernel-uring-guest-direct-20261215.md)。

## 路径与等待

- Hosted 与 Guest 共用 [open_how 解码](../../crates/trames-kernel-files/src/open.rs)和 [SQE 路径参数](../../crates/trames-kernel-files/src/uring/request.rs)。检查结构长度、尾部扩展和高位标志。Guest 接入普通 openat2，打开、文件句柄打开和属性编码移入 [opening](../../guest/common/opening.rs) 与 [attributes](../../guest/common/attributes.rs)。
- [路径遍历](../../guest/common/root.rs)处理 BENEATH、IN_ROOT、NO_XDEV、NO_MAGICLINKS、NO_SYMLINKS 和 CACHED。跨挂载检查区分同设备上的绑定挂载。CACHED 遇到需要外部存储查询的分量时取消查询并返回 EAGAIN。这里依据 Guest 驻留状态判断，尚未模拟 Linux dcache 和 RCU 的全部重试条件。
- [Guest 请求](https://github.com/project-trames/trames-runtime/blob/829a37fa9dd5ed0467e5d172e63924bed7150bec/guest/common/uring/paths.rs)接入 OPENAT、OPENAT2、STATX。保留目录引用、已读路径和参数，跨用户页、冷存储与 FIFO 等待恢复。固定槽直接安装，不临时消耗普通 fd。目录 fd 被替换、参数被覆盖后仍使用已取得的引用与副本。测试同时覆盖普通 fd 预留、创建、直接写入、重启截断、FIFO 同批读写和打开后导出再关闭。

## 验证

- ARM64 Linux 原生对照、Hosted 单核和四核均完成过整套原始 SQE 测试。四核重复运行另有下述问题。独立直接描述符与路径程序在本版四核连续 200 次通过。
- HVF 与 KVM 各完成 609 次普通镜像启动，覆盖路径、statx、FIFO、文件句柄、inotify、挂载和 tmpfs。各另完成 18 次[专用镜像启动](../../tests/abi/guest/arm_ring_pages.py)。标量、SIMD 和寄存器覆写三种配置下，驻留、写入、管道、重读、创建、重新打开六阶段的存储交接分别为 0、9、3、3、9、5 次。
- 通用文件层 141 项和 Clippy 通过。macOS、Linux 各通过 664 项定向测试和 44 项会话测试，定向计数有配置重叠，各跳过两次手工计时。两端 guest-amd64 会话构建、21 项内核一致性测试、六种普通镜像布局和 AArch64、x86_64 裸目标编译及链接检查通过。

## 复现中的 Hosted 四核问题

用相同测试 ELF 并发对照两版各 100 轮，上一版 4 轮、本版 1 轮返回 `Deadlock`。加阶段标记后两组各 200 轮共复现 8 次，均在首个 [ring_file](../../tests/abi/guest/arm_ring_file.h) 阶段，尚未执行路径操作。单独运行该阶段并标记每次提交，400 轮中出现 4 次，均在 FSYNC 提交标记后，其中两次使用固定文件。样本用于定位，不能据此比较两版出错概率。尚需核对异步完成与空闲判定的时序。

普通 Guest 镜像仍整组关闭 425–427。环自身的空路径属性查询、连接与消息收发、跨环引用、后台进度和完整 enter 参数仍待接入。本批没有测量 WHPX 或桌面应用性能。
