# 通用内核 Guest io_uring 套接字与消息收发

[通用内核计划](../roadmap/trames-kernel-tramix-20261213.md#guest-内核同步与互斥锁) · 2026-12-16

实现提交 `40875477`，延续[文件完成与唤醒](common-kernel-uring-file-wake-20261215.md)。

## 实现

- Hosted 和 Guest 共享[套接字 SQE 参数与地址导入](../../crates/trames-kernel-files/src/uring/socket.rs)。BIND、LISTEN、CONNECT、ACCEPT、SEND、RECV、SHUTDOWN 使用内核内部调用编号。地址跨页时保留已复制的前缀。
- Guest 的 [Unix 域、回环 TCP、Netlink 与消息处理](../../guest/common/unix/mod.rs)从 AArch64 目录移入通用层。普通系统调用和 [ring 连接操作](https://github.com/project-trames/trames-runtime/blob/829a37fa9dd5ed0467e5d172e63924bed7150bec/guest/common/uring/socket.rs)共用端点和监听队列。连接遇到积压时等待监听者。路径绑定跨存储回包只提交一次。接收连接后保留端点、普通描述符预留和地址长度读取进度。直接安装到已注册的文件表无需占用临时普通 fd。
- [收发请求](https://github.com/project-trames/trames-runtime/blob/829a37fa9dd5ed0467e5d172e63924bed7150bec/guest/common/uring/bytes.rs)保留消息游标和已选缓冲区，使 WAITALL 在短读后可以继续。取消释放选择。原生 Linux 观察到零长度 Unix 数据报让本次多次接收结束，完成记录没有 MORE 和 BUFFER 标志。单次接收也不消耗缓冲区。两种情况都通过后续数据核对了缓冲区编号。
- [Hosted TCP 后端](../../crates/trames-net/src/native.rs)原先在读取前就对 WAITALL 返回 EOPNOTSUPP。宿主描述符保持非阻塞，由通用消息进度累计读取。短窥读避免反复等待同一批可读字节。补测分两次到达、半关闭前尾部数据、EOF 与不支持的错误队列。

## 验证

- ARM64 Linux 7.0.0-44-generic 原生运行[原始 SQE 程序](../../tests/abi/guest/arm_uring.c)通过。macOS Hosted 开启回环网络后单核和四核通过，另各重复 10 轮。覆盖[固定文件和直接接收](../../tests/abi/guest/arm_ring_direct.h)、描述符额度、地址截断、TCP 连接与半关闭，以及[多次接收、取消和空数据报](../../tests/abi/guest/arm_ring_socket.h)。
- ARM64 HVF 和 KVM 各完成 27 次[专用镜像启动](../../tests/abi/guest/arm_ring_pages.py)。标量、SIMD、寄存器覆写三种配置都通过积压队列、跨进程分段收发、延迟接收和冷页恢复。驻留、写入、管道、重读、创建、重新打开、地址准备、套接字操作和重启核对九阶段的存储交接依次为 0、9、3、3、9、5、5、6、5 次。重启后核对路径绑定仍在，旧监听者不再存在。
- 普通镜像在两个后端各通过 Unix 域 84 次、TCP 42 次、路由 21 次启动。六种普通镜像布局、三种专用镜像及 AArch64、x86_64 裸目标编译和链接检查通过。
- 通用文件层 143 项测试和 Clippy 通过。macOS 和 Linux 定向测试分别通过 928 和 929 项，包含两种配置的重叠用例，各跳过两次手工计时。两端各通过 44 项会话测试和 guest-amd64 会话构建。另通过 59 项内核一致性测试。

## 范围

普通 Guest 镜像仍整组关闭 425–427，仅专用镜像启用。当前通用探测表中的操作已有 Guest 适配，不代表覆盖 Linux 全部操作或标志。环自身的空路径属性、跨环引用、提交者离开后的后台推进和完整 enter 参数仍需处理。Guest 验证为单 vCPU，未测 WHPX、Firefox 或桌面性能。
