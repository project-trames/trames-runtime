# AArch64 Guest 持久化卷与重启读回

[通用内核计划](../roadmap/trames-kernel-tramix-20261213.md#guest-内核同步与互斥锁) · 2026-12-14

## 运行边界

Runtime `fb600f9a` 继承[只读 Alpine 根目录](common-kernel-guest-arm-root-20261214.md)。仅测试运行器显式指定 `--store` 时，用独立临时 v4 卷提供空目录 `/tmp` 的普通文件。每步重新创建宿主进程、VM、Guest 文件缓存和文件描述符，同一组步骤只保留磁盘目录。进程退出后释放所有权，下一次通过 `Vfs::open_disk` 打开，使用原有锁、配额、对象、清单和日志恢复。未改动产品数据格式、部署或默认启动方式。

- Guest 解析路径、检查凭据和权限、应用 umask、管理共享文件位置、处理追加与截断、提交同步请求。只在宿主确认后发布可见的数据和长度。读取、枚举、寻址与描述符复制在 Guest 完成。
- 启动时宿主预装对象，最多 16 个 root 所有、单链接、每个 8 KiB 的普通文件，单分量名最多 95 字节。宿主只接受目录下的创建和已授权对象操作，创建名不能包含斜杠、NUL 或上行分量。文件槽在本次启动内不移除、不复用。宿主保留的 VFS 描述符是现有存储接口的适配，Guest 看不到其数值。
- 传输区位于 `0x134000`，头为八个小端 64 位字，依次为版本、随机环境代际、连续请求号、操作、对象槽、参数、长度和结果。载荷最多 8 KiB。操作定义访问方向。目录使用保留槽 16。宿主在处理前复制整个固定区，拒绝越界和过期请求。没有来自 Guest 的宿主指针或物理地址参数。索引和缓存分别位于 `0x138000`、`0x140000`，都仅允许 EL1 访问。
- 单 vCPU 同步写穿，每次外部请求触发一次 `0x600010` MMIO。运行器完成后恢复同一 vCPU。提交前释放用户页访问锁，不在自旋锁内处理外部 I/O。此配置没有并行请求或取消，慢同步会占用执行槽。未验证断电、请求中途崩溃或设备丢失。

## 结果

在同一台 Apple Silicon 上使用 HVF 和 Linux 嵌套 KVM。两端各跑整数、保存向量、主动破坏向量再恢复三种构建。每次都核对退出状态、输出、栈上界和未实现系统调用记录。带存储的用例还核对传输次数。

| 验证 | 结果 | 内容 |
|---|---:|---|
| 原生 AArch64 Linux | 23/23 加独立探针 | 同一 musl 和 BusyBox，在临时目录内运行。跳过两个配额错误、只读归档越界及两个全卷同步 |
| Alpine 原版程序 | 168/168 | 每组 28 次启动，创建、追加、重定向、目录、权限、稀疏写、同步、容量不足与重启 |
| 独立 PIE 和后续 BusyBox 读回 | 12/12 | 每组两次。核对 O_EXCL、dup、writev、pwrite、pread、共享位置、ftruncate、fsync。对三个 EL1 地址分别读写均返回 EFAULT |
| v4 宿主协议测试 | Apple、Linux 各 1/1 | 第二写者被拒，错版本、过期代际、重复序号、无效句柄、尺寸、偏移及错误创建名被拒。关闭设备后用普通 Hosted 导出接口核对文件 |
| 只读回归 | 90/90，另有 6/6 边界和 84/84 异常输入 | 原生 Linux 15/15。另通过两端静态程序、并发、暂停、定时、抢占、内存回收和向量破坏对照 |

配额缩到 8 字节且文件恰好占满时，追加返回 ENOSPC。核对同次启动的首行、重启后的全部字节和截短后的再写入。稀疏写从偏移 4104 开始，重启读回前八个零和发行版版本串。独立探针把共享位置保持在 4，截短至 3 后从该位置写换行，重启得到十六进制 `61 58 63 00 0a`。原生直接调用 musl 时，探针初版因参数移位后栈未对齐而触发 SIGBUS，显式对齐栈后在三种环境重测通过。

## 计量与下一步

每端 84 次原版应用启动共有 69 次存储请求，其中 36 次启动在运行期间完全未触发存储 MMIO。独立探针每次提交 6 个请求，重启后的 cat 为 0。EL1 栈最高观测 19,552 字节。运行器最后两列是存储请求次数及宿主处理累计纳秒，涵盖请求复制、检查和后端调用，未计 VM 切换、启动预载或销毁。HVF 三次全局 sync 的宿主处理为 9.56–16.69 ms，嵌套 KVM 为 1.99–4.81 ms。存储适配器使用调试构建，两端底层卷也有差异。这些样本只能说明同步停顿值得处理。

扩展到实际环境前仍要支持按需加载、大文件、嵌套目录、删除与重命名，以及能让出执行槽的外部请求和完成事件。后续应用还依赖独立进程、终端及网络。本批没有 Windows WHPX 或 Firefox 性能结论。

## 复现

在 Runtime 根目录沿用[上一批镜像](common-kernel-guest-arm-root-20261214.md#复现及后续)的构建方式。先在各宿主生成适配器，按平台链接运行器。以下采用默认 Cargo 输出目录。

```sh
cargo test --locked -p trames-vfs --example guest_store
cargo build --locked -p trames-vfs --example guest_store
lib=target/debug/examples/libguest_store.a
if [ "$(uname)" = Darwin ]; then
    runner=target/store-hvf
    clang -DGUEST_STORE -Wall -Wextra -Werror -O2 tests/abi/guest/arm.c "$lib" \
        -framework Hypervisor -framework Security -framework CoreFoundation \
        -framework CoreVideo -framework Metal -framework Foundation -framework IOSurface \
        -lresolv -lc++ -o "$runner"
    codesign -fs - --entitlements tests/abi/guest/hvf.plist "$runner"
    native=
else
    runner=target/store-kvm
    gcc -DGUEST_STORE -Wall -Wextra -Werror -O2 tests/abi/guest/arm.c "$lib" \
        -lpthread -lm -ldl -o "$runner"
    native=--native
fi
clang --target=aarch64-linux-gnu -c tests/abi/guest/arm_store.S -o target/store.o && "$(rustc --print target-libdir)/../bin/rust-lld" -flavor gnu -m aarch64elf -z max-page-size=4096 -pie --dynamic-linker /lib/ld-musl-aarch64.so.1 target/store.o -o target/store-probe
rootfs=../apps/ios/Trames/GuestVulkan/acceptance/alpine-minirootfs.tar.gz
a=target/aarch64-unknown-none-softfloat/release
b=target/aarch64-unknown-none/release
set -- "$a/arm.ram" "$b/arm.ram" "$b/clobber/arm.ram"
python3 -B tests/abi/guest/arm_store.py $native "$runner" "$rootfs" "$@"
python3 -B tests/abi/guest/arm_store_probe.py $native "$runner" "$rootfs" target/store-probe "$@"
```

只对可信验收包使用原生模式。测试脚本自行创建并清理临时目录，勿把产品卷传给测试运行器。
