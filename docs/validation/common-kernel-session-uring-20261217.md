# 原 Session 接管 io_uring 与旧实现清理

[通用内核计划](../roadmap/hosted-kernel-nostd-20261216.md) · 第 397 批 · 2026-12-17 · 代码提交 `04feec5b`

## 迁移结果

原 Session 在真实虚拟机里运行两份静态 Linux 用户程序。两种架构都由用户态执行 setup、register 和 enter，父进程通过 fork 传递真实的环。旧 ARM64 专用镜像曾在 EL1 构造九个描述符并注入队列状态，普通启动未启用这个入口。现在删除该入口和对应实现。其他子系统仍有旧镜像代码，产品默认部署方式和磁盘格式保持不变。

| 范围 | 两端共用的实现与适配 | 清理及行为变化 |
|---|---|---|
| 请求、取消、等待和资源 | 原 [Linux 调用层](../../crates/trames-linux/src/uring.rs)、[直接执行](../../crates/trames-linux/src/direct/uring.rs)、[执行引擎](../../crates/trames-kernel-files/src/uring/execution.rs)及 [VFS](../../crates/trames-vfs/src/uring.rs)。Guest 使用原 Session 的任务、页和存储设备 | 删除 [旧实现的九个文件](https://github.com/project-trames/trames-runtime/tree/829a37fa9dd5ed0467e5d172e63924bed7150bec/guest/common/uring)、专用编译开关和旧描述符、等待、退出分支 |
| 提供缓冲区 | [缓冲区组](../../crates/trames-kernel-files/src/uring/buffers.rs)归环持有。普通和增量组均按当前请求的地址空间解析数据指针。请求调度、任务取消、固定页生命周期仍检查各自的所有权 | 删除按注册者地址空间拒绝跨进程提供或选择缓冲区的判断。覆盖子进程追加、父子交替消费、私有写时复制和缺失映射错误 |
| 文件身份和映射 | [匿名描述符](../../crates/trames-vfs/src/events.rs)持有环，[内部存储](../../crates/trames-vfs/src/mapped.rs)保留共享预算、逐页准入、等待恢复和取消回收。[映射](../../crates/trames-vfs/src/uring/provided.rs)引用原打开对象 | 删除旧 ARM64 的 address/pin.rs 和 address/ring.rs 及相关映射分支。修复内部 memfd 导致的普通文件模式、可定位、受 RLIMIT_FSIZE 约束和映射缺名。fd 复用后旧映射仍指向原对象 |
| 用户程序和测试 | [原 ABI 程序](../../tests/abi/guest/arm_uring.c)及[队列与冷盘程序](../../tests/abi/guest/arm_ring_pages.c)共用测试逻辑。架构差异限于入口、调用号、信号返回、结构布局和打开标志 | 去掉测试内核注入。用真实管道写入、无效 fd 和完成队列回绕，验证 eventfd、epoll、映射别名、丢弃、SIGBUS 以及父进程关闭后的访问 |

## 验证证据

两份程序在原生 ARM64 Linux 7.0.0-44-generic 上无参数运行均返回 0。包括 1 字节文件大小软限制下创建环、九个环的继承、32,768 项提交和增量缓冲区。原生对照未跑冷盘阶段。amd64 的原生 PVE 6.14.8-2 首轮在 enter 组合标志断言处停止，未作为通过基准。保留 Linux 7.0 对照的断言。首次移植 amd64 测试时还发现 O_DIRECT 与 O_DIRECTORY 取值和 ARM64 相反，已修正用户程序的输入和 F_GETFL 预期。

四个后端均配置 4 个 vCPU 和 512 MiB 内存。每组含独立 ABI 与继承启动各一次，以及同一块盘上的 write、pairs、read、create、open、names、socket、verify、args 和 enter 十次启动。表中时长为监控器报告的单次 Session 时间，包含用户程序及调度，不作为性能回归或浏览器帧率结论。

| 后端 | 严格通过 | ABI | 继承 | 说明 |
|---|---:|---:|---:|---|
| ARM64 HVF | 12/12 | 68 ms | 743 ms | 同一组最终 ELF |
| ARM64 嵌套 KVM | 12/12 | 726 ms | 8,274 ms | 同上 |
| amd64 KVM | 12/12 | 562 ms | 5,083 ms | 合并同一内核各轮结果，复测了受影响的 ABI、继承、读写、管道、创建及打开 |
| amd64 WHPX | 11/12 | 203 ms | 1,857 ms | write 返回 95，后九次从同一磁盘重开成功 |

Windows 私有盘的[对象创建](../../crates/trames-vfs/src/storage/native_store.rs)使用稀疏文件。[平台实现](../../crates/trames-platform/src/windows/memory.rs)拒绝对稀疏文件承诺无法保证的物理预留，见[既有边界](windows-memory-vulkan-repairs-20261207.md)。六次独立新盘均观察到第 2 项 KEEP_SIZE 返回 -95，后五项返回 -125。最终程序额外确认普通 fallocate 也返回 -95、文件长度未变、仅重新提交取消的后五项后同步和截断成功，溢出测试仍按预期取消，冷启读取的 12,345 字节一致。此时程序明确返回 95，严格运行器报告失败。Windows 物理预留仍待解决。

macOS 和 Linux 的三组定向库测试各通过 201 项，文件层 34、Linux 层 164、VFS 3，各跳过 1 项手动计时。两个 no_std Session 镜像完成构建和指令检查。清理后的旧 ARM64 镜像另在 HVF 和 KVM 通过标量、SIMD 两种启动和双核运行线程用例。

## 复现与边界

在 Runtime 根目录执行。使用与[第 396 批](common-kernel-session-install-20261217.md)磁盘协议配套的监控器。指定 --amd64 可构建另一架构。运行器按内核 ELF 自动选择目标，也可以用 --probe 和 --abi 指定两份预编译程序。跨机执行时用 --images 代替 --monitor，将 write 镜像用 --init-disk 启动，后九次使用 --disk 重开同一卷。

```sh
cargo test --offline --locked -p trames-kernel-files -p trames-linux -p trames-vfs --lib -- uring::
python3 -B tests/abi/guest/arm_session.py target/session-uring --cpus 4
python3 -B tests/abi/guest/arm_ring_pages.py --kernel target/session-uring/kernel --monitor "$MONITOR"
```

旧镜像内部的强制位置、注入状态、存储交接计数和寄存器覆写实验仍可在历史版本复查。本次用有符号偏移溢出触发 EFBIG 和链接取消，未复现旧盘固定 1 MiB 上限下的 ENOSPC，真实空间耗尽需单独验证。没有重跑全量 gVisor、移动端和桌面性能验收，未证明全部 io_uring 特性或多核并发压力通过。
