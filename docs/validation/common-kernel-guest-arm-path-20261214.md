# AArch64 Guest 文件系统 UNIX 套接字与 v4 节点生命周期

[通用内核计划](../roadmap/trames-kernel-tramix-20261213.md#guest-内核同步与互斥锁) · 2026-12-14

## 验证结果

代码版本 `cbf69689`。HVF 和 Linux 嵌套 KVM 分别运行整数、SIMD 和主动覆盖内核向量寄存器的三个 AArch64 镜像。表中次数为三个镜像合计，全部通过。每次动态启动核对返回码、输出、异常、栈界限和未实现的系统调用。

| 测试 | 本批原生 Linux 对照 | HVF | KVM | Guest 内核栈最大观测值 |
|---|---:|---:|---:|---:|
| Debian 路径与存储时序 | 18 | 66 | 66 | 16,504 字节 |
| Alpine 3.22.6 BusyBox 可写卷 | 29 | 102 | 102 | 16,816 字节 |
| 套接字、消息与事件 | 沿用已有对照 | 84 | 84 | 12,496 字节 |
| 定时器、信号与等待 | 沿用已有对照 | 93 | 93 | 12,496 字节 |
| Debian 命令、ABI 和连续 260 次 exec | 沿用已有对照 | 39 | 39 | 20,248 字节 |

另通过 macOS 与 Linux 各 5 项存储适配器测试、终端、管道、进程、Alpine 启动、异步存储等待及静态程序回归。静态双 vCPU 的抢占、内存回收、两端本地快照和双向恢复通过。负例能检测向量寄存器与快照损坏。动态可写卷仍使用单 vCPU。

## 文件名、节点与连接

- 在可写目录支持 `mknodat` 创建普通文件和套接字节点，`unlinkat` 删除叶节点，`renameat` 与 `renameat2` 支持覆盖、NOREPLACE 和 EXCHANGE。Guest 校验目录和权限。适配器仅接收已授权目录内的单个分量和带代数的对象句柄。
- 流、顺序包和数据报套接字按当前路径解析的 inode 查找。重命名后可以通过新名称连接，套接字仍报告最初绑定的地址。删除后同名重绑获得新身份，旧连接仍能收发。v4 保存套接字节点，活动端点和数据队列留在 Guest。重启后连接遗留节点返回 ECONNREFUSED，重新绑定前需要删除节点。
- 每个打开文件描述持有一个槽位引用。dup、fork、SCM_RIGHTS 和等待中的操作共享其生命周期。已删除文件仍可通过旧描述符操作，链接数变为零。最后一个引用释放后，下一次存储请求一并通知适配器回收额度，槽位再次分配时递增代数。测试连续 40 轮绑定、删除、创建普通文件、写入和删除，每个镜像的 200 次请求均完成。
- `bind` 等待存储确认时保留套接字和地址，成功后才公布名称。注入 60 毫秒延迟和过期中断后，另一个进程可以完成抽象地址绑定，并确认前一个路径尚不可见。第二个路径绑定等待一次，两个请求各完成一次。强制提前回包也能正常恢复。
- 路径测试每个镜像包含 18 项原生对照，以及槽位上限、删除后额度、延迟和提前完成四项 Guest 专用检查。BusyBox 每一步重新打开私有卷并启动全新虚拟机，新增 mv、mv -f、rm 及各自的读回或目录检查。原生对照跳过五项专用额度、只读边界或整卷同步检查。

## 范围

`TRMOBJ03` 要求成对更新运行器与 Guest，v4 磁盘格式保持不变。当前授权仅覆盖 /tmp 直接子项，创建和修改命名空间限定 root。最多 16 个在用槽位，包含仍有引用的已删除节点。单个文件最多 8192 字节，名称最多 95 字节。尚未支持可写子目录、创建链接、FIFO 和设备节点。未连接宿主 UNIX 套接字、外部网络或产品磁盘。本批未验证 WHPX 或桌面性能。

## 复现

按 [v4 适配器构建步骤](common-kernel-guest-arm-store-20261214.md) 重新链接运行器，按 [Debian 用户态准备步骤](common-kernel-guest-arm-debian-20261214.md) 准备 `root` 和三个启动镜像。在 Runtime 根目录运行以下命令。

```sh
clang --target=aarch64-linux-gnu -Wall -Wextra -Werror -O2 -ffreestanding \
  -fno-stack-protector -fpie -c tests/abi/guest/arm_path.c -o target/path.o
"$(rustc --print target-libdir)/../bin/rust-lld" -flavor gnu -m aarch64elf \
  -z max-page-size=4096 -pie --dynamic-linker /lib/ld-linux-aarch64.so.1 \
  target/path.o "$root/usr/lib/aarch64-linux-gnu/libc.so.6" -o target/path-probe
a=target/aarch64-unknown-none-softfloat/release
b=target/aarch64-unknown-none/release
if [ "$(uname)" = Darwin ]; then
    set -- target/store-hvf
else
    set -- --native target/store-kvm
fi
python3 -B tests/abi/guest/arm_path.py "$@" "$root" target/path-probe \
  "$a/arm.ram" "$b/arm.ram" "$b/clobber/arm.ram"
python3 -B tests/abi/guest/arm_store.py "$@" \
  ../apps/ios/Trames/GuestVulkan/acceptance/alpine-minirootfs.tar.gz \
  "$a/arm.ram" "$b/arm.ram" "$b/clobber/arm.ram"
```
