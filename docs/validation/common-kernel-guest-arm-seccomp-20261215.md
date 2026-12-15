# AArch64 Guest 的 seccomp、内存执行权限与进程执行环境

[通用内核计划](../roadmap/trames-kernel-tramix-20261213.md#guest-内核同步与互斥锁) · 2026-12-15

本批实现提交 `477210af`，覆盖 AArch64 动态执行镜像。Debian 13 的 journald 在私有 /run 对照中已完成过滤器安装，仍未发出 READY。默认启动仍有九个失败单元。

## 入口与生命周期

- [EL1 入口](../../guest/aarch64/main.rs)在任何参数探测之前，用原始调用号、SVC 后的 PC 和六个寄存器运行现有[通用内核策略](../../crates/trames-kernel/src/seccomp.rs)。被拒绝的调用不触发目标缓冲区读写，内核内部续体不重复判断。BPF 导入先鉴权，遇冷文件页时释放临时对象并让出执行槽。指令和验证缓冲区均使用可失败分配。
- [任务策略](../../guest/aarch64/process/seccomp.rs)支持严格模式、经典 BPF、GET_ACTION_AVAIL、prctl 设置和查询、TSYNC 及冲突 TID。普通线程各自持有策略版本。fork、clone 继承不可变过滤链，exec 保留策略。同步前核对所有存活兄弟线程，再发布过滤器和 no_new_privs。/proc 状态读取当前版本。
- 覆盖拒绝错误码、无跟踪器的 TRACE、LOG、放行、线程与线程组终止。TRAP 按同步 SIGSYS 交付调用号、架构、调用地址及附加数据，保留用户上下文。当前没有 Linux audit、ptrace 拦截或 seccomp 用户通知监听器。动态执行仍由单 vCPU 驱动，未验证多 vCPU 并发发布。
- [MDWE](../../crates/trames-execution/src/memory/mapping/mdwe.rs)按地址空间维护不可撤销的执行权限策略，检查普通、稀疏和文件映射以及 mprotect，文件导入挂起后再检查一次。线程共享策略，fork 和 exec 按继承位处理。参见 [Linux PR_SET_MDWE](https://man7.org/linux/man-pages/man2/PR_SET_MDWE.2const.html)。[personality](../../crates/trames-kernel/src/task/personality.rs)复用 Hosted 的进程执行域和 UNAME26 语义，不提供 AArch32 执行。

## 验证

- macOS 和 Linux 各通过 trames-execution 37 项、trames-kernel seccomp 14 项、trames-linux UTS 9 项。六种构建通过布局检查。
- [进程探针](../../tests/abi/guest/arm_seccomp.c)在原生 AArch64 Linux 通过 12 项对照。HVF、KVM 各在整数、SIMD、主动破坏向量寄存器的镜像通过 16 项，共 96 次。包含过滤器路径预算耗尽、失败原子性、同优先级覆盖、阻塞线程同步与冲突、信号返回现场、共享内存权限及 fork/exec。
- 两个后端各通过 58 组回归，包括静态内核、检查点、网络、调度、存储、文件系统、凭据及应用回归，包括 Node、SQLite 和 code-server 4.141.0 的版本命令。版本命令仍记录 ENOSYS 425。单独的常驻 `--pid1` 诊断在两个后端均由五秒看门狗结束，记录 ENOSYS 280，未计入通过数。未测浏览器工作区或 Windows WHPX。
- systemd 管理器、通知观察、系统总线、关机四组共 48 次。Debian 厂商默认目标和私有 /run 对照共 24 次。两种模式都检查控制台及无控制台启动、持久化标记回读和关机。对照不改产品默认配置。

## 尚未就绪的服务

默认配置仍遇到 243/CREDENTIALS。改用真实 mount 命令将 /run 设为私有后，三个 tmpfiles 启动任务成功，剩余 ldconfig、initctl.socket、journal-flush、journald、logind 和 random-seed 六项失败。单独的 HVF 诊断镜像记录到 PID 9 安装 13 个过滤器均成功，随后调用 47（fallocate，fd 8，mode 0）返回 ENOSYS。跟踪代码未纳入提交。

[默认启动检查](../../tests/abi/guest/arm_default.py)在私有 /run 对照中拒绝 243/CREDENTIALS 和 228/SECCOMP。若没有 READY，控制台必须出现同一 PID 的 ERRNO=38 和 EXIT_STATUS=1、主进程退出状态 1，并在运行器报告中看到缺失调用 47。旧日志与四种篡改日志均被拒绝。无控制台运行只核对机器报告、持久化标记和关机。默认配置未放宽调用号检查。

## 复现

沿用[存储运行器和镜像构建方式](common-kernel-guest-arm-times-20261215.md#复现)及[探针编译方式](common-kernel-guest-arm-dbus-20261214.md#覆盖与复现)，探针源文件用 arm_seccomp.c。原生对照只在独立的 AArch64 Linux 测试子进程中运行，增加 `--native`。启动根目录与软件包覆盖层沿用上一批 Debian 默认目标测试。

```sh
python3 -B tests/abi/guest/arm_seccomp.py "$runner" "$root" "$probe" "$integer" "$simd" "$clobber"
python3 -B tests/abi/guest/arm_default.py "$runner" "$systemd" "$overlay" "$integer" "$simd" "$clobber"
python3 -B tests/abi/guest/arm_default.py --private-run "$runner" "$systemd" "$overlay" "$integer" "$simd" "$clobber"
```
