# 套接字生命周期与命名空间监听规则

[通用内核计划](../roadmap/trames-kernel-tramix-20261213.md#guest-内核同步与互斥锁) · 2026-12-16

## 迁移范围

实现提交 `6b6de7c2`。

| 原始路径 | 共享规则 | 适配和删除 |
| --- | --- | --- |
| trames-vfs 的 DescriptorFactory、trames-net 的 Socket 与 native、virtualnet、netlink | socket 和 accept 在产生副作用前预留进程描述符。trames-kernel-net 按原始对象寿命计数，最后一个引用释放时归还 | 删除普通网络的 64 和 1048576 两个额外套接字上限及相应常量。显式网关资源预算和真实宿主资源失败仍保留 |
| trames-kernel-net 的 IpSettings | 命名空间默认 somaxconn 为 4096，按无符号请求截断，允许零。每次 listen 采样一次 | VFS 的 Unix、原生和虚拟网络使用同一规则。ARM64 临时入口去掉独立的固定值，连接到同一设置。临时 Guest 只有实例级设置，待接入完整 VFS 命名空间后删除适配 |
| trames-net 的 virtualnet 和 trames-vfs 的 ipc | 重复 listen 保留已排队连接，降低容量只收回空闲监听槽，提升后按流量扩容 | 真实宿主 TCP 最终还受该宿主内核限制。虚拟 TCP 仍沿用原有按地址组织监听槽的实现 |

## 验证

- macOS 和 Linux ARM64 分别通过 19 项相关测试。包括父子进程独立描述符额度、dup 和 close-on-exec、accept 失败保留连接、跨线程最后一次释放、混合网络和 1025 个虚拟套接字，以及控制文件跨网络命名空间和 TCP 队列扩缩。macOS 首轮禁止回环端口，放行后仅补跑受影响和未执行的用例。
- 本机 Linux 原生对照读取 somaxconn 为 4096。独立进程设置 83 和 4 的描述符限制，分别可再开 80 和 1 个 UDP 套接字。Unix 流套接字队列由 0 提高到 512 再降回 0，两条连接仍能接收。
- ARM64 无向量 Guest 镜像检查 347011 条指令。使用相同镜像在 HVF 与 KVM 运行新增的 stream-backlog，覆盖非法写入、读取、等到下次 listen 才生效和缩容保留连接。两个后端均通过。
- 网络库 Clippy 和通用源码审计通过。未执行无关应用或全量回归，暂无吞吐和长尾数据。
