# 命名空间分级计数和动态网络拓扑

[通用内核计划](../roadmap/trames-kernel-tramix-20261213.md#guest-内核同步与互斥锁) · 2026-12-16

## 实现与范围

| 位置 | 改动 |
| --- | --- |
| trames-kernel-files 的 credentials/namespace/quota | 沿用原有创建者账户与逐层回滚。user、mnt、pid、uts、ipc、net、cgroup 各自维护最大值和 UID 账户。祖先层使用相应用户命名空间的原创建者 |
| trames-vfs 的 user_namespace、linux_namespace、pid_namespace、mounts | 创建时申请额度，失败回滚，最后一个引用释放时归还。初始对象不占用户新建数。挂载查询投影不重复计费。保留 PID 层级深度限制 |
| pseudo、credentials、sysctl | 支持 /proc/sys/user 下这七个 max_*_namespaces 文件。沿用打开时的目标和操作时的权限检查。降低额度不撤销已有对象 |
| trames-net 的 netlink、netdev、virtualnet | 移除独立 128 个网络命名空间、256 个网络节点和 256 个设备的限制。socket 持有网络栈时保留计费凭据。自动命名只查本命名空间的设备和保留名称 |

每个资源的首个 UID 使用原子计数器。其他 UID 沿用对象级目录锁，不嵌套获取各层目录锁。释放和并发重用仍按同一账户身份判断。通用代码不引入宿主锁。Hosted 的目录锁仍由原 VFS 适配器提供。

## 验证

Linux ARM64 7.0.0-44 上观察到 threads-max 为 57,086，各类命名空间初始上限为 28,543。Trames 沿用自己的启动任务配置，初始上限为 MAX_TASKS / 2，子用户命名空间沿用原有 i32::MAX。

macOS、Linux ARM64 各通过 5 项通用账户测试、48 项网络测试和 157 项 VFS 相关测试。首次新增控制文件测试缺少 proc 初始化，补上与现有用例相同的进程快照后，定向复查控制文件和跨用户权限。覆盖祖先额度不足、失败回滚、最后名额并发争用、socket 跨 setns 持有、300 个同级 PID 命名空间、300 个 UTS 命名空间，以及同一网络中 270 个隔离环境与 270 个虚拟设备。

ARM64 和 amd64 裸目标检查覆盖 trames-kernel-files。Windows MSVC 检查覆盖网络和 VFS。执行边界检查通过。

仅覆盖已有创建路径。Linux 参考机另有 time 命名空间，当前尚无对应实现。网络地址、路由和 Netlink 队列仍有独立限制，完整 Guest 网络及吞吐尚未验收。
