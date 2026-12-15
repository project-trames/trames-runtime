# AArch64 Guest 进程控制与匿名映射命名

[通用内核计划](../roadmap/trames-kernel-tramix-20261213.md#guest-内核同步与互斥锁) · 2026-12-15

代码 `ade2aee3`。M6 接续[进程资源与 CPU 时间记账](common-kernel-guest-arm-accounting-20261215.md)。范围为单 vCPU 动态 AArch64 Guest。

## 选项和归属

- 诊断镜像临时将未处理的 prctl 选项编码到调用位图。Firefox 153.5.1esr 的 `--version` 命中了 `PR_SET_VMA_ANON_NAME`。发布镜像继续按系统调用号记账。Firefox、工作台和 systemd 管理器的验收已移除 167 豁免。
- 根据 [Linux 7.0 prctl 分发](https://github.com/torvalds/linux/blob/v7.0/kernel/sys.c#L2390)和 [UAPI](https://github.com/torvalds/linux/blob/v7.0/include/uapi/linux/prctl.h)，seccomp 先观察原始寄存器，再将选项截成 32 位。保留凭据、seccomp 和 MDWE 的原有所有者。[进程控制入口](../../guest/aarch64/process/prctl.rs)处理父进程死亡信号、线程名、统计计时、计时器松弛、任务性能事件开关、MCE 策略、子进程接管、clear_child_tid 地址、THP、推测执行查询、I/O flusher、辅助向量和匿名区间命名。未知选项返回 EINVAL。
- 线程继承父线程的计时器松弛值作为重置默认值，复用通用调度策略。时间仍可精确唤醒。原生对照发现直接读取系统调用的结果能保留 4,294,967,297，而 libc 的 int 返回值会截断。MCE 和 I/O flusher 跟随线程，后者先检查 CAP_SYS_RESOURCE。THP 策略属于地址空间，沿用 4 KiB 页。Guest 没有任务 perf 事件、硬件内存故障注入、实际大页分配或独立的 flusher 回收通道。参考 [ARM64 推测执行控制](https://github.com/torvalds/linux/blob/v7.0/arch/arm64/kernel/proton-pack.c#L706)，此虚拟 CPU 按无逐任务 SSBS 开关处理，不承诺任何额外硬件缓解能力。
- [进程组](../../guest/aarch64/schedule/family/groups.rs)拥有 subreaper 位，线程共享，fork 清除，exec 保留。按 [Linux 退出流程](https://github.com/torvalds/linux/blob/v7.0/kernel/exit.c#L603)，创建线程退出时先处理死亡信号和组内转交。组内最后一个线程退出时，在原记录可能被自动回收前确定最近的存活接管祖先。转交已退出子进程时再次按新父进程的 SIGCHLD 策略通知、自动回收或保留等待记录。
- [加载器](../../guest/common/exec.rs)在构建栈时保留 ELF 辅助向量。PR_GET_AUXV 返回对照内核的 432 字节容量，最多复制请求长度，未用部分补零。`/proc/self/auxv` 和 `/proc/<pid>/auxv` 只返回至 AT_NULL 的内容，复用 maps 的地址空间代次和 proc 行身份检查。向量项目来自当前 Guest 加载器。未补齐所有原生硬件条目或 PR_SET_MM 修改接口。
- [匿名区间名称](../../guest/aarch64/memory/address/pages/names.rs)按地址排序，动态增长，名称可共享。普通稀疏区间先二分查找覆盖范围，无需枚举预留页。按 [Linux 的匿名映射命名规则](https://github.com/torvalds/linux/blob/v7.0/mm/madvise.c#L2050)验证名称、对齐和溢出。跨空洞时先处理两侧再返回 ENOMEM，文件映射处返回 EBADF。保护变化和丢弃驻留页保留名称，解除映射、固定覆盖和堆缩小删除相应范围。fork 保留独立区间，exec 清空。沿用既有映射类型和地址空间限制，未引入新的名称槽上限。匿名 MAP_SHARED 的创建仍不支持。
- 此处未实现完整 Linux prctl 可选设施，包括 SVE、SME、带标签指针、Yama ptracer 例外、KSM、系统调用用户分发和部分架构或内核配置专用选项。验收同时检查成功结果、输出与错误码，不能从没有 ENOSYS 推断所有选项都可用。

## 验证

- [ARM64 对照程序](../../tests/abi/guest/arm_prctl.c)由 [arm_prctl.py](../../tests/abi/guest/arm_prctl.py) 在独立进程中运行。Linux 7.0.0-44-generic 原生 13 项，HVF 和嵌套 KVM 各三种镜像各 13 项，共 91 项通过。覆盖线程、fork、vfork、exec、存活和僵尸后代、自动回收、修改用户栈、短缓冲区、两种地址区、空洞与文件混合映射、名称边界。32 GiB 未驻留区间插入 2,048 个单页名称后重新合并，验证 maps 无残留名称。
- 六种 ARM 镜像通过指令与布局检查。HVF 和嵌套 KVM 都通过两组进程族、maps、procfs、sysinfo、凭据、Debian、进程、seccomp、间隔定时器、静态 ELF、memfd 和 Firefox 启动测试。systemd 的关机、系统总线、观察和管理器流程也通过，管理器仍记录 ENOSYS 220、280。

## 同机工作台

Firefox 153.5.1 与 code-server 4.141.0，下表每配置取一次通过记录。单位为浏览器会话建立后的累计秒数，不能据此判断窗口帧率或证明提速。

| 宿主 | 镜像 | 工作台 | 保存 | 终端 | 监听 | shell 退出 |
| --- | --- | ---: | ---: | ---: | ---: | ---: |
| HVF | softfloat | 3.679 | 5.865 | 8.048 | 8.33 | 8.674 |
| HVF | SIMD | 3.61 | 6.043 | 7.981 | 8.25 | 8.589 |
| HVF | clobber | 3.54 | 5.663 | 7.805 | 7.986 | 8.323 |
| 嵌套 KVM | softfloat | 7.438 | 20.554 | 33.941 | 34.298 | 34.625 |
| 嵌套 KVM | SIMD | 6.548 | 13.713 | 30.068 | 31.075 | 31.461 |
| 嵌套 KVM | clobber | 6.607 | 13.276 | 31.431 | 31.868 | 32.237 |

嵌套 KVM 的 softfloat 首次在 18.093 秒完成保存，20.939 秒关闭命令面板，随后 25 秒内未见终端信任提示，日志有 ptyHost 心跳延迟。保留原失败记录，未改代码、镜像和期限。整组重测通过，softfloat 在 32.411 秒出现提示。尚未定位首次超时原因。

六组均完成编辑、保存、终端、文件监听、shell 退出及冷启动读回，检查了两个数据库、95 个扩展和终端输出。各有一次套接字清理警告。工作台仍记录 ENOSYS 60 和 425，涉及 quotactl 与 io_uring_setup。未跑 Windows WHPX、可见窗口帧率或长期稳定性测试。
