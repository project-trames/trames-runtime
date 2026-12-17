# 原 Session 启动 Debian systemd 与系统总线

[通用内核计划](../roadmap/hosted-kernel-nostd-20261216.md) · 第 394 批 · 2026-12-17 · 代码提交 `23dfd2e5`

## 代码与排错

- [启动记录](../../guest/common/launch.rs)在版本 2 显式选择 init 策略。继续识别原 ELF、归档和磁盘重开格式。启动时直接编译[原发行版策略](../../crates/trames-distro/src/systemd.rs)，复用机器标识、容器挂载、设备和通知凭据校验。Guest [执行器适配](../../guest/common/init.rs)持有端点和订阅，先订阅再处理，退出时最后排空一次。无交互终端时由原 PTY 对接捕获流。监控器拒绝预填的就绪状态。
- HVF 初次启动停在 PID 1 从动态库冷页读取 `/proc/self/status` 路径的位置。文件输入保留订阅后可释放 `PageFault`，内存请求索引又只保留弱引用，原请求可能在处理之前消失。[公共缺页等待](../../crates/trames-memory/src/page_fault.rs)将按需载入和栈扩展请求的寿命绑定到订阅。最后一个等待者取消后仍可回收。没有给文件操作增加重试循环，也没有为 systemd 预读映射。
- 此后服务管理走到 `daemon-reload`，PID 1 报告 `/run/systemd` 可用 0 B，拒绝重载。原容器启动挂载显式指定 `size=0,nr_inodes=0`，无限额 tmpfs 的统计块数为零。现在为启动挂载提供 RAM 容量，使用原 tmpfs 的默认块和 inode 规则。用户显式指定无限额的语义未变。Hosted 入口按内存 VFS 的物理容量初始化，Guest 按启动内存池容量初始化。
- 四核 HVF 在同时启动多个服务时，两次在 `FileMapping::watch_instruction_epoch` 因 `Busy` 崩溃，分别发生在启动核和副核。现有[映射资源](../../crates/trames-vfs/src/mapped.rs)的变更历史、代码观察者和弱页索引改用原 `MetadataCell`。映射、回写和截断失效前先固定相关页，再释放索引保护。原有文件数据准入、页内字节和写回等待保持独立。八线程测试从两个执行域反复登记别名，检查每次变更只递增每个仍存活的计数器一次。

- 随后的实时终端测试在第三个副核读取卷路径索引时触发 `FsHandle::borrow` 竞争。卷索引、路径查询和 proc 快照现在复用同一类逐对象元数据锁。文件数据本身、命名空间变更准入和磁盘传输未改成全局锁。
- 第一次到达关机时，临时挂载 `/run/console` 仍在。PID 1 为它创建额外的卸载任务，精简镜像没有 umount，任务以 203/EXEC 失败。现在绑定最终的 `/dev/console` 后立即卸载并删除过渡别名，测试拒绝遗留挂载和失败的卸载任务。
- 生产发行版标明 `container=trames`。本次 systemd-shutdown 在容器模式发出 SIGTERM、SIGKILL、资源分离和关机通知。原 Session 负责最终同步，关机后在新 VM 中重开磁盘验证。原独立启动用例仍要求系统级两次同步与 /tmp 卸载，容器用例单独要求 `EXIT_STATUS=0` 与 `X_SYSTEMD_SHUTDOWN=poweroff`。

## 验证方法

[双架构验收](../../tests/abi/guest/session_systemd.py)复用[原 Debian 服务脚本](../../tests/abi/guest/arm_systemd.py)和 [sd-bus 观察进程](../../tests/abi/guest/arm_observer.c)。镜像只装 Debian 13 的相关真实程序、依赖、关机单元和测试服务。测试使用四个 vCPU、1 GiB RAM、独立临时磁盘。第二次启动不带根文件归档，读取实际保存的操作序列、任务编号、属性变更和重载记录，与 PID 1 日志对照。

从 Runtime 根目录执行。内核按 `arm_session.py` 构建，amd64 增加 `--amd64`。观察进程由对应目标的 Clang 编译为 PIE，链接同一根目录的 libsystemd 和 libc。amd64 在对象文件前链接 Debian libc6-dev 的 Scrt1.o。监控器沿用上批的设备编译选项并启用 `SESSION_DISK`，实时模式还需要 `SESSION_CONSOLE`。

```sh
python3 -B tests/abi/guest/session_systemd.py "$dir" --prepare "$kernel" "$root" "$observer"
python3 -B tests/abi/guest/session_systemd.py "$dir" --monitor "$monitor"
python3 -B tests/abi/guest/session_systemd.py "$dir" --monitor "$monitor" --live
```

## 结果与边界

所有行均使用 Debian systemd 257.13-1~deb13u1。PID 1 就绪通知经凭据校验，服务启停、重载、依赖失败、重置失败状态、新建服务、通知屏障、系统总线按需激活、订阅与取消订阅、关机和重开均通过。每次重开核对 12 个任务，两个 VM 的退出码均为 0。

| 后端 | 控制台 | 首次运行至关机 | 重开读取 |
| --- | --- | ---: | ---: |
| ARM64 HVF | 实时 | 1.952 s | 0.123 s |
| ARM64 HVF | 捕获 | 1.949 s | 0.112 s |
| ARM64 嵌套 KVM | 捕获 | 28.621 s | 1.062 s |
| amd64 KVM | 捕获 | 9.395 s | 0.145 s |
| amd64 WHPX | 捕获 | 10.435 s | 0.067 s |

上表为监控器单次计时，含根目录导入、调试日志、服务脚本和磁盘操作。HVF 两行并行运行。另在 HVF 顺序交替复测四次，全部通过，首次运行各 1.535 至 1.549 秒。ARM64 KVM 首次因测试目录只读无法保存输出，改用可写临时目录后完成表中验证。硬件、嵌套环境与设备服务实现不同，不能用这些数据做后端排名或推断桌面帧率。

- 两个特权镜像通过静态指令检查。HVF 的 Alpine 授权负例和普通内存启动通过。macOS 和 Linux 各通过 9 项缺页与稀疏映射、60 项映射资源、65 项文件系统与路径查询、5 项发行版启动测试。以上分组按代码变更范围执行。
- 日志中存在短连接结束后的通知重置。沿用原测试，只在总线已进入关闭流程时接受相应重置，并另外检查任务结果。cgroup ID、部分内存控制文件、inotify 监视移除和 PR_SET_MM 仍有兼容性提示。还需验证这些接口及负载下的锁等待、磁盘故障和外部停机请求。
- 本批采用精简 Debian 根目录和测试目标。完整发行版默认服务、Docker、图形应用、产品入口、全量 gVisor 和 Hosted 性能回归仍待验收。没有增加第二套服务管理器。旧 ARM 启动板仍承担独立系统关机、默认服务和故障注入等场景，未把这些场景计入本次接管。
