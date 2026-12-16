# 共用随机源与跨页随机数输出

[通用内核计划](../roadmap/trames-kernel-tramix-20261213.md#guest-内核同步与互斥锁) · 2026-12-16

## 迁移

| 范围 | 共用实现 | 部署差异 |
| --- | --- | --- |
| 虚拟网卡、临时端口、ELF、vDSO、随机设备、解释器随机指令 | trames-shared 的 entropy::fill | Hosted 使用已有 getrandom 依赖。ARM 动态镜像复用每虚拟机的随机页与原有补充输入处理 |
| /proc 随机 UUID | trames-shared 的 entropy::uuid | boot_id 仍按原生命周期缓存 |
| getrandom | trames-kernel 的 entropy::Request | Hosted 使用调用者的用户内存视图。ARM 的传输回调从现有随机页直接写入用户内存 |

删除常驻 ARM 独立标志判断和传输循环、VFS 独立 UUID 格式化及 Hosted 一次性大缓冲。请求按 Linux MAX_RW_COUNT 截断。永久故障返回已写前缀，首片错误保留错误码。异步等待时沿用 FileCopyout 的取消和唤醒协议，保留未写片段，避免重放已写前缀。Hosted 每次最多请求一页临时空间。两种 ABI 的用户指针检查继续由对应内存视图负责。

## 验证

- macOS 和 Linux ARM64 各通过 10 项定向测试。地址范围处理调整后各通过 7 项相关检查，包括 amd64 高地址、ELF、跨页等待与取消、超 1 MiB 以及极大请求。两个集合有重叠。
- 原生 Linux 通过 9 组，ARM HVF 和 KVM 分别通过 17 组随机设备及存储场景。新增 1 MiB 加 37 字节非对齐请求、极大长度接缺页、无效地址零长度和标志宽度。原生 ARM 碰到缺页时可能停在最后一个机器字前，测试核对合法短读范围。
- Windows MSVC 的 Linux、网络和解释器交叉检查，x86_64 裸目标内核检查，ARM64 镜像编译及执行边界检查通过。

## 边界

ARM 的随机页仍限原有单 CPU 动态启动配置。amd64 仅验证编译，尚未接入等价的常驻随机页提供者。完整网络裸目标仍无法编译，剩余诊断主要涉及宿主端点和同步。未测吞吐或浏览器。
