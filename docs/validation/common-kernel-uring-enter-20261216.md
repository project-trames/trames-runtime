# 通用内核 io_uring_enter 参数、计时与信号恢复

[通用内核计划](../roadmap/trames-kernel-tramix-20261213.md#guest-内核同步与互斥锁) · 2026-12-16

实现提交 `a3a7d47a`，接续[套接字与消息收发](common-kernel-uring-sockets-20261216.md)。

## 调用与等待

- Hosted 和 Guest 统一使用[通用输入与计时逻辑](../../crates/trames-kernel-files/src/uring/enter.rs)。先校验标志和环引用，提交不足或未请求 GETEVENTS 时忽略等待参数。已有正提交数时保留该返回值。扩展头、时间值和掩码各自保留跨页进度。
- ARM64 Linux 7.0.0-44-generic 上分别改变最小完成数、队列内容、超时地址和掩码长度。就算最小完成数是零或队列里已有足够的完成项，不可读的扩展时间值仍然返回 EFAULT。只有在确实要等待时才读取掩码。原 Hosted 测试误认为两者均可跳过，已按实测更正。普通提交接受标志 64，未知标志回归改用 256。
- [Guest 入口](https://github.com/project-trames/trames-runtime/blob/829a37fa9dd5ed0467e5d172e63924bed7150bec/guest/common/uring/input.rs)使用普通描述符或任务注册的环，处理相对与绝对时间、最短等待、传统及扩展掩码。setup 的参数也可以跨冷页。等待恢复保留已提交请求和第一次进入等待的时间。原先仅允许驻留参数与基础 enter 的入口已从测试夹具移出。
- [poll 与临时信号掩码](../../guest/common/poll.rs)移入 Guest 通用目录。若信号中断等待，即使返回正提交数也由信号帧恢复原掩码。两种硬件后端都复现过立即返回时未调用信号处理函数，已在 [AArch64 返回用户态前](../../guest/aarch64/main.rs)补上投递检查。

## 验证

- 同一份[原始系统调用程序](../../tests/abi/guest/arm_ring_enter.h)通过原生 ARM64 Linux、macOS Hosted 单核和四核，以及 HVF、KVM 的专用镜像。覆盖错误顺序、短提交、就绪队列、两阶段计时、关闭原 fd 后按注册索引等待、信号中断及处理函数返回后的掩码。
- HVF 和 KVM 各完成 33 次[专用镜像启动](../../tests/abi/guest/arm_ring_pages.py)。标量、SIMD、寄存器覆写三种配置均通过 11 个阶段。新增[跨存储块测试](../../tests/abi/guest/arm_ring_pages.c)将 setup 参数、扩展头、时间值和掩码分别放在不同的 8 KiB 边界。写入阶段 10 次存储交接，重启后 1 次查找、8 次读取，提交和完成游标只各前进一步。
- 普通镜像两个后端各运行 [arm_cache](../../tests/abi/guest/arm_cache.py) 的 D0123456789+- 事件组 39 次启动，覆盖 ppoll、pselect、信号、描述符替换及失败回包。六种普通镜像布局、三种专用镜像、AArch64 与 x86_64 裸目标构建及链接检查通过。
- 通用文件层 145 项和 Clippy 通过。macOS、Linux 定向测试分别通过 938、939 项，含配置重叠，各跳过两次手工计时。两端各通过 44 项会话测试和 guest-amd64 会话构建。另通过 64 项内核一致性测试。

## 边界

普通 Guest 仍整组关闭 425–427。注册环描述符可用，注册等待参数内存区尚未实现。EXT_ARG_REG 组合按没有注册区的 Linux 行为分别对错误长度返回 EINVAL、对 64 字节请求返回 EFAULT。NO_IOWAIT 接受为调度提示，未实现 Linux 的 iowait 统计。环自身的空路径属性、跨环引用与提交者离开后的后台推进仍待处理。Guest 为单 vCPU 验证，未测 WHPX 和桌面性能。
