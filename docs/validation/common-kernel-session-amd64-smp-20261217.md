# 原 Session 在 amd64 KVM、WHPX 上的多核执行与首轮 Guest gVisor

[通用内核计划](../roadmap/hosted-kernel-nostd-20261216.md) · 第 387 批 · 2026-12-17 · 代码提交 `1bb3e750`

## 接管范围

amd64 的[特权入口](../../guest/amd64/session/entry.S)为每个 vCPU 分开 GDT、TSS、IDT、双重故障栈和 GS 暂存区。系统调用从本核取内核栈，用户 FS、GS 与内核 GS 独立。切换任务时沿用通用寄存器和 x87、MXCSR、XMM 状态保存路径。启动用的低地址跳板保持到所有 CPU 进入高地址。每个 CPU 自己切到只含内核半区的根，再按原地址空间切换 CR3。高地址只用于 Guest 特权映射，本批没有修改 Hosted JIT 的直通寻址。

[本地 APIC](../../guest/amd64/session/time.rs)按实际 APIC ID 发送核间中断。提前唤醒会取消旧定时器。[公共入口](../../guest/common/session.rs)复用 ARM64 已有的 Resident 和原 Session。调度、进程、内存、文件系统和系统调用都走同一份 Rust 代码。监控器复用同一套 CPU 布局检查及计数输出，已移除 ARM 侧重复代码。

## 共享路径的修正

- [调度队列](../../crates/trames-session/src/run_queue.rs)在批量唤醒、到期或重新入队时检查可运行任务与活跃槽位。队列解锁后才按亲和性启动额外执行槽，暂停和停止仍有优先权。
- [启动内存](../../guest/common/arena.rs)把分配器元数据放到授权区尾部。新启动格式用第 18 号字段交付可回收的内核专用、不可执行输入页。VFS 完成导入后释放启动输入，额外页表保持保留。未交付的输入按只读处理。旧内核和新打包器不能任意混用。
- [退出路径](../../crates/trames-session/src/worker_syscalls.rs)保留仍在等待页面的 clear_child_tid 地址。[回收阶段](../../crates/trames-session/src/process_lifecycle_retirement.rs)通过原地址空间的访问权与订阅恢复写入，避免在旧 TID 仍可见时提前唤醒，也避免重放 robust list 和描述符清理。永久用户地址错误保留原有尽力处理行为。
- Binder 首次使用才发布连接索引。线程退出只访问同一所有者的弱引用，最后退出先摘除，再执行关闭。管道、Unix 通道、文件表成员关系、布局请求队列和 Binder 连接各自同步短期状态。对 Session 中剩余的进程读取队列、外部启动队列、任务等待和信号递送也按对象审查。等待中的用户拷贝仍由原调用持有，取消和查询只同步操作状态及订阅。竞争时使用现有对象释放信号。此机制可能短暂停住执行槽，不能用于等待 Linux I/O 完成。

## 实机与回归结果

| 后端 | 1 vCPU | 2 vCPU | 4 vCPU |
|---|---:|---:|---:|
| amd64 KVM | 38/38 | 10/10 | 47/47 |
| amd64 WHPX | 38/38 | 10/10 | 47/47 |
| ARM64 HVF | 未重跑 | 未重跑 | 9 项多核、5 项内存和无效输入拒绝通过 |
| ARM64 嵌套 KVM | 未重跑 | 未重跑 | 9 项多核、5 项内存和无效输入拒绝通过 |

- amd64 双核执行线程和映射七项、并行读熵、管道和浮点抢占。四核覆盖单核组合及九项多核场景。核对退出码和输出，随机数据检查长度及各页独立性。四核轮转时 KVM 各 CPU 的用户抢占计数为 1,022、1,010、1,018、990，WHPX 为 167、165、169、163。
- WHPX 双核早期线程测试有子线程 TID 未清零的现场。修正后在带诊断的监控器中重复线程与轮转各十次，20/20 通过。四核 PROT_NONE 独立重复 40/40 通过。此前复测暴露过 Binder 目录竞争，无法据此确定第一次超时的唯一根因。
- 四核 48 MiB 授权最初导入后只剩约 12.4 MiB 堆，cat 启动返回 126。回收启动输入后的可用堆为 21,254,144 字节，两个后端均成功。另测 173 MiB、3,136 MiB 授权、48 MiB 标准输入输出和 129 MiB 文件加 1,100 个目录。中间一轮 ARM64 嵌套 KVM 大归档超过 20 秒，原时限单独复测通过，最终镜像通过，耗时 15.86 秒。
- macOS 和 Linux 各通过 Linux、Session、VFS 定向测试 133 项。恢复测试工程中按目标选择的 Hosted 依赖后，两端各通过 49 项解释器测试，覆盖线程清零的延迟写回、信号、等待、取消和调度。两组包含部分相同的调度用例，不合计为独立用例。分配器每端另通过 12 项。三项执行器自测通过。
- 最终 ARM64 镜像静态检查 3,553,164 条指令，未发现 hypercall。amd64 单核、双核、四核各检查 3,879,895、3,882,480、3,883,039 条，未发现 Linux 系统调用指令。此检查只覆盖内核代码。

## gVisor 三轮对照

ARM64 四核 HVF 使用 512 MiB 授权，逐例核对相同的 11 组、408 个测试名。历史 255 组清单共 14,543 项，本轮覆盖约 2.8%。测试文件复用原 ELF。根文件系统使用本轮的 Alpine，未要求与桌面清单的根镜像相同。

| 轮次 | 通过 | 跳过 | 断言失败 | 虚拟机异常 |
|---|---:|---:|---:|---:|
| 初测 | 373 | 8 | 6 | 21 |
| 调整对象同步和测试进程软限制后 | 399 | 8 | 0 | 1 |
| Session 读取和等待队列修正后 | 400 | 8 | 0 | 0 |

初测六项 PipeFdCount 碰到 EMFILE。每轮按同样的测试名称比对，第一轮 27 个失败用例在第二轮全部通过。第二轮 MMapFileTest.Bug38498194 在 proc_views 的读队列竞争时触发 Busy。最终镜像该用例额外重复 32/32 通过。三轮均由原测试跳过相同八项，包括一项 clock_gettime、三项 eventfd 和四项命名管道的 proc fd 测试。执行器遇到任何非通过项均返回非零，需查看 summary.json 和 results.json 区分跳过与失败。

## Alpine 时间

同机按轮换顺序执行，按负载和 CPU 数各运行十次。每次新建 VM，逐次核对退出状态与完整输出，剔除首轮后取余下九次的中位数。单位为毫秒。监控器从进入主 vCPU 到主 vCPU 返回计时，包含 Session 和 Alpine 启动，不含创建宿主线程和输出诊断。两端硬件不同，仅比较同一行的缩放。

| 后端与负载 | 1 vCPU | 2 vCPU | 4 vCPU |
|---|---:|---:|---:|
| WHPX 短管道 | 67.434 | 63.853 | 63.984 |
| WHPX 单 shell 递增 20,000 次 | 79.271 | 81.609 | 81.816 |
| WHPX 四个 shell 各递增 80,000 次 | 515.375 | 285.243 | 172.537 |
| KVM 短管道 | 137.098 | 124.662 | 124.997 |
| KVM 单 shell 递增 20,000 次 | 200.625 | 204.118 | 202.993 |
| KVM 四个 shell 各递增 80,000 次 | 1,890.974 | 1,004.219 | 580.476 |

四个 shell 从单核到四核在 WHPX 加速 2.99 倍，在 KVM 加速 3.26 倍。单 shell 在四核下分别增加 2.545 和 2.368 毫秒，包含启动成本。这里没有分离调度、页表和启动开销，也没有对比原 Hosted 产品。

## 复现

在 Runtime 根目录使用[单核说明](common-kernel-session-amd64-20261216.md)中的工具和同架构 Alpine，监控器与头文件取同一提交。Windows 可定义 SESSION_WATCHDOG_MS 记录超时 vCPU 的现场。跨机时也可先在构建端打包，再把镜像交给目标监控器执行。

```sh
for n in 1 2 4
do
  python3 -B tests/abi/guest/arm_session.py "target/x$n" --amd64 --cpus "$n"
done
python3 -B tests/abi/guest/arm_session_smp.py --amd64 --kernel target/x4/kernel --monitor "$monitor" --rootfs "$alpine"
python3 -B tests/abi/guest/session_memory.py "$alpine" --kernel target/x4/kernel --monitor "$monitor"
python3 -B tests/abi/guest/arm_session_bench.py "$alpine" --amd64 --monitor "$monitor" --kernel target/x1/kernel --kernel target/x2/kernel --kernel target/x4/kernel
```

在 x86_64 Linux 上运行 arm_session_smp.py --native --amd64 做七项原生对照。撤销写权限、PROT_NONE 和解除映射用例预期 SIGSEGV。四核轮转用例要求每个 CPU 都发生用户入口、缺页和抢占。

[Guest gVisor 执行器](../../tests/gvisor/resident.py)复用原测试清单、ELF 摘要、runfiles 校验及 XML 判定。每例新建 VM，使用原生执行器同样的 RLIMIT_NOFILE 软限制 1,048,576。产品默认软限制仍为 1,024。清单来源是历史 macOS 桌面验收，不能充当原生 Linux 同轮对照。按本轮范围执行时使用 ARM64 四核镜像和 ARM64 Alpine。

```sh
python3 -B tests/gvisor/resident.py --reference "$plan" --binaries "$bin" \
  --kernel target/arm4/kernel --monitor "$hvf" --rootfs "$alpine_arm" \
  --backend hvf --memory-mib 512 --chunk-size 1 --output "$out" \
  --suite brk --suite clock_getres --suite clock_gettime --suite dup \
  --suite eventfd --suite getrandom --suite pipe --suite epoll \
  --suite mmap --suite futex --suite uname
```

## 仍需验证

拓扑由构建时指定，原 Session 亲和性及统计路径仍有 32 CPU 限制。跨核映射变更仍需会合。检查点、弹性内存和外部设备等尚有旧测试板调用方。尚未切换产品默认部署，也没有完成全套 gVisor、Hosted 无回退、联网、Docker、桌面、Vulkan 或移动端验收。多核 shell 的时间不能推算浏览器帧率或图片解码速度。
