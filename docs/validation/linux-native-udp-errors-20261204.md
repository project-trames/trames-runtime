# Linux 原生 UDP 错误队列与 amd64 glibc DNS

2026-12-04，独立 `research/amd64-kvm`，基于 69b4dfcf。

修复文件锁后，真实 Debian apt update 已进入网络访问，但解析失败。PVE 宿主系统
DNS 与镜像自带的 1.1.1.1/1.0.0.1 均可解析；guest getent 原始 syscall trace
显示 IP_RECVERR setsockopt 成功，紧随其后的 UDP connect 返回 -92。根因为共享
native 网络层只允许启用该选项的 UDP 使用内部 DNS，外部目标被显式拒绝。

Linux target 现在调用原生 setsockopt(IP_RECVERR)，并通过 recvmsg(MSG_ERRQUEUE |
MSG_DONTWAIT) 读取真实宿主错误队列。正常数据仍使用原生 UDP 入口；没有重定向
DNS、篡改 resolver、伪造成功或把错误队列当作空队列。内部 DNS 保留实际空 ICMP
队列和原 DNS reply。宿主/guest ancillary 分别序列化，不传入 guest 指针。

新增 Linux-only adapter 使用有界、初始化的 host payload/control/address；仅
在长度验证后解析 native cmsg 与 IPv4 sock_extended_err/offender，交给原共享
ReceivedIp/recvmsg copyout。普通读写不新增锁；IP_RECVERR 的原生 option 与影子
状态更新共用既有对象级 receive-control 锁。target cfg 在编译时隔离 Linux API，
Apple 保留原 DNS-only 行为，无运行时 ISA 或 OS 分派。

范围是 IPv4 UDP 的 Linux ICMP/local error queue；并未开放 IPv6 RECVERR、零拷贝
completion 或 timestamping error sources。ee_data 对这里启用的普通 IPv4 UDP
ICMP/local 来源为零，复用原共享字段；未来开启其他来源必须扩展相应语义。
参考 [Linux v6.14 errqueue UAPI](https://github.com/torvalds/linux/blob/v6.14/include/uapi/linux/errqueue.h)
与 [IPv4 error queue 实现](https://github.com/torvalds/linux/blob/v6.14/net/ipv4/ip_sockglue.c)。

本地 Apple 原两项 DNS/error-option 测试通过（沙箱 EPERM 后有网络权限重跑），
Apple/Linux amd64 严格 clippy、Linux ARM musl check 通过。PVE 上三个 Rust 原生
测试通过：正常回复不被 ERRQUEUE 消费、真实关闭端口的 errno/origin/type/code/
reporter/原始目的地址/短 buffer、connect 后启用、零容量以及内部 DNS 回归。
同 ELF 原生 Linux/KVM 验收及 Debian getent/apt 后续结果见产品配套记录。
