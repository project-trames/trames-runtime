# R1 第三批 · 跨任务交接保留原 I/O

2026-12-20 · [计划](../roadmap/common-kernel-native-execution-20261220.md)目标 4 部分通过。Runtime 父提交 `9dcd4583`。代码、验证记录和计时原始值同提交。五端在 `feat/kernelv2` 的起点为 iPad `fcf7ed02`、Mac `a3d6b86`、Android `b2eceaa`、Windows `8e46e57`、Linux `0e4cee1`，均引用该父提交。

## 已经接受的操作归谁

Linux 任务提交的 I/O 在等待期间可以跨执行槽，已取得的打开文件描述、已导入的参数和已发生的副作用随操作存活。新执行槽只能重新登记通知。信号导致真正的用户态重启时，仍按原 Linux 入口规则重新进入。以下反例针对内部暂停后恢复，不扩展为任意系统调用下并发 close 的结果保证。

| 反例与修改前的观察 | 修改后在原调用者核对 |
|---|---|
| 父提交的 [ppoll 测试](../../crates/trames-session/src/process/tests.rs)首次派发找不到已接受的 poll。第一版修复仍在 Process 保留 Blocked | 改写用户数组和超时，复用原 fd，写入替代管道。连续两次派发都持有同一份等待和截止时间，旧通知已消失，只有原管道能满足等待。离开任务的等待不在任务内留第二份状态。最后释放读端产生 EPIPE |
| [TCP 跨轮读](../../crates/trames-session/src/run_queue.rs)在只保活 TCP 的中间版中，原 fd 换成有数据的管道后丢失原等待 | 同一打开对象、传输租约、实时状态标志和已建立的超时随任务移动。回环对端的字节由原读取得，管道里的字节保留。最后一次引用释放后对端收到 EOF |
| [FIFO openat 和 openat2](../../crates/trames-linux/src/direct/tests.rs)在中间版中脱离唤醒目标就释放了隐藏读端。非阻塞写端报 ENXIO | 保存原 FifoOpen。篡改路径不影响已接受的打开，写端能在目标更换期间出现。完成时才发布原编号。取消时释放端点，旧用例仍核对替代 fd 存活 |
| [映射关闭](../../crates/trames-session/src/process/tests.rs)用与最后一次映射关闭相同的 FilePending 构造挂起结果。中间版给已完成修改的 munmap 再排一次 syscall | 两轮派发均只移交关闭请求，注入 EIO 后同一结果只被消费一次。此项验证派发，不覆盖所有实际映射撤销竞态 |

[Linux I/O](../../crates/trames-linux/src/direct/accepted.rs)持有按值转移的 IoCall 和 IoResources。[任务](../../crates/trames-session/src/process_dispatch.rs)与 [Job](../../crates/trames-session/src/run_queue/control.rs) 移动已导入的文件、锁、消息、套接字、poll、AIO、Binder 和 io_uring 请求。已经开始的跨 mm 事务直接保留原 PendingIo。离开执行槽再回来，通过原对象订阅并复查就绪条件。真实进程退出由原终结者完成清理。映射、任务创建和 exec 的首次结构操作保留专用准入。

删除独立的 Job.retry、Done.transfer、保活后按数字重新查找 TCP 的 tcp_liveness、按字段复制的 saved_call 以及已接受字节请求丢失文件的无类型检查点。原 [worker](../../crates/trames-session/src/workers.rs) 每次恢复已绑定请求都先准备一次备用 IoCall，现直接消费绑定的请求，普通唤醒的备用构造由 1 降为 0。只有进入检查点需要恢复寄存器参数。此为调用图核对。没有添加额外锁、线程和宿主调用。保留原 VFS 专属的本地消息、文件和套接字操作、信号处理需要的短时引用、文件所有者专用的锁租约和仅解释器一致性测试使用的 joined 入口。它们没有第二个完成权。

## 验证与边界

* 在 Apple Silicon 根工作区执行 `cargo test --locked --offline -p trames-core --test kernel-conformance -- run_queue:: process::completion_tests:: process::lifecycle:: process::dispatch_tests:: workers::tests:: process::socket_wait:: process::file_io:: process::exit:: process::vm:: retained_ armed_ poll_ ppoll_ epoll_ deadline_ blocked_ accepted_ suspended_ parked_ flock_ record_lock proc_read _fd_ process_vm io_uring uring_ _aio_ binder_ _byte_ _pipe_ _socket_ _tcp_ timerfd_ mapping_ _fifo_ _open_ exit_ _exec_`。379 通过，3 个手工计时跳过。Runtime 内 `cargo test --locked --offline -p trames-linux --lib -- direct::` 446 通过，1 个手工计时跳过。原有供应商警告仍在。
* Linux x86_64 KVM / Session release 交叉构建、x86_64 无宿主标准库 Session、Apple Hosted 测试、执行边界与 Session 检查通过。公共源码审计 1,223 个文件，0 处 std 引用。AArch64 四核 4096 MiB 的正式镜像由 `tests/abi/guest/arm_session.py DIR --product --cpus 4 --memory-mib 4096` 构建。沿用第二批的工具链、Cargo.lock 和 R0 签名监视器。镜像 SHA-256 为 `5785f68709fce012a74176fba664331d8ff8d5d3fdea5f916f3313c5724fadbc`。静态审计 3,686,376 条指令无 hypercall，实际 VM 退出未测。
* HVF 在最终镜像运行 `arm_session_smp.py` 的 threads、timeout、rights、pipeline 和 `session_lifecycle.py` 的 shell-offset、shell-background、shell-replace。7 项符合各自预期。完整 Linux 原生差分、KVM 与 WHPX 实跑仍须在相应后端接管时补，当前未更换后端。

## 同输入交错启动

Apple M6、12 个逻辑 CPU、24 GiB、macOS 27.0.1，低电量模式关闭。未固定宿主调度亲和性。无附加探针。使用 [配对脚本](../../tests/abi/guest/session_io_pairs.py) 和[原始值](common-kernel-r1-io-hvf-20261220.csv)。每对改变首发版本。先用父版自比 30 对，再对比 60 对。两组 p95 略高且管道有次序效应，复测 120 对。总计 840 次启动，0 失败。所有数值为完整 Session 毫秒，Δ 是逐对后减前的差值。分位数取升序向上取整的位次。

| 负载 | 对数 | 前 / 后中位 | 前 / 后 p95 | 前 / 后 p99 | 前 / 后最长 | Δ 中位 | Δ p95 |
|---|---:|---|---|---|---|---:|---:|
| rights 自比 | 30 | 4.353 / 4.3925 | 4.927 / 4.764 | 5.158 / 4.972 | 5.158 / 4.972 | +0.0085 | +0.4240 |
| rights  | 60 | 4.436 / 4.418 | 4.561 / 4.609 | 4.678 / 4.848 | 4.678 / 4.848 | +0.0150 | +0.2090 |
| rights 复测 | 120 | 4.4645 / 4.4695 | 4.634 / 4.67 | 4.681 / 4.788 | 4.694 / 5.361 | +0.0070 | +0.1980 |
| pipeline 自比 | 30 | 28.3235 / 28.2145 | 28.683 / 29.238 | 29.597 / 29.25 | 29.597 / 29.25 | -0.0375 | +1.2190 |
| pipeline  | 60 | 29.472 / 29.2745 | 29.958 / 30.153 | 30.177 / 31.687 | 30.177 / 31.687 | -0.2170 | +0.7100 |
| pipeline 复测 | 120 | 29.722 / 29.483 | 31.516 / 32.083 | 52.914 / 38.772 | 117.596 / 83.211 | -0.1790 | +0.9600 |

`rights` 每次 4 个子进程各完成 128 轮文件描述符传输，覆盖丢弃、只读字节和重复 MSG_PEEK 后接收。输入 SHA-256 为 `ea1764958b0b48b9e12e788f82bd9cb6c1d636085e7be67a096526ca3c915ed8`。`pipeline` 每次 8 条 Alpine 管道，精确核对 36 字节输出，启动输入为 `869e515a0ee4d1a78a34a27f5c6d9c96cda64adef7775b1160c48f1b98b72d44`。rootfs 为 `eaba4c90ec1fa3b6a62e35bcd1d1746921e07d7c6fea8346371fff2cab50165e`。

```sh
python3 -B tests/abi/guest/session_io_pairs.py --before "$OLD" --after "$NEW" \
  --monitor "$MONITOR" --rootfs "$ALPINE" --pairs 60 --csv pairs.csv
```

复测按父版先发 / 后发分开，rights 的 Δ 为 +0.044 / −0.0265 ms，pipeline 为 +0.174 / −0.445 ms。两轮 p95 偏高，配对中位随顺序变号，自比也有波动。保留尾部疑点，没有证明提速、等效或稳定退化。未测 K/U/idle、被停调时间、真实重新绑定次数和 Hosted 性能。这些完整 Session 负载并非每次必然遇到跨轮暂停。R4 的交接轨迹补按原因归因，R7 补原生与部署对照。浏览器在 R1 阶段复验时使用固定页面。

## 下一项

沿创建、运行、原对象借用、检查点、取消、exec 与退休核对寄存器所有权。当前[派发](../../crates/trames-session/src/process_dispatch.rs)与映射等交接仍会用默认 CPU 填充原位置。按同一任务的实际持有者与实际构造次数验证，之后继续处理执行器与地址空间接口。
