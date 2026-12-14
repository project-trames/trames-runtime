# Guest 私有匿名映射与缺页计时

[通用内核计划](../roadmap/trames-kernel-tramix-20261213.md#guest-内核同步与互斥锁) · 2026-12-14

## 映射与访问

Runtime `58f4b899`。Hosted 与 Guest 共用 mmap 标志、长度、保护位、地址校验及 munmap、mprotect、MADV_DONTNEED 参数处理。Hosted 继续执行资源限制、文件查找和地址放置。amd64 测试镜像扩大到 4 MiB，后 2 MiB 构成 512 个 4 KiB 帧的预授权池。虚拟地址 2–4 MiB 由 Guest 自行管理，4–6 MiB 是仅内核可访问的物理页别名。启动器与镜像须配套重建。

- 未触页只保留映射信息。首次读可以共享只读零页，直接写或读后写分配私有帧。普通 CPU 缺页和内核用户缓冲区访问复用准入规则。
- 回收前先撤销叶表项并在本 CPU 失效，复用前经内核别名清零。PROT_NONE 保留私有内容，MADV_DONTNEED 释放内容并保留映射。
- 线程可在匿名栈执行，也能从改成 RX 的匿名代码调用 sched_yield 并在同页恢复。取消了原先只允许在 ELF 固定窗口返回的断言，仍检查用户态返回现场，CPU 按页表执行权限取指。
- 连续 futex 交接暴露了一个错误。唤醒者可能先进入下一次等待，此时对方尚未消费上一次结果。调度器现允许两个不同线程分别拥有等待记录与待取结果，仍禁止覆盖未消费的完成记录。

## 验证

同一个 `guest-init`（SHA-256 `4114bc2d7ba4a33bfd938c14a0822f1cbcbe4b6379acf96c15bfca5982fbccea`）在原生 Linux、KVM 与 WHPX 验证了长度取整、共享零页隔离、权限收回与恢复、丢弃、部分解除映射、固定地址冲突与重用、线程栈与可执行页。输出与 [上一版](common-kernel-guest-init-20261214.md) 相同，退出码 37。两个后端的 A、B 均通过 CPU 负例，依次得到只读页写入 7、解除映射后读取 4、读取内核别名 5、不可执行页取指 21。拒绝访问目前以诊断 OUT 结束，尚未投递 Linux 信号。

[中断与寄存器组](common-kernel-guest-avx-20261214.md) 在 KVM 与 WHPX 各通过基线 10 次，WHPX 通过 AVX 10 次，WSL2 内 KVM 通过 AVX 6 次。各组另有两次栈保护和一次损坏向量负例。macOS、Linux 各通过 32 项执行层测试、27 项 Linux 映射测试、68 项内存测试和严格 Clippy。另在 macOS 打开 guest-amd64 通过 27 项 Linux 映射测试。两个发布构建专用计时项按原配置忽略。裸机 AArch64 与 amd64 链接、指令检查通过。iOS 核心库和 Android 解释器、JIT 编译检查均通过。

## 计时

下表单位为 ns。每次启动先用满整个池，接着解除并重建十次。每轮 256 页先读再写，另 256 页直接写，最后在 512 页逐页核对并改写。数值含用户循环开销。首轮使用新帧，后十轮对各阶段的每页均值取中位数。futex 使用同地址空间私有键，预热一次后取 32 次往返的平均值。A、B 交错启动，各取五次启动的中位数。每次启动只有最后的 OUT 返回测试进程，具体硬件和 hypervisor 内部事件未计数。

| 后端与内核 | 首轮读 | 首轮读后写 | 首轮直接写 | 重建后读 | 重建后读后写 | 重建后直接写 | 驻留核对与改写 | futex 往返 |
|---|---:|---:|---:|---:|---:|---:|---:|---:|
| WHPX 整数 | 514 | 6020 | 5953 | 408 | 493 | 544 | 5.35 | 1877 |
| WHPX SSE2 | 539 | 6010 | 5956 | 439 | 536 | 590 | 5.21 | 2062 |
| KVM 整数 | 612 | 6116 | 5860 | 539 | 1044 | 1095 | 18.96 | 3160 |
| KVM SSE2 | 746 | 6126 | 5951 | 674 | 1206 | 1248 | 18.99 | 3739 |

两台机器硬件不同。首轮写入均明显慢于复用，不能仅凭这组时间归因于某一层。未测量并发回收、跨核失效、文件映射、发行版或浏览器。

在 Runtime 根目录构建，按 [启动验证](common-kernel-guest-boot-20261214.md) 编译对应的启动器，执行以下步骤。Windows 上省略 `--native` 和它的参数，将启动器换为 whpx.exe。

```sh
python3 tests/abi/guest/build.py --memory
python3 tests/abi/guest/build.py --memory --simd
python3 tests/abi/guest/memory.py --native target/x86_64-unknown-none/release/guest-memory ./kvm target/x86_64-unknown-none/release/memory.ram target/guest-sse/release/memory.ram
python3 tests/abi/guest/memory.py --log docs/validation/common-kernel-guest-memory-20261214/whpx.jsonl
python3 tests/abi/guest/memory.py --log docs/validation/common-kernel-guest-memory-20261214/kvm.jsonl
```

原始记录每行包含构建、宿主运行时间（ns）、宿主 TSC 增量和 45 个用户 TSC 增量。以宿主同一段的时钟比率换算。原生 Linux 用于检查程序独立运行和记录完整性。
