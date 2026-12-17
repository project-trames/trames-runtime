# 第 422 批　生产 Session 的进程与线程生命周期

四核生产 Session 接管旧板的进程、等待、pidfd 和调度探针。修正通用内核创建线程时的 pidfd 身份、信号范围、pidfs 属性和事件通知。[上一批](common-kernel-session-mm-retirement-20261218.md)的退出等待修复保留。Hosted 仍为默认部署。

## 对照与修正

- [创建准入](../../crates/trames-kernel/src/clone/admission.rs)移除部署开关。[发布事务](../../crates/trames-session/src/process_birth.rs)在新线程可见前为 CLONE_THREAD | CLONE_PIDFD 取得独立的线程退出记录，使用与 pidfd_open、ptrace 相同的[等待对象](../../crates/trames-kernel/src/signal/io_ptrace.rs)。回写地址错误时撤销预留，下一次创建可复用 fd 3。线程退出时句柄独立就绪，组长的进程等待继续有效。
- [发送信号](../../crates/trames-kernel/src/signal/io_guest.rs)以目标线程的 TGID 定位 PIDFD_SIGNAL_THREAD_GROUP。原测试伪造的线程仍属于自己的进程组，改为实际共享进程。原生 Linux x86_64 6.14.8 上用非组长句柄发信号 0，默认与线程组作用域都成功，按该 TID 指定进程组得到 ESRCH。
- [pidfs](../../crates/trames-vfs/src/pidfd.rs)沿用等待身份区分同一任务的多次打开和 PID 复用，修正 stat、statfs、epoll 和定位读写。原生实测权限 0700、文件系统类型 0x50494446，pread 与 pwrite 均为 EINVAL。普通非阻塞句柄与线程句柄的 F_GETFL 分别为 0x802、0x82。后者设置 O_NONBLOCK 后为 0x882。保留与 O_EXCL 同位的 PIDFD_THREAD，普通文件在打开时消化创建标志。
- [调度探针](../../tests/abi/guest/arm_scheduling.c)核对可用 CPU 掩码。原生同一进程切换到 SCHED_IDLE 前后均得到 2 ms，无需随策略改变。进程探针检查 129 个普通参数可执行，单个字符串超过 Linux 上限返回 E2BIG。

## 入口与清理

[统一驱动](../../tests/abi/guest/session_lifecycle.py)替换 arm_process.py、arm_pidfd.py、arm_family.py 及 arm_sparse.py 的调度分支。探针直接在生产镜像执行，公用两种架构的 C 源和断言。ARM64 另有两项汇编探针覆盖信号返回后的 Q31、x19 和信号掩码、WNOWAIT、执行失败回滚、CLOEXEC 与高地址隔离。

删除原 ARM 测试板的 files/pidfd.rs、schedule/family/pidfd.rs、process/scheduling.rs 及其专用分派、描述符、线程登记和参数预取。按[第 420 批](common-kernel-review-420-20261218.md)相同口径，旧板独占 Rust 从 115 个文件、35,535 行降至 112 个文件、34,983 行。其余探针仍引用旧板进程和等待基础设施，继续按调用者清理。两种旧测试板均完成编译与指令检查，未重跑旧板全套。

## 实测

[逐项结果](common-kernel-session-lifecycle-20261218/lifecycle.csv)均使用四核、512 MiB，每例独立启动，核对退出状态与两条输出流。包含 20 项 pidfd、5 项调度、14 项进程族和 9 项 Alpine 3.22.6 shell。覆盖 288 个并存线程、两轮 270 个地址空间的独立写入、资源限制、僵尸和 vfork。ARM64 汇编两项仅计入 HVF。

| 后端 | 通过 | Guest 内核 SHA-256 |
| --- | ---: | --- |
| HVF ARM64 | 50/50 | `79040257bd3ff8ad8ff8608801baa77474f5204ba8925f8b0380dfea2f81c050` |
| KVM amd64 | 48/48 | `b1904276e49cdeef12c2b59cc8eb0c4989e0e11a933f74cc96d6c4c9c82bea7c` |
| WHPX amd64 | 48/48 | 同 KVM |

在 Runtime 目录执行以下命令。amd64 加 `--amd64` 并使用对应平台的文件。耗尽实验单独加 `--pressure`，仅在有内存边界的虚拟机内执行。

```sh
python3 -B tests/abi/guest/session_lifecycle.py "$rootfs" --kernel "$kernel" --monitor "$monitor"
```

[原始 fork 与 pidfd 用例及 ELF 摘要](common-kernel-session-lifecycle-20261218/arm64.csv)共 58 项，沿用相同 ARM64 Linux 参考。两种部署均使用本批构建。

| 模式 | 通过 | 跳过 | 失败或超时 |
| --- | ---: | ---: | ---: |
| 原生参考 | 57 | 1 | 0 |
| Hosted 默认 | 52 | 6 | 0 |
| Guest 默认 | 52 | 6 | 0 |
| Hosted 单独启用线程用例 | 5 | 0 | 0 |
| Guest 单独启用线程用例 | 5 | 0 | 0 |

[上游用例](https://github.com/google/gvisor/blob/89cacadae21eca4270a8f7c79281d0426d33ac5f/test/syscalls/linux/pidfd_test.cc#L855-L1207)对 5 项线程通知、exec 与跟踪测试有内核版本判断。未改内核版本及原 ELF。通过 `--test-on-gvisor` 单独运行时设置 `TEST_ON_GVISOR=trames`。这些用例在修正前显式执行也能通过，本批另用创建与回滚探针覆盖缺口。诊断结果不能混入默认重试。PidfdGetfdNonDumpableExitingRace 在三方默认运行均跳过。

Apple 相关内核、文件与 VFS 筛选测试通过 39 项，Session 通过 12 项。比较器及常驻驱动通过 12 项。Linux x86_64 交叉检查及两种架构的生产镜像指令检查通过。原生 x86_64 只执行了上述定向语义对照，未跑完整原生探针集。

## 独立的物理耗尽检查仍失败

HVF 192 MiB 两轮通过。512 MiB 两轮依次创建 3,984、3,983 个子进程，均以 ENOMEM 停止。逐个等待结果正常，末次 wait4 均为 ECHILD。第 421 批内核运行同一探针得到相同差异。另一次六轮诊断中后五轮稳定在 3,983。暂未证明多占的资源属于分配器、待释放对象还是持久元数据。保留原有两轮相等断言和失败时的实际计数，不对容量作常量修正。

本批未测浏览器性能。下一批追踪 1 GiB 下的回收、任务信号与实际释放，分配失败逐点回滚仍待验证。
