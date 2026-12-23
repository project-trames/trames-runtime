# R1 第二批 · 已退休指令与未完成内核操作

2026-12-20 · [原生执行计划](../roadmap/common-kernel-native-execution-20261220.md)目标 4 部分通过。Runtime 父提交 `71a9762e`，代码与本记录同提交。五端从 iPad `20547070`、Mac `3d2c3f7`、Windows `bc45c38`、Android `eb3a1fe`、Linux `4759e6d` 起配对，原引用都为该父提交。分支为 `feat/kernelv2`。

## 哪些工作只能做一次

任务执行完 SVC 时 PC 已经前移。内核可以因缺页、等待原始地址空间、停止或等待其他任务而暂停。指令数在引擎返回时结算。系统调用在真正完成、进入 Linux 等待或退出时按原语义结算。内部接续沿用同一次入口。真正的系统调用重启重新检查策略。Linux 行为沿用已有信号、seccomp 和等待规则，本批以相同执行路径上的反例验证，未追加原生差分。

在父提交上加断言，七项中四项失败。

* `additive_custody_wait_keeps_arguments_and_frees_the_only_cpu_slot` 的指令流包含同伴 1 条、原任务 6 条。等待原任务写入权后合计为 8 条。保存结果的一条路径没有同步单独的已记账标志。
* `futex2_page_wait_releases_the_only_slot_and_retains_input_through_source_return`、`legacy_futex_page_wait_releases_the_only_slot_before_registration`、`sleep_page_wait_keeps_the_original_seconds_across_source_return` 在读入前半段后缺页。此时更改前半段并发布仅拒绝该调用的新过滤器。旧路径交还了已读参数，却遗漏入口决定，恢复后保留了未消费的参数。改后继续读剩余部分，每次提交 1 个调用。对新调用、任务或寄存器变化继续按当前策略处理。
* 原有的已接收陷入关闭、同伴交接、入口寄存器匹配三项在改前就通过。不能用这三项单独推断所有等待都正确。

## 权威状态和删除点

| 时机 | 实际调用者与责任 |
|---|---|
| 派发、暂停和下一次运行 | [Process](../../crates/trames-session/src/process.rs)、[Job](../../crates/trames-session/src/run_queue.rs)、[Done](../../crates/trames-session/src/workers.rs) 和根任务 Continuation 移交同一份不可克隆的 [Entry](../../crates/trames-session/src/entry.rs)。[publish](../../crates/trames-session/src/process_return.rs) 交还整个入口，移除 Published 单独交还 outcome 以及旧决定非空才覆盖的逻辑。跨运行恢复沿用根任务 seccomp 重新绑定 |
| 执行与等待 | 仅新执行的指令消耗额度，已有 SVC 或故障无需再申请用户指令额度。解释器保留精确预算，原生函数体仍需自己的执行额度。删除 pending_accounted、pending_cpu、pending_entry、seccomp_entry、restart_wait 的独立交接和 resumed_policy 参数。延迟参数读取使用已有盒装状态，正常调用没有新增分配、锁或宿主请求 |
| 策略和重启 | [公共分派](../../crates/trames-session/src/syscall_dispatch.rs) 在释放寄存器前保存进入等待的决定。恢复时以原任务、PC、号和六个实参检查决定并消费。入口变化时丢弃旧参数。停止后的睡眠重启保留绝对截止时间，经新入口重新检查。系统调用结束、任务退休及退出释放残留资源 |
| 原始资源与 exec | 检查点仅标明处理入口还是后台维护，移除第二个可写的 SliceOutcome。后台维护不消费已接收的入口。[原始任务分派](../../crates/trames-session/src/process_lifecycle_dispatch.rs) 使用原陷入，避免构造替代 SVC 或清空刚重新挂起的状态。[exec](../../crates/trames-session/src/process_lifecycle_exec.rs) 等待对端退出时保留原入口，准备失败或替换时才计数 |

## 验证与边界


* [Host 测试](../../crates/trames-session/src/workers/tests.rs)先在原执行路径确认上述 4 个失败，改后定向 11 项全过。覆盖预算最后一条 SVC、停止重启穿过维护和关闭、改号、改 PC、逐一改变六个实参及更换任务。扩展回归 **350 通过、0 失败、3 忽略**。忽略项为手工队列、GPU 和原生函数计时。覆盖队列、任务生命周期、信号、exec、取消、跨执行槽移交和过滤规则。执行边界检查通过，检查器改为核对两个入口的完整调用参数，容许 rustfmt 调整末尾逗号，并禁止已删独立字段重新进入生产路径。
* Apple Silicon Hosted、Linux x86_64 KVM 与 Session 交叉检查、x86_64 无宿主标准库目标及 AArch64 正式 Guest 构建通过。四核 4096 MiB 配置，沿用首批工具链、R0 签名监视器和原线程 ELF。Guest kernel SHA-256 为 `b1dc36224517871550823702cc99bcf97bf79b263fd700847c151943b69a0da1`。静态审计覆盖 3,685,937 条指令，未发现 hypercall。静态检查不能证明实际 VM 退出次数。
* 四核 HVF 使用测试脚本默认打包内存，无采样探针。threads、timeout、rotate 均如期返回 37，readonly 和 unmap 均为预期的 139。Alpine 管道检查通过。最初生命周期筛选缺少 shell- 前缀，工具拒绝未知用例，改用完整默认集合后通过 50/50（含 pidfd、调度、子进程和替换）。未改变硬件入口。尚未独立强制触发带跟踪的 exec 等待对端场景，相关计数改动为控制流审查加已有 exec 回归，后续在 R5 的跟踪回放补测。KVM、WHPX 实机回放在后端接管前补。

### 同机成本

[原始成对记录](common-kernel-r1-entry-hvf-20261220.csv)以 Session 的 ns 字段计算，表内单位毫秒。前后分别为父提交和本批。逐对交替启动顺序。第 2 组先运行待测侧，另用旧镜像两侧自比。超时竞争使用 timeout 的 512 波。每次均检验返回码、标准流和四核报告，840 次没有失败。P95 使用最近秩。空字段表示首组未另存事件计数。

| 组与用例 | 前中位数 | 后中位数 | 后减前的成对中位数 | 前 P95 | 后 P95 | 后较慢 |
|---|---:|---:|---:|---:|---:|---:|
| 1 threads | 10.6245 | 10.562 | −0.0535 | 10.948 | 10.873 | 24/60 |
| 1 timeout512 | 18.597 | 18.652 | +0.0385 | 18.968 | 19.103 | 33/60 |
| 1 rotate | 22.5295 | 24.9075 | +0.782 | 28.221 | 29.461 | 35/60 |
| 2 rotate | 23.3055 | 23.013 | −0.0535 | 28.818 | 28.319 | 59/120 |
| 2 rotate 旧镜像自比 | 24.0925 | 23.879 | −0.0015 | 28.620 | 28.921 | 59/120 |

第一组的 rotate 偏慢没有在第二组重复。第二组前后抢占次数中位数为 326.5 和 323.5，idle 事件为 112.5 和 114。整次 Session 时间和事件数无法分离内核、用户与空闲核时。此处仅证明消除了已复现的重复工作，保留超时尾部和抢占波动供 R4 核验。应用收益、原生对照和产品放行仍归 R7。

### 复现

首条在 iPad 工程运行。其余在 Runtime 下执行，使用已有 Linux sysroot、交叉工具和签名监视器。

```sh
cargo test --locked --offline -p trames-core --test kernel-conformance -- run_queue:: process::completion_tests:: process::lifecycle:: process::dispatch_tests:: process::seccomp:: workers::tests:: workers::uring_tests:: seccomp_ exec_ ptrace_ stop_wait accepted_ process::vm:: pending_ clock_sleep
cargo check --locked --offline --release --target x86_64-unknown-linux-gnu -p trames-kvm -p trames-session --features trames-session/guest-amd64
cargo check --locked --offline -p trames-session --no-default-features --target x86_64-unknown-none --features guest-amd64
CARGO_NET_OFFLINE=true python3 -B scripts/check-execution-boundaries.py
python3 -B tests/abi/guest/arm_session.py "$OUT" --product --cpus 4 --memory-mib 4096
python3 -B tests/abi/guest/arm_session_smp.py --kernel "$OUT/kernel" --monitor "$MONITOR" --case threads --case timeout --case rotate --case pipeline --case readonly --case unmap --rootfs "$ALPINE"
python3 -B tests/abi/guest/session_lifecycle.py "$ALPINE" --kernel "$OUT/kernel" --monitor "$MONITOR"
```

**下一项**　从 PendingIo、IoCall、Process 的交接检查资源等待。回放换 fd、信号、取消、重新绑定和最后一次释放。保留已验证的 Linux 规则和跨进程复制进度。目标 5 的执行器依赖还在。
