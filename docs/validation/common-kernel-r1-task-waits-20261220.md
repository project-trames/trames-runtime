# R1 首批 · 任务等待的所有权和完成结果

2026-12-20 · [重构计划](../roadmap/common-kernel-native-execution-20261220.md)目标 4 部分通过 · Runtime 父提交 `634ba2a2`。修正、测试和本记录同提交。R1 起使用 `feat/kernelv2`，五端配对引用从 iPad `532eebd0`、macOS `64e9ac4f`、Windows `8b16b4ed`、Android `9406519c`、Linux `5d153d0a` 切出，原引用均为该父提交。

## 两个改前反例

1. 用原 [Dispatch::job](../../crates/trames-session/src/process_dispatch.rs) 派发已登记的冷任务，在测试只持有弱引用时，原 futex 等待的强引用数为 2。原任务仍能看到活动登记，Job 持有另一个引用。改后为 1，停止队列并交回后仍是同一登记。强引用数只描述这次构造，不代表所有等待只能有一个引用。
2. 先唤醒 waitv 的第二个地址，再让带 SA_RESTART 的信号在队列通知到达前取得任务。原 [Delivery](../../crates/trames-session/src/run_queue/delivery.rs) 取消等待后无条件走中断，信号帧 PC 实测为 `0x30000`，会重新执行已经成功的调用。改后返回 `0x30004`，结果为索引 1。已裁决超时返回 -110。真正由信号中断时仍按系统调用种类、超时和处理器标志决定是否重启。这里回放的是已选定的先后顺序，未在原生 Linux 上控制同一竞争窗口。

## 执行权和删除项

| 阶段 | 唯一可提交的状态及边界 |
|---|---|
| 创建与首次派发 | 任务目录持有原 Handle，PID 只用于查找。工作项在任务写入权内接收 CPU、trace 和等待。删除对 futex、睡眠、信号、子任务、缺页、屏障、策略、命名空间及完成对象的派发复制。vfork 父任务沿用原 Job，两个 clone 入口共用移交和绑定 |
| 执行与阻塞 | [Job](../../crates/trames-session/src/run_queue.rs) 在 worker、可运行队列、阻塞队列和暂停域间移动。原任务空槽的 Ready 不授予第二次执行权，现有 epoch 成员和任务准入控制执行权。生产 State 和 WaitState 均不可克隆。OwnerEvent 保留原任务状态。资源型 I/O 和 GPU 仍用各自的交还协议 |
| 唤醒、到期、信号 | [Decision](../../crates/trames-kernel/src/futex.rs) 上原有原子竞争决定结果。[队列](../../crates/trames-kernel/src/futex/queue.rs)和信号读取同一终态。先醒后停也走 Job::finish_wake。普通唤醒由 trace.finish 写回，信号接管后由 Delivered::finish_call 写回。队列锁外回收多地址登记，未新增宿主请求、全局锁或执行线程 |
| 暂停、退出与替换 | 暂停经 Done 和 [publish](../../crates/trames-session/src/process_return.rs) 交还仍未完成的等待。worker 退出、已返回任务的终止、exec 替换和退休返回均消费对应的 WaitState。死亡任务无需写回被取消的 syscall。未派发的任务由原 Process 退出路径清理 |

普通交接此前已经移动 Box。新增测试在两个执行槽之间交接四次，核对地址、恢复计数和退出后无残留。只证明此路径不重建 Job，未证明 View 或页表零重建。三方竞争用 256 个双地址登记，逐项核对唤醒索引、通知身份、超时及中断总数，并在仍持有等待引用时检查队列已空。

## 验证

Apple Silicon，rustc 1.101.0-nightly (4ebd25825 2026-10-15)，Runtime Cargo.lock SHA-256 为 `baa42c14416e4dbe0e1bc8203bbf7d308ec277efc3c98443213c24327744de91`。无新增诊断开关。

- iPad 工程的 Hosted 解释器一致性测试通过 257 项，忽略既有的 release 专用队列计时 1 项。包括四个新测试，原有的停止/继续、交接、exec、vfork、clear_tid、旧票据、PID 重用和信号帧测试。最初本机沙箱禁止 localhost，改前七个回环用例在允许本机回环后均通过。新增交还测试第一次用 None 表示正常停止，被识别为 worker 异常，最终使用真实的 stop 和 drain。
- 公共内核 futex 与信号中断单测通过 24 项。执行边界检查通过。x86_64 Linux GNU Hosted 的 trames-session 和 trames-kvm release 检查、x86_64 freestanding 检查均通过。ARM64 四核生产镜像链接并检查 3,683,248 条指令。指令扫描不统计运行时 VM 退出。
- Apple HVF 四核，R0 和本批的 threads、rotate、timeout 均按预期退出 37。本批 Alpine pipeline 的八次管道与父进程资源上限检查通过，退出 0。使用同一 R0 监视器与原生线程 ELF，按 arm_session_smp.py 的 pack 默认内存运行，未启用采样。

| 产物 | SHA-256 |
|---|---|
| R0 ARM64 ELF | `c2c78dbeafcf8d796966d386cf98738b71e7871bb9128c3893ed2ddf430abe4a` |
| 本批 ARM64 ELF | `133f0b7a092da7df1934b5e6584d3cdc136be31a5246758715d1e73e773ec441` |
| HVF monitor | `6d65d79ddea7903013f00ff217c9a32de3757908249592198549e410fe2caba4` |

### 同机时间样本

[原始数据](common-kernel-r1-hvf-20261220.csv)取自监视器 Session 的 ns 字段，覆盖整次 Session。按 [SMP 用例](../../tests/abi/guest/arm_session_smp.py)构造输入，改变镜像，逐对轮换先后顺序。前三项各 12 加 48 对。最后一项只将 timeout 的 waves 从 32 调到 512，另取 60 对。480 次均校验退出码、标准流与 CPU 报告。每列单位为毫秒，成对差取每对 R1 减 R0 后的中位数，P95 为排序后第 57 个值。

| 用例 | R0 中位数 | R1 中位数 | 成对差 | R0 P95 | R1 P95 | R1 较慢对数 |
|---|---:|---:|---:|---:|---:|---:|
| threads | 12.199 | 11.8135 | -0.087 | 14.333 | 15.462 | 26/60 |
| rotate | 23.971 | 24.646 | +0.769 | 28.846 | 29.522 | 32/60 |
| timeout | 2.659 | 2.6995 | +0.031 | 2.877 | 2.833 | 39/60 |
| timeout512 | 21.5475 | 21.524 | +0.0185 | 21.932 | 21.874 | 33/60 |

32 轮超时竞争偏慢，轮数放大 16 倍后差额未同步扩大。rotate 是 16 个 CPU 密集线程的抢占环，环内无 syscall。其用时和 threads 的尾部波动仍需在 R4 的调度对照中复核。这组数据不能证明提速或等效，未分离启动、核时和空闲时间。

### 复现范围

首条命令在 iPad 工程执行，其余在 Runtime 执行。交叉编译使用既有 Linux sysroot。HVF 监视器使用 R0 签名产物。

```sh
cargo test --locked --offline -p trames-core --test kernel-conformance -- run_queue:: futex process::completion_tests:: cohort_wait_wake process::lifecycle:: process::dispatch_tests:: workers::tests::signal_delivery_tests:: child_wait sleep_ wait_vfork vfork exec_ waitid stop_wait pidfd blocked_ parked_
cargo test --locked --offline -p trames-kernel --lib -- futex signal::interrupted
CARGO_NET_OFFLINE=true python3 -B scripts/check-execution-boundaries.py
cargo check --locked --offline --release --target x86_64-unknown-linux-gnu -p trames-kvm -p trames-session --features trames-session/guest-amd64
cargo check --locked --offline -p trames-session --no-default-features --target x86_64-unknown-none --features guest-amd64
python3 -B tests/abi/guest/arm_session.py "$OUT" --product --cpus 4 --memory-mib 4096
python3 -B tests/abi/guest/arm_session_smp.py --kernel "$OUT/kernel" --monitor "$MONITOR" --case threads --case rotate --case timeout --case pipeline --rootfs "$ALPINE"
```

本批没有变更硬件后端入口。KVM/WHPX 实机回放在后端接管前补齐。原生对照、完整 gVisor、Firefox 与五端产品放行归 R7。下一批沿 [已接受陷入](../../crates/trames-session/src/process_lifecycle_completion.rs) 检查未提交 CPU 结果、策略和记账的唯一所有者。资源型 I/O 仍需在目标 4 收口。目标 5 尚未验收。
