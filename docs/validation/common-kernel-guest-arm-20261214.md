# AArch64 Guest 特权入口、匿名缺页和向量现场

[通用内核计划](../roadmap/trames-kernel-tramix-20261213.md#guest-内核同步与互斥锁) · 2026-12-14

## 范围与结果

Runtime `f05eb068` 提取两种架构共用的静态 ELF 装载、启动堆、链接脚本和匿名窗口选址与修改预检。`c65fcb53` 增加 AArch64 EL1 内核、EL0 测试程序、同一镜像的两种宿主运行器和计时对照。

在同一台 Apple Silicon 上分别使用 macOS 27.0.1 HVF 和 Lima 内嵌套的 Linux AArch64 KVM。每端启动 35 次，包括三种正常内核各 6 次、破坏现场的对照 1 次、两版计时各 8 次。两端均通过。Linux 还直接运行了同一份静态用户 ELF，得到相同输出 `Trames init\n` 和退出码 37。

每次启动只调用一次 `hv_vcpu_run` 或 `KVM_RUN`。正常功能测试执行 4,107 次 Linux 系统调用，处理 7 次可恢复缺页，最终以向 0x600000 写入 32 位结果的 MMIO 结束。中途没有返回宿主用户态处理器。这一计数看不到虚拟化层内部的陷入。

## 两种入口

EL1h 从物理地址 0x10000 启动，装载向量表、TTBR0 和 4 KiB 页表，开启 MMU。启动核使用带保护页的 64 KiB 内核栈。EL1 解析文件、复制段、清零 BSS、设置初始栈和用户权限，清除向量、浮点控制字和通用寄存器后通过 ERET 进入 EL0。

- A 版使用 softfloat 目标。同步异常保存 288 字节，包含 X0–X30、用户栈、ELR、SPSR、TPIDR 和对齐空间。启动清零之后内核不碰用户向量。反汇编覆盖链接后的辅助代码。
- B 版允许内核使用 SIMD。每次同步异常额外保存 528 字节，包括 Q0–Q31、FPCR、FPSR。进入 Rust 前清除浮点控制和状态，返回时恢复。两端正常运行中，按栈填充值统计，A、B 最大覆盖分别为 1,912 和 1,984 字节。高水位包括启动过程，不能用差值估算异常帧大小。
- EL0 检查系统调用前后通用寄存器、条件码、TLS、浮点控制和状态，以及向量的全部 512 字节。额外的 B 版在每次入口保存后主动清空全部向量，仍通过。仅破坏 Q31 高半部的负例在两端均被用户程序捕获，退出 99，无输出。

## 访存与权限

4 MiB 启动 RAM 中有 2 MiB 匿名窗口，分成 512 个 4 KiB 帧。EL1 在本地完成首次读共享零页、首次写分配、零页提升、权限收回与恢复、DONTNEED 和解除映射。替换有效叶项前先使其无效，完成 TLB 失效和屏障后才复用旧帧。向可执行权限转换时处理指令和数据缓存。用户程序在数据页写入返回 73 的两条指令，做缓存维护，切为 RX 后成功调用。

三种正常内核分别核对以下故障的异常类别、地址、读写位、故障状态码及用户 PC。受保护页用于 write 时还检查返回 EFAULT。

| EL0 操作 | FAR | 异常 | FSC |
| --- | --- | --- | --- |
| 读 EL1 直接映射 | 0x400000 | 数据 | 14 |
| 读 PROT_NONE 页 | 0x200000 | 数据 | 7 |
| 读已解除映射页 | 0x200000 | 数据 | 7 |
| 执行不可执行页 | 0x200000 | 指令 | 15 |
| 写已转 RX 的页 | 0x201000 | 数据 | 15 |

## 短调用开销

每端 A、B 交替启动各 8 次。每次在 EL0 用 CNTVCT_EL0 计 128 组，每组依次执行 256 次空循环、入口往返和 gettid，逐组扣除空循环后按 CNTFRQ_EL0 换算。入口往返用受启动标志控制的 SVC #1，保留完整异常帧，跳过 Linux 分派。gettid 用 SVC #0，走通用 ABI 解码和固定单任务身份查询。每行有 32,768 次调用 × 8 次启动。

表内单位均为 ns/次。中位数和最大值来自 8 次启动各自的中位数。p95、p99 来自 1,024 个批次的均值，不能表示单次调用的尾延迟。

| 后端 | 版本 | 路径 | 中位数 | 最大值 | 批均值 p95 | 批均值 p99 |
| --- | --- | --- | ---: | ---: | ---: | ---: |
| HVF | A | 空往返 | 35.48 | 35.64 | 36.30 | 53.87 |
| HVF | A | gettid | 35.97 | 35.97 | 36.78 | 60.06 |
| HVF | B | 空往返 | 69.17 | 69.17 | 72.75 | 106.12 |
| HVF | B | gettid | 69.82 | 69.99 | 72.75 | 112.63 |
| 嵌套 KVM | A | 空往返 | 35.48 | 35.48 | 40.20 | 52.73 |
| 嵌套 KVM | A | gettid | 35.97 | 35.97 | 39.06 | 71.13 |
| 嵌套 KVM | B | 空往返 | 69.17 | 69.17 | 79.92 | 248.05 |
| 嵌套 KVM | B | gettid | 69.82 | 69.82 | 76.50 | 237.79 |

在这台机器的短路径上，B 版每次 gettid 多花约 34 ns。保留两版，后续对比实际任务切换、大块复制和应用。两端共享物理 CPU，无法据此推断不同 CPU 或 Windows WHPX 的性能。

## 复现

在 Runtime 根目录运行，需两个 AArch64 裸机 Rust 目标、LLVM 工具和 Clang。

```sh
python3 -B tests/abi/guest/arm.py
python3 -B tests/abi/guest/arm.py --simd
python3 -B tests/abi/guest/arm.py --simd --negative
python3 -B tests/abi/guest/arm.py --simd --clobber
a=target/aarch64-unknown-none-softfloat/release
b=target/aarch64-unknown-none/release
set -- "$a/arm.ram" "$b/arm.ram" "$b/negative/arm.ram" "$b/clobber/arm.ram"
if [ "$(uname -s)" = Darwin ]; then
    clang -O2 -Wall -Wextra -Werror tests/abi/guest/arm.c -framework Hypervisor -o target/arm-hvf
    codesign -fs - --entitlements tests/abi/guest/hvf.plist target/arm-hvf
    python3 -B tests/abi/guest/arm_check.py --samples 8 target/arm-hvf "$@"
else
    cc -O2 -Wall -Wextra -Werror tests/abi/guest/arm.c -o target/arm-kvm
    python3 -B tests/abi/guest/arm_check.py --samples 8 --native "$a/guest-arm" target/arm-kvm "$@"
fi
```

共用逻辑回归通过启动堆两项测试、双架构无标准库链接与指令检查。amd64 KVM 和 WHPX 各通过基础运行 15 次、共享映射 12 次和内存压力 20 次。

## 仍有限制

目前只运行可信静态测试程序，输出到有界内存记录。权限负例会结束该次测试，尚未投递 Linux 信号。匿名页尚不支持仅执行权限。AArch64 只接入一个 vCPU，屏蔽异步中断，固定任务身份和物理帧池，未接入跨任务向量切换、等待与唤醒、多核失效、宿主扩缩容或暂停恢复。产品仍使用现有执行路径，尚无新版 Firefox 或 code-server 实测。
