# AArch64 Guest 进程映射与主线程栈

[通用内核计划](../roadmap/trames-kernel-tramix-20261213.md#guest-内核同步与互斥锁) · 2026-12-15

Runtime `b191ee64`。M6 单 vCPU ARM64 Guest 上，Debian glibc 的主线程 pthread_getattr_np 返回 0。原版 Firefox ESR 153.5.1 的版本与帮助命令均正常退出。无头截图仍失败。未测 Windows WHPX、页面滚动或帧率。

## 映射与进程身份

- [Hosted 与 Guest 共用的记录格式](../../crates/trames-execution/src/memory/maps.rs)保留字节路径、换行转义、高地址、设备号、inode、文件偏移和权限。Guest [遍历地址空间](../../guest/aarch64/memory/address/pages/maps.rs)时列出 EL0 信号返回页、主栈、程序、解释器、堆、匿名预留与文件映射。排除内核映射。权限按请求显示，避免 COW 写保护、尚未驻留的页和硬件隐含的读权限改变输出。
- 内建 procfs 和显式挂载都支持 self 与数字 PID 的 maps。打开时检查访问凭据，记录进程身份及地址空间代次。分段读取沿用同一份内容，从头读时重新枚举。实际路径跟随重命名，已删除文件保留原路径。旧描述符跨 fork 仍指向原目标。目标成功 exec 后旧地址空间读到 EOF。
- 原生 Linux 对照发现，目标进程已退出、尚可等待时 maps 返回 EOF，回收后重新读旧描述符返回 ESRCH。增加进程记录身份检查，防止地址空间槽位复用串读。当前实现按次生成完整缓冲，尚未实现 Linux seq_file 的增量遍历。

## 浏览器诊断

沿用[上一批的 Debian 归档和运行器](common-kernel-guest-arm-archive-window-20261215.md#回归与复现)。[浏览器检查](../../tests/abi/guest/arm_firefox.py)验证版本输出、帮助首尾和退出码。两种后端各三种镜像共 12 次通过，仍记录未支持的调用 167、213。

本机 HVF 使用可写 /tmp 执行 `--headless --screenshot /tmp/blank.png about:blank`，进入无头模式后提示安装损坏，Guest 结果为 0x4d35000b，记录 167、213、220。独立诊断镜像观察到 `mmap(NULL, 54118881, PROT_READ, MAP_PRIVATE, fd, 0)` 返回 ENOMEM。长度与 browser/omni.ja 一致，尚未用文件身份确认。文件映射仍局限于 256 MiB 低地址窗口，较大的稀疏窗口仅供匿名映射使用。需要验证大文件映射、权限变更与释放后再判断后续失败。

## 回归与复现

- trames-execution 在 Apple、Linux 各通过 40 项。trames-memory 分别通过 414、417 项，各忽略 5 项。六种 ARM 镜像布局通过。
- [映射探针](../../tests/abi/guest/arm_maps.c)在 HVF 与 Lima 嵌套 KVM 各运行三种镜像，每镜像 11 个场景，共 66 项。覆盖主线程栈、低地址和稀疏区域、memfd、磁盘、tmpfs、进程生命周期、延迟卸载、exec、凭据和堆。原生 Linux 对照 6 项。
- 两后端各通过 53 组回归、27 项静态 ELF 和 24 次管理器启动。合计 120 次 Debian 目标启动、60 份控制台和 612 个负向检查。可写状态与缓存配置无失败启动作业，对照配置保留预期失败。
- 在 Runtime 根目录使用上批 root、firefox、runner 与三个镜像位置参数。原生 ARM64 Linux 可为 arm_maps.py 加 `--native`。

```sh
cargo test --locked --offline -p trames-execution -p trames-memory --lib
clang --target=aarch64-linux-gnu -Wall -Wextra -Werror -O2 -ffreestanding -fno-stack-protector -fpie -c tests/abi/guest/arm_maps.c -o target/maps257.o && "$(rustc --print target-libdir)/../bin/rust-lld" -flavor gnu -m aarch64elf -z max-page-size=4096 -pie --dynamic-linker /lib/ld-linux-aarch64.so.1 target/maps257.o "$root"/usr/lib/aarch64-linux-gnu/libc.so.6 -o target/maps257-probe
python3 -B tests/abi/guest/arm_maps.py "$runner" "$root" target/maps257-probe "$@"
python3 -B tests/abi/guest/arm_firefox.py "$runner" "$firefox" "$@"
```
