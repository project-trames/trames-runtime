# AArch64 Guest 按需文件读取与跨块恢复

[通用内核计划](../roadmap/trames-kernel-tramix-20261213.md#guest-内核同步与互斥锁) · 2026-12-14

## 验证结果

代码版本 `a222ee89`。Apple HVF 和 Linux 嵌套 KVM 各运行整数、SIMD 和主动覆盖内核向量寄存器三个镜像。表中次数为各端三种镜像合计，均通过。检查程序输出、退出码、异常、未实现系统调用集合和内核栈边界。存储组还对照请求数与等待恢复次数。

| 场景 | 本批原生 Linux | HVF | KVM | 栈最大观测值 |
|---|---:|---:|---:|---:|
| Debian 按需读取、跨块传输与冷启动 | 9 | 45 | 45 | 20,496 字节 |
| Alpine 3.22.6 BusyBox 存储 | 49 | 162 | 162 | 20,480 字节 |
| 目录、链接和 UNIX 路径 | 沿用已有对照 | 114 | 114 | 20,344 字节 |
| UNIX 消息和事件 | 沿用已有对照 | 84 | 84 | 16,384 字节 |
| 定时器、信号与等待 | 沿用已有对照 | 93 | 93 | 16,384 字节 |
| Debian 命令、ABI 和连续 260 次 exec | 沿用已有对照 | 39 | 39 | 20,496 字节 |

另通过 macOS 和 Linux 各 8 项适配器测试、终端、管道、进程、Alpine 启动、存储窗口隔离和异步完成时序测试。静态双 vCPU 的抢占、内存回收、暂停、两端本地和双向快照恢复通过。负例能检测向量状态和快照损坏。

## 可观察的行为

- 将普通文件的长度和数据分开。挂载时读取目录、元数据和符号链接目标。适配器测试预填启动区，挂载 64 个普通文件后确认整个内容区保持原值。覆盖最高位的槽位回收、越界长度、过期句柄、非对齐读取、稀疏文件和 EOF。
- 每个缓存块 8192 字节，16 个块轮换使用。键为含代数的 inode 标识和对齐偏移。硬链接共享缓存。完成写入后只更新已确认的前缀。冷块的局部改写保留未读部分的未知状态，下一次读取再向 v4 取完整块。缩短时失效后面的块并清零尾部，重新扩展验证旧数据没有出现。
- Debian 探针以一次 writev 写入 163,917 字节，重新启动后以一次 readv 读回并逐字节校验。21 个块填满缓存后，再读开头触发第 22 次读取。文件元数据、定位和 EOF 检查无需数据传输。向量描述、文件引用及已完成长度保留到原任务恢复，回包中断只处理内核状态。测试同时覆盖 pread、pwrite、管道和 UNIX 套接字 sendfile、延迟回包时父子进程读取不同块、提前完成及过期中断。
- 配额为 8192 字节时，O_DSYNC 写入 16 KiB，第二块被拒绝。首块刷盘后返回 8192，后续写入返回 ENOSPC。共 5 次存储请求，4 次等待与恢复，刷盘复用原有等待。
- BusyBox 将文件扩至 256 KiB，以 32 KiB 为单位复制。单次启动记录 65 次请求，包含创建、32 次读取和 32 次写入。下一次启动运行 cmp，64 次读取完成比较。重复读取同一小文件仅取一次，单独读取最后 16 字节取一次，定位至 EOF 后读取 0 次。
- 从只读归档把 68,048 字节的 Debian true 复制到私有可写目录。新虚拟机在 execve 前分 9 次读入该程序，使用归档里的加载器和 libc，退出码为 0。无效程序返回 ENOEXEC，原进程随后能再次打开文件。

## 协议和构建边界

`TRMOBJ05` 将回收位图移到独立的第九个头字段，可表示 64 个槽位。新增 READ 请求，工作线程接收复制后的描述符并返回自有缓冲区。运行器将数据复制到固定的 EL1 回复区，再发布完成序号和中断。Guest 核对序号与返回长度后填充缓存。磁盘继续使用 v4 格式，Guest 与运行器需要成对重建。

共享链接脚本以前固定了 x86 的 `0xbf000` 保护页位置，ARM 构建曾因此失败。ARM 链接和镜像打包现在共用既有的 `0xef000` 边界，首个内核栈仍从 `0xf0000` 开始。x86 默认值保持不变，额外构建了整数及 SSE 两个 init 镜像。未运行 x86 应用验收。

## 当前限制

仍为单 vCPU 动态入口和私有 /tmp 目录树，一次一个未完成的存储请求。目录索引仍在启动时全部枚举。最多 64 个槽位，名称每项 95 字节，已删除但仍有引用的目录项也占槽位。符号链接目标合计上限 128 KiB，按仍有名称的不同 inode 计数，超出时在修改磁盘之前拒绝。普通数据文件受 v4 和卷额度约束。可写程序及其可写加载器按块向上取整后合计须能同时驻留 128 KiB 缓存。可写文件 mmap、产品磁盘、多核动态入口和桌面性能尚未验收。以上请求计数用于验证 I/O 行为，未测 Firefox 或 WHPX 加速比。

## 复现

按 [v4 运行器步骤](common-kernel-guest-arm-store-20261214.md) 和 [目录树验证](common-kernel-guest-arm-tree-20261214.md#复现与范围) 重建适配器、探针和 Guest 镜像，准备 Debian root。以下命令在 Runtime 根目录执行。

```sh
clang --target=aarch64-linux-gnu -Wall -Wextra -Werror -O2 -ffreestanding \
  -fno-stack-protector -fpie -c tests/abi/guest/arm_cache.c -o target/cache.o
"$(rustc --print target-libdir)/../bin/rust-lld" -flavor gnu -m aarch64elf \
  -z max-page-size=4096 -pie --dynamic-linker /lib/ld-linux-aarch64.so.1 \
  target/cache.o "$root/usr/lib/aarch64-linux-gnu/libc.so.6" -o target/cache-probe
a=target/aarch64-unknown-none-softfloat/release
b=target/aarch64-unknown-none/release
if [ "$(uname)" = Darwin ]; then
    set -- target/store-hvf
else
    set -- --native target/store-kvm
fi
python3 -B tests/abi/guest/arm_cache.py "$@" "$root" target/cache-probe \
  "$a/arm.ram" "$b/arm.ram" "$b/clobber/arm.ram"
python3 -B tests/abi/guest/build.py --init
python3 -B tests/abi/guest/build.py --init --simd
```
