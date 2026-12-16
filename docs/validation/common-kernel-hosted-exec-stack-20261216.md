# 共用 exec 参数导入和初始用户栈

[通用内核计划](../roadmap/trames-kernel-tramix-20261213.md#guest-内核同步与互斥锁) · 2026-12-16

代码提交 `3d38f0af`。这是进程入口的模块切换，仍需移植 ELF 装载、VFS、页表和实际调度。

## 单一实现

- [通用进程入口](../../crates/trames-kernel/src/image.rs)承接原 Hosted 的 argv、envp、辅助向量、平台、凭据、熵、程序头、参数范围和对齐。每个进程只准备一份连续的栈字节。原 Hosted 在内存压力等待后沿用原位置、原熵和已完成的写入。ARM 动态 Guest 先检查栈页和各级页表可用量，提交后只负责安装页、保存辅助向量和复制数据。
- 原会话和 Guest 共同调用 import。先统计两个指针数组，再从尾部读取环境和参数。无 argv 时补空字符串。Hosted 使用原 CpuMemory 的 ABI 视图。Guest 用户地址和缺页预检均沿用同一遍历方式，重新执行前不会保留用户指针。删除 Guest 专用的 128 项数组、单页参数区、独立指针构造、独立辅助向量表和单独的参数预检上限。
- ARM 启动器的小参数仍放在原内联位置，超过一页的部分改为将完整参数放在只读归档后。启动入口校验总窗口、字符串数量及终止字节。卷长度不包含尾部。工作站复用归档时更新同一格式。固定静态引导镜像与 amd64 的启动协议未切换。
- [Linux exec 源码](https://github.com/torvalds/linux/blob/master/fs/exec.c)和[资源定义](https://github.com/torvalds/linux/blob/master/include/uapi/linux/resource.h)是参数预算的依据。默认软栈 8 MiB，硬限制初始为无限。参数预算按软限制四分之一计算，最低 128 KiB，最高 6 MiB。文件名、字符串终止符、每项 LP64 指针均计入，单串含终止符最多 32 页。
- Hosted 扩大默认栈后，原映射会覆盖信号返回地址。现按实际 VA 上界将栈顶放在信号返回页下方，保留保护间隔。Guest 将软限制同步到进程地址空间，fork 继承，vfork 使用自己的额度。单 CPU 下增长检查只读标量，不回入任务借用。

## 验证

同一 ARM64 程序在原生 Linux、HVF 和嵌套 KVM 运行。513 个参数、257 个环境项，含 17 条占满 32 页的字符串。单串超限和坏指针分别返回 E2BIG 与 EFAULT。8 MiB 软栈下合计超限，16 MiB 下成功替换并检查 argv、envp、辅助向量、空串和对齐。两种 Guest 还验证 400 项跨页启动、截断尾部拒绝、Debian ABI、进程辅助向量快照及 exec 后进程控制状态。

在 Runtime 下构建同一个程序，runner 使用与当前镜像布局配套的 arm.c。传入解包的 Debian ARM64 根目录。原生对照在 ARM Linux 增加 --native。

```sh
clang --target=aarch64-linux-gnu -Wall -Wextra -Werror -O2 -ffreestanding -fno-stack-protector -fpie -c tests/abi/guest/arm_exec_vectors.c -o target/vectors.o
"$(rustc --print target-libdir)/../bin/rust-lld" -flavor gnu -m aarch64elf -z max-page-size=4096 -pie --dynamic-linker /lib/ld-linux-aarch64.so.1 target/vectors.o -o target/vectors-probe
python3 -B tests/abi/guest/arm.py
python3 -B tests/abi/guest/arm_exec_vectors.py "$runner" "$root" target/vectors-probe target/aarch64-unknown-none-softfloat/release/arm.ram
```

- macOS 与 Linux 各通过 4 项初始栈及 1 项限额继承测试。关闭内核默认特性另通过 3 项参数边界测试，覆盖精确预算及多一个字节。解释器会话通过 12 项相关回归，含 exec 失败保留旧映像和描述符、非主线程替换、权限复查、进程统计和原地址范围。
- AArch64 镜像检查 347424 条指令。amd64 裸目标通过内核编译检查。1089 文件的标准库审计通过。Clippy 通过，原 session 的 futex 泛型 Sync 推导深度警告仍在。

## 剩余工作

Hosted 当前按软限制和默认栈大小取小值预映射初始 VMA。高于默认值的参数预算已生效，运行中按需扩展 Hosted 栈仍需和地址空间增长逻辑一起迁移。完整 Linux 的低栈极限、解释器重写及多 vCPU 并发仍需验收。没有据此宣称整个 exec、amd64 Guest 或产品性能已通过。
