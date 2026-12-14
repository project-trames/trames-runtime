# AArch64 Guest 文件复制、偏移写回与内核零初始化区

[通用内核计划](../roadmap/trames-kernel-tramix-20261213.md#guest-内核同步与互斥锁) · 2026-12-14

## 结果

Debian 原版 dash 执行 `/bin/cat /tmp/a >/tmp/b`，再读回内容并比较。tmpfs 和持久卷均通过，严格运行器没有记录上批出现的 ENOSYS 285。两端所有 tmpfs 复制场景都没有宿主存储请求。

## 文件传输

- [通用文件层](../../crates/trames-kernel-files/src/io.rs)统一 sendfile 与 copy_file_range 的参数布局。描述符和 flags 取低 32 位，指针和长度保留 64 位。Guest 与 Hosted 复用访问模式、完整范围、溢出、EOF 和同 inode 重叠规则。
- [Guest 复制实现](../../guest/aarch64/files/copy.rs)从导入偏移前就持有两份原始文件引用。每次只复制一个有界块。持久卷等待时交还执行槽，提交成功后推进两个游标，回到发起者的地址空间才回写用户指针。普通写与复制共用 tmpfs 页帧发布和持久卷提交逻辑。短写、后续读取失败以及同步写入均按已提交的前缀处理。
- 原生 AArch64 Linux 实测，copy_file_range 的不可读偏移会在数据传输前失败。可读但不可写的偏移可能在传输后才报 EFAULT，另一个可写指针仍然更新。零字节成功不回写。Guest、Hosted 同步调用和 Hosted 保留文件工作均验证了只读输入偏移的情况。
- 允许持久卷的读写描述符建立只读 MAP_SHARED，已映射和缺页后读到的数据均能反映复制结果。尚未实现该卷的共享写回，申请可写共享映射和提升写权限仍会失败。

## 构建与隔离

SIMD 暂停注入镜像首次链接触及内核栈保护页。现在[链接脚本](../../guest/common/kernel.ld)为零初始化区生成独立的 NOLOAD 段。[ARM 镜像构建器](../../tests/abi/guest/arm.py)将其放在常驻堆与信号返回页之间的 0x1b0000 至 0x1d0000，仅允许 EL1 读写，禁止执行。每个 vCPU 的 64 KiB 栈和保护页地址保持不变。最大镜像的已初始化段末端与首个栈保护页相距 58,160 字节。

六种 ARM 镜像逐页检查权限和初始内容。人为更改段权限、起始地址、文件长度或越界长度均被打包器拒绝。两端三种正常镜像的 EL0 读写零初始化区和读取保护页分别触发预期的权限错误和翻译错误。amd64 线程与双核并行镜像通过指令审计，同一源码分别用旧、新链接脚本生成的两组 4 MiB 内存镜像逐字节相同。

## 验证

- HVF 与 Linux 嵌套 KVM 各通过 1,332 次动态场景，包含[上批 1,239 次](common-kernel-guest-arm-tmpfs-20261214.md)和新增的 [31 次启动](../../tests/abi/guest/arm_copy.py)各三种镜像。新增场景每端有 33 次 tmpfs、60 次持久卷启动，包含跨引导准备与重开，最大内核栈用量 21,008 字节。脚本对延迟完成、替换描述符、首块或后续块失败、配额及重开检查具体请求数。原生 Linux 另行通过 8 组文件用例。
- D-Bus、终端、管道、进程、Alpine 与等待回归通过。两端均通过静态单核和双核、抢占、时钟、弹性内存、压力、持锁暂停与向量负例。每端整型和 SIMD 版本各保存、恢复四种双核快照，检测出快照和向量损坏。新增静态 EL0 拒绝测试后，核对了六种镜像的动态启动模板和线程镜像散列，均未改变。
- macOS 与 Linux 各通过 trames-kernel-files 99 项、trames-linux 文件与传输回归 50 项，通用文件层 Clippy 和 trames-linux 全特性构建检查通过。macOS 另通过 trames-linux 库和测试的 Clippy 检查。

## 边界

Guest 当前只实现引导环境内的普通文件复制。copy_file_range 跨设备返回 EXDEV，sendfile 可跨卷复制。该环境的 RLIMIT_FSIZE 固定为无限，未开放运行时调整。实际 PID 1 在两端仍于 5 秒超时，缺失调用记录为 fsopen（430）。devpts 和 cgroup2 仍需接入。本批没有更改产品后端选择，也没有 WHPX 或 Firefox 的新性能数据。

## 复现

按[上批](common-kernel-guest-arm-tmpfs-20261214.md#复现)准备运行器和探针，将探针名换为 copy。在原生 AArch64 Linux 上加 `--native` 运行额外对照。快照命令使用尚未创建的目录。

```sh
a=target/aarch64-unknown-none-softfloat/release
b=target/aarch64-unknown-none/release
python3 -B tests/abi/guest/arm_copy.py "$runner" "$root" target/copy-probe \
    "$a/arm.ram" "$b/arm.ram" "$b/clobber/arm.ram"
python3 -B tests/abi/guest/arm_checkpoint.py both "$runner" "$snap_int" "$a/arm.ram"
python3 -B tests/abi/guest/arm_checkpoint.py both "$runner" "$snap_simd" "$b/arm.ram"
```
