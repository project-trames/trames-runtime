# 第 421 批　退出期间按地址空间交接内存请求

[第 420 批自省](common-kernel-review-420-20261218.md)记录的四核退出等待超时，在修正通用 Session 的地址空间查找后，HVF、KVM 与 WHPX 共 16 次均通过。保留原始失败记录。没有修改等待系统调用、调度超时、上游用例或两种架构的入口。

## 退出为什么会卡在缺页等待

[原 gVisor 用例](https://github.com/google/gvisor/blob/89cacadae21eca4270a8f7c79281d0426d33ac5f/test/syscalls/linux/wait.cc#L917-L967)每轮创建子进程和同组线程。组长以 42 退出，另一线程以 43 结束整组。父进程先用 WNOWAIT 观察，再回收。每次独立执行有 1,024 轮。

在旧版四核 HVF 上，连续休眠记录没有进展。临时诊断镜像两次都看到父进程等待子进程，存活线程却停在页等待。第二次中，先前登记的组长 624 已离开执行队列，625 仍在等待读取。读取请求已登记、未就绪，地址空间还在，队列没有暂停它，最后一份记录里没有正在完成的任务。各核记录来自上次决定休眠的时刻，不能当作同时快照，也不能据此判断具体是哪一类页。诊断采样未进入发布镜像。

[读取请求](../../crates/trames-session/src/process_lifecycle_memory.rs)按内存对象查候选任务，优先选还在运行队列的任务。到取得任务所有权时，该任务的最后一次 CPU 返回可能已被另一执行者收走。此前再按其 PID 查运行队列会找不到地址空间，调用者改等所有并行视图退出。如果仍持有视图的同组线程恰好在等本次请求，就没有人能推进。文件布局变更也有相同的二次查找。

## 统一交接规则

- [进程读取](../../crates/trames-session/src/process_proc.rs)和[文件布局](../../crates/trames-session/src/process_lifecycle_layouts.rs)在确认原对象后，取得当前内存身份。与 CPU 视图登记使用相同标识，任务排序只影响选择顺序。
- [执行队列](../../crates/trames-session/src/run_queue.rs)和[地址空间](../../crates/trames-session/src/run_queue/domains.rs)在原有队列锁内定位仍有执行者的地址空间、登记需求、发起会合。普通字节请求共用这个入口，保持已有再次暂停规则。执行程序替换期间暂存的空项不会接收新的读取或布局请求。
- 保留原有外部视图等待和通知。没有新增全局同步、轮询、定时唤醒或常驻线程。Hosted 与 Guest 共用改动。
- 新增确定性交错测试，组长离开队列后，同一地址空间的另一个执行者交回视图。读取和布局两条路径分别验证无关地址空间不受影响、会合期间的第二次请求得到处理、恢复后只有存活线程继续。

## 验证

每次用原始 wait_test ELF 单独启动四核 Guest，授权 512 MiB，限时 30 秒。按进程结果和测试 XML 同时判定。[逐次结果和 SHA-256](common-kernel-session-mm-retirement-20261218/wait.csv)中的时间为用例自身计时，跨机器数据仅用于确认完成。

| 后端 | 架构 | 通过 | 用例耗时范围 |
| --- | --- | ---: | ---: |
| HVF | AArch64 | 10/10 | 2.173–2.317 s |
| KVM | amd64 | 3/3 | 6.655–6.678 s |
| WHPX | amd64 | 3/3 | 2.851–2.888 s |

Mac 四核 Hosted Release 同一用例通过一次。Guest 在 HVF 上另跑 exit、fork、fpsig_fork、wait、process_vm_read_write、madvise 和 mremap 的其余 197 项，全部通过。[198 个唯一用例](common-kernel-session-mm-retirement-20261218/arm64.csv)按套件、完整名称及 ELF SHA-256 与第 420 批核对。未跑的 Hosted 项留空。此次没有重跑全部 245 项或完整 gVisor 集合。

通用 Session 的 53 项定向测试通过，含退出清理、父进程信号中断和重启、等待撤销、视图交接及文件布局。Linux x86_64 交叉检查、两个 Guest Release 镜像构建和指令扫描通过。

以上关闭已复现的退出停顿。还需处理旧板清理、PIDFD_THREAD 差项、1 GiB Firefox 终止、多线程换页成本和同机应用响应。此次没有重新测量浏览器或宣告性能达标。
