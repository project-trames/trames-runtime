# AArch64 Guest 进程目录容量与回收

[通用内核计划](../roadmap/trames-kernel-tramix-20261213.md#guest-内核同步与互斥锁) · 2026-12-15

Runtime `7b1e0ae1`。M6 单 vCPU ARM64 Guest 清除了[早期进程目录实现](common-kernel-guest-arm-manager-20261215.md)中 813 行的固定上限。旧目录描述符仍然保留进程身份，不占用已回收的执行槽。

## 复现和修正

[进程探针](../../tests/abi/guest/arm_procfs.c)每次只启动一个子进程，等待退出，用 WNOWAIT 保留其身份，打开数字 PID 目录后回收。父进程保留所有目录描述符。旧镜像在 HVF 完成 812 次后，下次 fork 返回错误。父进程自己占据剩下的一行，触发原有 EAGAIN 分支。

- [目录表](../../guest/common/proc_tasks.rs)按需预留索引。没有引用的记录随回收释放，仍有引用的记录在最后一个引用释放后于下一次 fork 准入时清理。空位可以复用，中间的空洞不会改变其余目录的编号或遍历位置。已收缩的表也能安全拒绝指向旧身份的 maps 读取。
- [fork 准入](../../guest/aarch64/files.rs)在发布子进程前预留目录表空间，再检查描述符复制预算。索引增长失败或耗尽该 proc 树的可编码编号空间时返回 ENOMEM。实际容量还受 Guest 堆、描述符和任务资源限制。未改变同时存活的任务、地址空间数量、挂载限额或 RLIMIT_NOFILE。当前仍线性扫描目录表，尚未测试超大规模的 fork 吞吐量。
- 新用例保留 900 个旧目录描述符，关闭交错的 450 个，再创建一个子进程。验证能通过新目录读到该子进程的 stat，剩下 450 个旧目录全部返回 ESRCH。原生 ARM64 Linux、HVF 与 Lima 嵌套 KVM 均通过。

## 验证与复现

六种镜像通过布局检查。两个后端各通过 22 组相关回归，包括三种镜像的 36 个 procfs 场景、33 个 maps 场景、27 个静态 ELF 场景和 6 次原版 Firefox 版本或帮助命令。原生 Linux 对照 procfs 五项和 maps 六项。无头截图仍按[上一批](common-kernel-guest-arm-proc-maps-20261215.md#浏览器诊断)记录。

在 Runtime 根目录复用上批 Debian 基础树、运行器与三个镜像位置参数。原生 ARM64 Linux 可为 arm_procfs.py 加 `--native`，测试进程需能打开至少 900 个额外描述符。

```sh
clang --target=aarch64-linux-gnu -Wall -Wextra -Werror -O2 -ffreestanding -fno-stack-protector -fpie -c tests/abi/guest/arm_procfs.c -o target/procfs258.o && "$(rustc --print target-libdir)/../bin/rust-lld" -flavor gnu -m aarch64elf -z max-page-size=4096 -pie --dynamic-linker /lib/ld-linux-aarch64.so.1 target/procfs258.o "$root"/usr/lib/aarch64-linux-gnu/libc.so.6 -o target/procfs258-probe
python3 -B tests/abi/guest/arm_procfs.py "$runner" "$root" target/procfs258-probe "$@"
```
