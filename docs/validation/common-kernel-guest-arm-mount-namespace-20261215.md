# AArch64 Guest 的挂载命名空间与 Debian 凭据准备

[通用内核计划](../roadmap/trames-kernel-tramix-20261213.md#guest-内核同步与互斥锁) · 2026-12-15

实现 `1a8305e2`，对照基线 `d9310693`。M6 的 AArch64 动态 Guest 在 Debian 13 裁剪根目录上保留默认挂载传播，启动失败的单元由九个降到四个。没有调整发行版的凭据开关或放宽挂载移动规则。

## 从凭据准备到日志就绪

对照 [systemd 257.13 的凭据初始化](https://github.com/systemd/systemd/blob/v257.13/src/core/exec-credential.c#L971-L1052) 和独立诊断镜像的调用记录，原先 `clone(CLONE_NEWNS | SIGCHLD)` 返回 EPERM。回退路径在共享父挂载下移动凭据挂载失败。只接入命名空间后，新子进程在 `PR_SET_PDEATHSIG` 返回 ENOSYS 时退出。补齐信号语义后，看到子进程设置递归从属传播、创建 tmpfs、只读重挂载并成功执行 MS_MOVE。随后出现的 setitimer 也已接入。诊断输出只存在于本地临时构建。

两组验收现在都由普通用户空间命令检查 journald、journal-flush 和三项 tmpfiles 的 active 状态。控制台检查 READY、进入 running、刷盘进程退出码 0 和完整关机顺序。任一组出现 243/CREDENTIALS、228/SECCOMP 或这五个单元启动失败都会拒绝通过。私有 /run 仍保留为独立对照。

## 资源和生命周期

- clone 与 clone3 共用通用内核准入。复制当前视图的挂载边、传播关系和工作目录，保留底层 tmpfs 数据、devpts 实例及已打开描述符。先检查槽位和元数据预算，再发布子进程。容量失败不修改父 TID 输出。共享挂载按传播组发布，普通退出只清理本地视图。
- 工作目录、umask 和挂载空间的共享关系独立于内存与描述符表。unshare 复用通用准入，覆盖当前部署的 FS、FILES、NEWNS 和线程组约束。组合请求先检查再拆分。已打开的 proc 挂载表保留打开时的目标空间及通知源。最后一个任务和挂载表引用离开后，在退出或后续树操作时回收。
- PR_SET/GET_PDEATHSIG 按线程保存。新任务清零，普通 exec 保持，敏感身份变化清除。创建线程退出时在转移父子关系前向子进程投递，即使同组还有存活线程。
- getitimer 和 setitimer 共用内核的参数解析、剩余时间和周期重装。REAL 使用虚拟计数器，VIRTUAL 累计 EL0 执行，PROF 另计进入内核至调度交接前的时间。按进程共享，fork 不继承，exec 保留。用户缓冲区、信号投递、调度和 WFI 均不持有计时器表借用。与抢占、内存回收和普通超时共用 CNTV，不增加宿主线程。

## 验证范围

- 六种镜像通过布局检查。原生 AArch64 Linux 在隔离挂载空间对照 24 个传播与拆分用例，另对照 8 个定时器和父线程退出用例。
- HVF 与嵌套 KVM 各通过 48 组回归，覆盖整数、SIMD 和主动破坏向量寄存器三种镜像，包括每种镜像 29 个传播和 10 个定时器与信号场景。用例包含跨命名空间凭据移动、40 次循环回收、容量失败回滚、线程拆分、继承描述符、纯计算中的计时中断和没有其他唤醒源的信号等待。应用覆盖 Node、SQLite 与 code-server 版本命令。
- 两个后端共 24 次默认目标启动，默认传播和私有 /run 各 12 次，覆盖有无控制台。12 份控制台记录均有 journald READY 和 WATCHDOG 通知。两组 ENOSYS 记录均为 220、230、280。管理器、通知观察、系统总线和关机另有 48 次通过。
- 双核静态镜像另测定时等待、抢占、锁持有者暂停和寄存器恢复，两个后端都能识别故意丢失的 Q31 高半部。每版三次启动的 gettid 批次中位数在 HVF 整数与 SIMD 下分别为 43.95、76.42 ns，在嵌套 KVM 为 41.02、72.27 ns。没有同机交替的旧版对照，不能据此判断回退幅度。

## 限制

动态镜像仍为单 vCPU，共用 32 个挂载槽。外部持久卷仅有一套更新状态，多个空间存活时拒绝全局卸载和重挂载。未接入 setns、其他命名空间类型或 POSIX timer_create 系列。CPU 计费取自 Guest 计数器，尚未扣除宿主暂停 vCPU 的时间。

仍失败的单元为 ldconfig.service（203/EXEC）、systemd-initctl.socket（FIFO 不支持）、systemd-logind.service（启动任务时 ENOENT）和 systemd-random-seed.service（退出码 1）。tmpfiles-setup 返回单元接受的 65/DATAERR，仍需排查具体配置项。未验证完整发行版、日志跨重启保存、WHPX 或 Firefox 性能。

## 复现

沿用[上一批运行器和根目录](common-kernel-guest-arm-journal-20261215.md#复现)，将 arm_propagation.c 和 arm_interval.c 分别编译为下列探针。原生对照加 `--native`，传播组需要可创建独立挂载空间的 AArch64 Linux 测试环境。

```sh
for name in propagation interval
do
    python3 -B "tests/abi/guest/arm_$name.py" "$runner" "$root" "target/$name-probe" "$integer" "$simd" "$clobber"
done
python3 -B tests/abi/guest/arm_default.py "$runner" "$systemd" "$overlay" "$integer" "$simd" "$clobber"
python3 -B tests/abi/guest/arm_default.py --private-run "$runner" "$systemd" "$overlay" "$integer" "$simd" "$clobber"
python3 -B tests/abi/guest/arm_check.py --timers --preempt --smp --hold --pause --samples 3 "$runner" "$integer" "$simd" "$negative" "$clobber"
```
