# AArch64 Guest 管道、就绪等待与 SIGPIPE

[通用内核计划](../roadmap/trames-kernel-tramix-20261213.md#guest-内核同步与互斥锁) · 2026-12-14

## 验证范围

Runtime `41554154` 延续[上一批单 vCPU 进程模型](common-kernel-guest-arm-process-20261214.md)。在同一台 Apple Silicon 上分别使用 HVF 与 Linux 虚拟机内的 KVM，覆盖纯整数、完整向量保存、入内核后主动清空向量再恢复三种内核构建。每次使用独立虚拟机，测试卷位于临时目录。

两端共 **114 次管道验证通过**。其中原版 Alpine 3.22.6 的 BusyBox、ash 与 musl 启动 48 次，直接系统调用探针启动 66 次。按运行器输出累计创建 210 个子进程，消费 210 条退出记录，完成 126 次程序替换。所有启动均检查退出码、输出、缺失系统调用、内核栈界限和启动堆回收。

| 场景 | 每种组合 | 验证内容 |
| --- | ---: | --- |
| 原版 shell | 8 | 内建命令接 cat、归档文件接 wc、三级大小写转换、命令替换、重定向到 v4、连续 8 条管线、4 万行输出、读端提前关闭 |
| Linux ABI 对照 | 9 | 标志和原子写入、背压、SIGPIPE、超时、信号中断、SA_RESTART、ppoll 临时掩码、描述符复用、sendfile |
| 固定启动环境 | 2 | 缓冲区及描述符耗尽后的回滚和复用，exec 后只关闭标记 CLOEXEC 的写端并在读端得到 EOF |

原生 AArch64 Linux 另跑 8 组 shell 和 9 组 ABI。原生对照显式调用同一发行版的动态加载器和 BusyBox，写入改在临时目录。两个固定启动环境用例依赖 Guest 资源上限和 Guest 内的可执行路径。

## 管道与文件描述符

- 通用 `PipeData` 提供字节队列、读写端计数、就绪条件和整次写入的准入判断。Guest 在发布描述符前为整条管道预留空间。写回文件描述符对失败时撤销两个预留，释放缓冲区。先窥读再消费，只提交已复制到用户缓冲区的前缀。
- `files/pipe.rs` 将端点挂在打开对象上。dup、fork 和在途调用持有同一对象，最后一个引用释放后才通知对端。小于等于 4096 字节的写向量按总长度判断原子性。探针在容量 4096 字节的管道中预留一个字节，再写 4096 字节时得到 EAGAIN，未改变已有内容。
- `files/vectors.rs` 在受理时复制向量头，保存当前位置。写入 16 KiB 跨越多次停放和唤醒后，读端逐字节比对通过。同组线程在 readv 等待时用 dup3 替换原 fd 并修改向量，已经受理的读取仍命中原打开对象及原目标，下一次读取命中新管道。
- `files/control.rs` 复用通用状态控制。FIONBIO 影响同一打开对象的所有副本，FIOCLEX 和 FIONCLEX 只调整单个描述符。另验证 FIONREAD、fstat、F_GETPIPE_SZ、F_SETPIPE_SZ、seek 拒绝及错误用户地址。
- `files/poll.rs` 为每个等待者保存原始 fd、请求事件和绝对截止时间。管道通知与超时竞争同一登记，恢复后重新检查就绪状态。重复监听同一读端只唤醒一次，两个 pollfd 分别返回结果。临时信号掩码在返回或信号处理完成后恢复。

## 信号与资源边界

无读端时默认 SIGPIPE 可被父进程观察到。原版 ash 使用 pipefail 执行 `yes x | head -n 1`，输出一行后返回 141。直接探针覆盖处理、阻塞再解除和忽略 SIGPIPE。SIGCHLD 可中断阻塞读取和 ppoll。零进度读取根据 SA_RESTART 决定信号返回后是否重新进入原调用，已经写出的前缀不会重发。

固定启动使用上批已映射的 26.25 至 28 MiB 监督态内存作为大块内存池，共 28 个 64 KiB 块。根索引等大对象与管道共享这部分空间。每条匿名管道预留 64 KiB，缩小逻辑容量不归还预留，最后关闭后可复用。耗尽返回 ENOMEM，单进程 64 个描述符不足时返回 EMFILE。管道等待不交给宿主，也没有新增协调线程。

动态启动仍限单 vCPU、4 个同时驻留的单线程进程。pipe2 接受 O_NONBLOCK 与 O_CLOEXEC，尚未支持包模式、通知管道、命名 FIFO、通用异步文件信号或超过 64 KiB 的管道。进程信号源目前限 SIGCHLD 与 SIGPIPE。没有外部事件源时仍受固定启动的空闲检测约束。本批未接入交互终端、动态快照或产品运行路径，也未测 WHPX、Firefox、Vulkan 性能。

## 回归和复现

Apple 与 Linux 各通过 87 项 trames-kernel-files 测试、3 项启动堆测试。Apple 侧另通过该 crate 的 Clippy，构建并检查 6 种 ARM 内核及 amd64 的整数和 SSE2 init 镜像。amd64 本轮仅检查构建。两端通过 66 次进程回归、90 次只读应用运行、6 次只读边界和 84 次异常启动拒绝、168 次持久化应用启动、12 次文件探针与读回、42 组异步存储等待及对应读回。静态双核调度、定时、抢占、内存回收和向量损坏对照通过，生成 24 份同构建快照，本地和跨后端共恢复 48 次。

在 Runtime 根目录沿用[存储卷构建步骤](common-kernel-guest-arm-store-20261214.md#复现)的 runner、rootfs、native、a 和 b 变量。重新构建镜像，原生模式只使用可信验收包。

```sh
cargo test --locked -p trames-kernel-files
rustc --edition=2021 --test guest/common/arena.rs -o target/arena-tests && target/arena-tests
clang --target=aarch64-linux-gnu -Wall -Wextra -Werror -O2 -ffreestanding -fno-stack-protector -fpie -c tests/abi/guest/arm_pipe.c -o target/pipe.o && "$(rustc --print target-libdir)/../bin/rust-lld" -flavor gnu -m aarch64elf -z max-page-size=4096 -pie --dynamic-linker /lib/ld-musl-aarch64.so.1 target/pipe.o -o target/pipe-probe
python3 -B tests/abi/guest/arm_pipe.py $native "$runner" "$rootfs" target/pipe-probe \
    "$a/arm.ram" "$b/arm.ram" "$b/clobber/arm.ram"
```
