# AArch64 Guest 稀疏映射、任务调度与 code-server 命令行

> 历史记录。相关探针已于[第 422 批](common-kernel-session-lifecycle-20261218.md)迁到生产 Session。下文命令对应当时版本。

[通用内核计划](../roadmap/trames-kernel-tramix-20261213.md#guest-内核同步与互斥锁) · 2026-12-15

代码 `5e3f6071`。在[固定地址 ELF](common-kernel-guest-arm-node-20261215.md)基础上，AArch64 动态 Guest 已能执行发行包自带的 Node.js v24.21.0、JavaScript 及 code-server 4.141.0 的版本查询。当前结论只覆盖命令行入口。尚未监听服务端口、加载编辑器或验证 Windows WHPX。

## 地址预留与实际驻留

- [公共区间表](../../crates/trames-execution/src/memory/mapping/ranges.rs)按地址排序，合并相邻同权限区间，先检查分割后的容量再修改。每个地址空间最多 65,536 个区间。测试包括边界回滚和 4,096 次操作与逐页模型的对照。
- [EL1 高地址区](../../guest/aarch64/memory/address/sparse.rs)覆盖 4 至 12 GiB，容纳大块私有匿名映射。默认阈值 32 MiB，也支持高地址提示和低区分配失败后的回退。ELF、brk、文件映射和加载器的对齐预留继续使用原来的 256 MiB 窗口。提前把对齐预留放到高区会导致 libstdc++ 的固定文件覆盖失败。
- 区间预留不填充所有页表。首次访问每个 2 MiB 区域才初始化下级表，首次读映射只读零页，首次写分配私有帧。支持局部改权、丢弃、固定覆盖、防覆盖及解除映射。fork 复制实际私有页，包括暂时被 PROT_NONE 隐藏的内容。exec 和地址空间切换撤销旧翻译。没有增加宿主锁或逐页宿主处理。
- [运行器](../../tests/abi/guest/arm.c)预留 1 GiB 稀疏宿主映射，分成四个 256 MiB 区域。每个区域给私有帧 224 MiB，其余用于元数据与页表。启动记录增加了授予地址，旧运行器须重建。高区仍有独立驻留上限，耗尽时用户缺页收到 SIGBUS。尚无动态扩缩容、高区文件映射或共享匿名映射。

## 调度调用组

[通用策略](../../crates/trames-kernel/src/scheduling.rs)与[Guest 入口](https://github.com/project-trames/trames-runtime/blob/65c827283b9a8e7e946aa0006219d1833c018caa/guest/aarch64/process/scheduling.rs)处理 I/O 优先级、调度参数、策略、亲和性、优先级上下限、时间片、nice、getcpu 及调度属性。对应 AArch64 调用号 30–31、118–127（含已有的 yield）、140–141、168、274–275。覆盖当前线程、指定线程、进程组和用户选择，检查权限和资源限制，处理 fork 继承与 reset-on-fork。Linux 对照确认策略 7 的最小、最大优先级均为 0。

动态镜像仍只有 CPU 0 和节点 0。就绪任务轮转，竞争时以 250 微秒为普通时间片，按 nice 和 IDLE 调整预算。实时策略设置返回不支持，策略 7 没有外部 sched_ext 程序。I/O 优先级随任务保存，尚未作用于宿主设备队列。

## 实测

[Node 用例](../../tests/abi/guest/arm_node.py)和[应用入口](../../tests/abi/guest/arm_code_server.py)均使用原包文件。Linux 以独立临时目录执行完整包，按线程记录打开的文件。将包括 Node 和 argon2 在内的 378 个包内文件、Debian 运行库和空配置打成 130,467,840 字节的归档。Guest 按发行脚本最后的 exec 直接运行 Node 和包目录，配置放在 /etc，保留 /tmp 给可写存储。严格比对退出码和输出 `4.141.0 8b41915d25547e2edd553bab03ea4cbd621f98c5 with Code 1.141.0`。

每项在整数、SIMD、主动破坏向量寄存器三种镜像各运行一次。下表为这三次的最小到最大耗时，单位毫秒，从运行器进入执行到终止报告，不含打包和装载镜像。嵌套 KVM 的运行环境与本机 HVF 不同，不能据此推算物理 Linux 或 WHPX 性能。

| 用例 | HVF | 嵌套 KVM |
| --- | ---: | ---: |
| Node 版本 | 4.6–5.6 | 205–214 |
| JS 表达式 | 18.7–22.7 | 962–1,062 |
| 整数计算 | 23.4–29.0 | 1,514–1,627 |
| 定时器 | 21.3–23.1 | 995–1,010 |
| 异步 stat | 21.9–24.2 | 950–1,000 |
| worker_threads | 36.4–51.5 | 1,774–1,792 |
| code-server --version | 70.8–71.6 | 3,759–4,220 |

Node 版本查询要求 ENOSYS 集合为空，其余用例只允许 libuv 探测 io_uring_setup（425）后回退。未实现 io_uring。应用版本查询每次有约 7,800 次系统调用、12,700 次缺页和 6 次存储操作。嵌套 KVM 的最长样本接近五秒看门狗，后续应单独量化定时器中断和虚拟化开销。

## 回归与复现

- Apple 与 Linux 各通过 trames-execution 36 项、trames-kernel 调度相关 19 项及 Clippy。六种 AArch64 和两种 amd64 镜像完成构建与指令检查。AArch64 保护页前最少余 7,504 字节，常量区最少余 3,928 字节，需要为继续扩展 EL1 留空间。
- 原生 Linux 对照稀疏区间三项及调度四项。HVF 与嵌套 KVM 每端通过稀疏内存 15 项、调度 15 项、Node 18 项、code-server 3 项、固定 ELF 12 项和原有动态回归 1,923 项。另测启动归档边界、终端、D-Bus、Alpine、抢占、静态多核、向量破坏检测和每端八次双核恢复。
- Debian systemd 每端三次服务检查、30 次关机及 30 次重新挂卷读回通过。独立常驻 PID 1 仍由五秒看门狗结束，只观察到 bpf（280）返回 ENOSYS。

沿用[运行器工具链](common-kernel-guest-arm-keys-20261215.md#复现)。root 为 Debian arm64 根目录，package 为可信的 code-server 4.141.0 Linux arm64 独立发行包，runner 为本次重建的运行器。先在装有 strace 的 ARM64 Linux 设置 native=--native，再在 Apple 复用同一份清单并清空 native。

```sh
a=target/aarch64-unknown-none-softfloat/release
b=target/aarch64-unknown-none/release
set -- "$a/arm.ram" "$b/arm.ram" "$b/clobber/arm.ram"
for p in sparse scheduling; do
    clang --target=aarch64-linux-gnu -Wall -Wextra -Werror -O2 -ffreestanding -fno-stack-protector -fpie -c "tests/abi/guest/arm_$p.c" -o "target/$p.o"
    "$(rustc --print target-libdir)/../bin/rust-lld" -flavor gnu -m aarch64elf -z max-page-size=4096 -pie --dynamic-linker /lib/ld-linux-aarch64.so.1 "target/$p.o" "$root/usr/lib/aarch64-linux-gnu/libc.so.6" -o "target/$p-probe"
done
python3 -B tests/abi/guest/arm_sparse.py $native "$runner" "$root" target/sparse-probe "$@"
python3 -B tests/abi/guest/arm_sparse.py $native --scheduling "$runner" "$root" target/scheduling-probe "$@"
python3 -B tests/abi/guest/arm_node.py $native "$package" "$root" "$runner" "$@"
python3 -B tests/abi/guest/arm_code_server.py $native "$package" target/cli-manifest "$root" "$runner" "$@"
```
