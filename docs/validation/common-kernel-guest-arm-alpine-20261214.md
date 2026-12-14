# AArch64 Guest 首次运行 Alpine shell

[通用内核计划](../roadmap/trames-kernel-tramix-20261213.md#guest-内核同步与互斥锁) · 2026-12-14

## 测试范围

Runtime `71c9c7cc`。从产品验收用的 Alpine 3.22.6 根文件系统读取 `/bin/sh` 指向的 BusyBox 及其 ELF 解释器。没有改写程序、替换 libc 或在宿主解释脚本。

| 文件 | 字节数 | SHA-256 |
| --- | ---: | --- |
| /bin/busybox | 919304 | `da988cc7d4ab9d83f1798f6e92cf4aa0ba5b0b8fd2bae5f1c7bd3f882a569c81` |
| /lib/ld-musl-aarch64.so.1 | 723480 | `b5afeb0dcc9e22e92f1088566b0d1c1562ef567a4abebaf4b0fd14000800b8ed` |

运行器只准备启动文件、参数、环境、输入字节、初始时间与 16 字节随机数。EL1 在进入 EL0 前用通用 ELF 解析器校验两个 PIE、匹配 PT_INTERP、检查用户范围和权限、分配物理页、复制文件并清零 BSS。EL1 生成用户栈及辅助向量，首先进入 musl 的入口，由 musl 完成重定位和只读保护。新增程序堆、初始用户命名空间的身份操作、信号动作和掩码控制、标准输入、向量输出及启动流的 ppoll。信号控制复用通用内核的 ControlOperation，尚未接入用户信号递送。

## 结果

原生 AArch64 Linux 使用同一对二进制文件，由目标 musl 显式启动程序。HVF 和嵌套 KVM 各用整数、完整向量保存、保存后主动清空向量三个内核版本。每个用例单独启动新虚拟机。原生 6 次和 Guest 36 次逐字节匹配预期输出，退出码一致。Guest 运行器只接受终止 MMIO，其他用户态虚拟机退出会导致验证失败。

| 用例 | 核对内容 | Guest 系统调用次数 |
| --- | --- | ---: |
| sh -c | 变量、带空格的实参、算术输出 42、退出 37 | 25 |
| sh -s | 从标准输入读取跨多页脚本，printf 参数与循环累加 24 | 37 |
| read | 逐行读取，保留最后一个字段中的空格，正确结束于 EOF | 87 |
| loop | 循环 100 次，使用条件和 case 校验 5050 | 25 |
| busybox printf | 输出带前导零的数字和字符串 | 11 |
| busybox sleep | 请求 10 ms，验证退出和总时长下限 | 9 |

四个 shell 用例均观察到 `getcwd`、`newfstatat` 和 `uname` 返回 ENOSYS。BusyBox 在这些测试中能够继续执行。两个直接调用的 applet 未观察到 ENOSYS。验证脚本会拒绝超出这三个编号的缺失调用。脚本初次验证曾发现 printf 缺行，原因是 musl 走 writev。现在同时校验输出和退出状态。

每个版本、后端另有 6 个拒绝用例，共 36 次。文件超限、解释器路径不符、解释器架构不符、缺少参数字符串、输入超限及可写可执行段均在用户系统调用前终止。六种镜像通过指令检查。两端原有的静态 ELF、权限、抢占、并发、定时等待、持锁暂停、物理区间回收和 48 次同端及跨端快照恢复回归均通过。这些快照覆盖静态测试程序。

## 计时边界

从首次进入虚拟 CPU 到终止 MMIO，包含 Guest 引导、首次映射、装载、动态链接、脚本执行和退出，排除读取根文件系统、组装镜像与创建 VM。四个 shell 用例在每个后端合计 12 次，HVF 为 0.282–1.358 ms，嵌套 KVM 为 34.399–35.953 ms。每种配置只采一次，暂不依此评判 SIMD 或后端优劣。合并启动阶段的指令缓存失效后，嵌套 KVM 仍在约 35 ms，差距未归因。实测 EL1 栈高水位为 5,176 或 5,224 字节，短 writev 已避开 16 KiB 的最大向量缓冲。

## 复现

在 Runtime 根目录按[ARM 入口验证](common-kernel-guest-arm-20261214.md)生成镜像和本机运行器。Linux 运行器用 `gcc -pthread -Wall -Wextra -Werror -O2 tests/abi/guest/arm.c -o target/arm-kvm` 构建。指定可信的产品验收包。

```sh
rootfs=../apps/ios/Trames/GuestVulkan/acceptance/alpine-minirootfs.tar.gz
a=target/aarch64-unknown-none-softfloat/release
b=target/aarch64-unknown-none/release
python3 -B tests/abi/guest/arm_alpine.py target/arm-hvf "$rootfs" "$a/arm.ram" "$b/arm.ram" "$b/clobber/arm.ram"
# AArch64 Linux
python3 -B tests/abi/guest/arm_alpine.py --native target/arm-kvm "$rootfs" "$a/arm.ram" "$b/arm.ram" "$b/clobber/arm.ram"
```

当前动态启动只使用一颗 vCPU、2 MiB 用户映射区、两个各 1 MiB 的文件输入槽，最多 128 个参数与环境字符串共 4 KiB。预置标准输入最多 64 KiB，输出记录共 4,092 字节。没有持久化根文件系统、交互 TTY、子进程执行外部命令、作业控制或通用文件描述符生命周期。该结果尚未覆盖 Windows WHPX、桌面程序或 Firefox 性能。
