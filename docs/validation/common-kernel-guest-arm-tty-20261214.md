# AArch64 Guest 交互终端、进程组和信号

[通用内核计划](../roadmap/trames-kernel-tramix-20261213.md#guest-内核同步与互斥锁) · 2026-12-14

## 结果

Runtime `5f795f6b` 在 Apple Silicon 的 HVF 与本机 Linux 虚拟机的嵌套 KVM 中，分别验证纯整数、保存完整向量、主动破坏向量后恢复三种内核。交互测试使用原版 Alpine 3.22.6 的 BusyBox 和 musl。输入随程序输出逐步发送，启动时 stdin 长度为零。

两端共 **18 次交互启动通过**，创建和回收子进程各 66 次，完成 36 次 exec。18 份报告均无缺失系统调用、未处理异常和启动堆泄漏，64 KiB 内核栈最高使用 21,840 字节。6 次可写启动均额外冷启动读回了相同内容。原生 AArch64 Linux 另用 PTY 跑同一个 ABI 探针及同一组交互步骤，退出码分别为 0 和 37。

| 每种后端及内核组合 | 验证内容 |
| --- | --- |
| 交互 shell | 等待提示符，分次键入、退格纠错，读归档文件，运行管道，连续输出 5000 个字符。前台 cat 经 Ctrl+Z 暂停，jobs 显示 Stopped，fg 恢复并继续读写。Ctrl+C 打断 cat 和请求睡眠 10 秒的程序，两次得到 130 |
| 直接系统调用 | 终端属性和窗口尺寸、队列长度、非阻塞、ppoll 超时和唤醒、向量输入输出、空行 EOF、原始模式分批输入 2048 字节。Guest 额外验证坏地址不消费数据，向量第二段失败只提交第一段 |
| 交互 shell 加临时 v4 卷 | 把管道输出重定向到 /tmp/live，从终端读回，退出后以相同测试卷重新启动 cat。每次创建和写入共两次提交、两次完成 |

另在本机 HVF 的真实终端中手动运行约 36 秒，键入文件读写和大小写转换管道，输出符合预期，Ctrl+D 正常退出。自动化测试会等 cat 打印文件内容后才发送其标准输入，因为 ash 回显命令时可能还没有恢复规范模式。

## 实现范围

- 测试运行器通过标准输入输出传送字节。测试中断源在有输入授权时阻塞等待，每次最多 128 字节，发布长度后触发 SPI 36。SPI 35 继续处理磁盘完成。输入页仅 EL1 可读，输出通过独立的 4 KiB 监督态页同步交付。EL1 内的等待、就绪重查、回显和唤醒复用通用终端及 Guest 文件等待路径。
- 交互模式为标准描述符和 /dev/tty 绑定同一个终端。通用行规程支持规范输入、回显、原始模式和 VMIN。读取先查看单条记录，按实际复制长度消费。控制操作包括 termios 和 termios2、窗口尺寸、前台进程组、会话、队列查询和冲洗。
- 进程组及会话调用 setpgid、getpgid、getsid、setsid 复用通用成员变更检查。fork 继承组和会话，exec 后限制父进程改组，wait 按实际组匹配。探针验证新会话脱离原控制终端、进程组停止和继续、后台读取引起 SIGTTIN、按组终止和回收。
- kill、tkill、tgkill、rt_sigqueueinfo、rt_tgsigqueueinfo 复用通用信号队列、处置规则、排队记录导入和 AArch64 信号帧。探针检查无效目标和地址、信号 0、发送来源、排队载荷、屏蔽和标准信号合并。等待中的文件操作、子进程等待和定时睡眠在恢复原地址空间后继续处理。已提交的磁盘写仍先等完成。
- ash 行编辑首次启动在 0x1deb40 遇到原 64 KiB 用户栈下界。动态启动的私有用户栈扩到 120 KiB，起点 0x1d2000，下方保留一页保护区。fork、地址空间切换和 exec 清零同步覆盖新增页。子进程栈扩大后，固定大块分配区由 28 个减到 24 个 64 KiB 块，管道耗尽、释放和复用回归通过。静态程序的栈布局不变。

## 边界和回归

当前为单 vCPU、最多四个同时驻留的单线程进程和一个控制终端。线程启动与独立进程启动仍分开。尚缺多 PTY、非零 VTIME、多线程进程信号分配和整组停止、完整孤儿组处理及产品终端接入。停止与继续用例覆盖子进程，初始进程不执行默认停止。实时信号在每任务已有 16 条待处理记录时返回 EAGAIN。输出端使用同步测试通道，慢消费者可能阻塞 vCPU。本轮未评估 WHPX、Firefox 或 Vulkan 性能。

Apple 与 Linux 各通过 88 项 trames-kernel-files 测试，Apple 另通过 Clippy 和 amd64 整数及 SSE2 init 构建，Linux 另通过 3 项分配器测试。两端的管道、进程、只读归档、错误启动拒绝、可写卷、异步存储、定时和双核抢占回归通过。静态双核快照在原后端和另一后端恢复通过。动态交互会话尚无快照能力。

## 复现

在 Runtime 根目录按[只读启动](common-kernel-guest-arm-root-20261214.md#复现及后续)生成 ARM 镜像，按[可写卷](common-kernel-guest-arm-store-20261214.md#复现)重新编译本批 arm.c 并设置 runner 和 native。真实终端下可直接启动测试 shell。测试卷在脚本退出时清理，交互入口有五分钟时限，自动化每次启动限时五秒。

```sh
rootfs=../apps/ios/Trames/GuestVulkan/acceptance/alpine-minirootfs.tar.gz
image=target/aarch64-unknown-none-softfloat/release/arm.ram
python3 -B tests/abi/guest/arm_tty.py --interactive --store "$runner" "$rootfs" "$image"
```

自动验证使用同一个独立 PIE。Linux 上 native 设为 --native，macOS 留空。

```sh
clang --target=aarch64-linux-gnu -Wall -Wextra -Werror -O2 -ffreestanding \
  -fno-stack-protector -fpie -c tests/abi/guest/arm_tty.c -o target/tty.o
"$(rustc --print target-libdir)/../bin/rust-lld" -flavor gnu -m aarch64elf \
  -z max-page-size=4096 -pie --dynamic-linker /lib/ld-musl-aarch64.so.1 \
  target/tty.o -o target/tty-probe
python3 -B tests/abi/guest/arm_tty.py $native --probe target/tty-probe --store \
  "$runner" "$rootfs" "$image" target/aarch64-unknown-none/release/arm.ram \
  target/aarch64-unknown-none/release/clobber/arm.ram
```
