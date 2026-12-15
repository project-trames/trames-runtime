# AArch64 Guest 稀疏文件映射与可增长进程栈

[通用内核计划](../roadmap/trames-kernel-tramix-20261213.md#guest-内核同步与互斥锁) · 2026-12-15

Runtime `052987a6`。M6 单 vCPU ARM64 Guest 将文件映射和进程主栈接入稀疏地址空间。原版 Firefox ESR 153.5.1 已越过 browser/omni.ja 映射失败与主线程递归错误。**提交的 8 GiB 稀疏窗口尚未通过截图验收。** 另一个仅用于诊断的镜像已从磁盘读回有内容的页面，两次成功的 PNG 相同。连续三次验证中只成功一次。

## 文件与栈

- [地址选择](../../guest/aarch64/memory/address/pages.rs)在低地址与高地址共用一套预检和提交逻辑。固定映射严格按地址放置，保留 NOREPLACE 冲突与替换失败回滚。无低地址提示的大映射优先使用 4 至 12 GiB 区间。保留 256 MiB ELF 和 brk 低地址区。文件导入可能挂起，恢复时重新检查地址和 MDWE。
- [文件区间](../../guest/aarch64/memory/address/sparse/files.rs)和权限区间独立。归档按区间固定打开描述和偏移，页内容按访问填入。写入卷与 tmpfs 继续由原有帧池持有干净页。fork 分享不可变区间表，裁剪时保留两侧的有效帧，最后一个引用释放时才回收。proc maps 按文件、偏移、请求权限和共享方式显示。
- [稀疏页表](../../guest/aarch64/memory/address/sparse.rs)处理共享别名、私有写时复制、权限变更、丢弃、截断撤销、越界 SIGBUS、exec 与退出。[归档缓存](../../guest/aarch64/memory/address/frames.rs)的来源键归物理帧所有，低地址和高地址别名可以分别释放。解除 PROT_NONE 映射时也清除无效描述符中保留的帧号。冷页回归发现首次缺失 L2 时错误地交付 SIGBUS，现由普通缺页和 provider 等待共用 ESR 判断。
- 主线程栈原本固定为 120 KiB，fork 逐字节复制。现在 exec 在高地址区顶部建立 128 KiB 栈区间，只预填初始参数页。后续按缺页向下扩展，初始栈限制为 8 MiB，自动放置时保留 1 MiB 间隔，fork 复用 COW。仍未支持任意修改栈限额或放宽原有 exec 参数缓冲上限。
- 稀疏区仍按每地址空间预留末级表位置，私有驻留预算为每个地址空间 480 MiB。可写卷映射仍预留干净帧，受原 126 MiB 数据帧池限制。此次未加入匿名 MAP_SHARED 或存储服务端可写共享映射。

## Firefox

1. 在上批独立诊断镜像中按归档数据偏移确认失败文件为 browser/omni.ja。页对齐后需要 54,120,448 字节，低地址区只剩 33,361,920 字节，最大连续空隙 27,557,888 字节。启用高地址文件映射后，截图和帮助都进入 libxul.so 的同一断言路径。截图报告 Over recursed。迁移主栈后，帮助命令输出扩展到 --remote-allow-system-access 并正常退出。版本路径记录 167、213，帮助另记录 165。
2. [渲染验证](../../tests/abi/guest/arm_render.py)使用 Debian 的字体与 Fontconfig 配置、可写 /tmp、未修改的浏览器和[本地页面](../../tests/abi/guest/arm_render.html)。要求 Guest 正常退出。重新启动一个 Guest，通过 Debian base64 读取同一磁盘中的 PNG，检查文件结构、校验和、尺寸、文字区域、CSS、Canvas 和 JS 更新的指示灯。仅浏览器返回 0 不算通过。未禁用浏览器沙箱。
3. 当前提交的截图测试仍有超时或输出文件缺失。在 HVF 诊断镜像内观察到 16 GiB 匿名预留多次返回 ENOMEM。仅将稀疏窗口改成 64 至 192 GiB 后能继续创建子进程，但出现分配器耗尽。第二项诊断改动允许 64 KiB 专用块耗尽后使用普通伙伴池。该实验占用更多末级页表空间，减少私有帧预算，未合入。
4. 两项诊断改动合用时，首次两次探索有一次退出信号 11，一次得到 PNG。随后固定三轮独立验收，首轮读回 46,762 字节的 960 × 540 PNG，另外两轮有子进程 SIGSEGV 并超时。两份有效文件 SHA-256 均为 `9944a2ff05a39ca7a01c4b78adfa523f48c47b650313a73a010958bf0117aab1`。验证器拒绝了空文件、截断、损坏三个负样本。截图尚未稳定，也未测试 Windows WHPX、真实页面流畅度或帧率。
5. 下一步应分离用户虚拟地址范围与物理授权，按访问建立多级表，处理页表本身的回收与分配失败。同步检查分配器专用池退路和子进程故障现场。

## 验证与复现

六个内核镜像通过布局检查。HVF 与 Lima 嵌套 KVM 各三种动态镜像，合计 90 个 maps 场景，原生 Linux 对照 10 项。新增 512 MiB 文件预留、混合共享与私有区间、无权限页反复回收、2 MiB 栈增长与 fork。每后端的高地址与常规缓存矩阵各 213 个场景，两个后端合计 852 项。每后端 53 组回归包含常规缓存，另有 27 项静态 ELF 和 24 次管理器启动。两端合计 120 次 Debian 目标启动、60 份控制台和 612 个负向检查。首次运行的一组 HVF 拷贝及两组 KVM 启动触发超时，保留日志后在相同镜像、相同超时下复跑通过。浏览器版本与帮助共 12 次正常退出。

在 Runtime 根目录复用[上一批映射测试](common-kernel-guest-arm-proc-maps-20261215.md#回归与复现)的 runner、Debian 基础树和三个位置参数。fonts 为解出 fontconfig-config 的目录，firefox 包含 usr/share/fontconfig、字体、浏览器与依赖。仅在原生 ARM64 Linux 为 arm_maps.py 添加 --native。最后一条为独立渲染验收，当前未过。

```sh
clang --target=aarch64-linux-gnu -Wall -Wextra -Werror -O2 -ffreestanding -fno-stack-protector -fpie -c tests/abi/guest/arm_maps.c -o target/maps259.o && "$(rustc --print target-libdir)/../bin/rust-lld" -flavor gnu -m aarch64elf -z max-page-size=4096 -pie --dynamic-linker /lib/ld-linux-aarch64.so.1 target/maps259.o "$root"/usr/lib/aarch64-linux-gnu/libc.so.6 -o target/maps259-probe
clang --target=aarch64-linux-gnu -Wall -Wextra -Werror -DHIGH_MAPPINGS -O2 -ffreestanding -fno-stack-protector -fpie -c tests/abi/guest/arm_cache.c -o target/cache259.o && "$(rustc --print target-libdir)/../bin/rust-lld" -flavor gnu -m aarch64elf -z max-page-size=4096 -pie --dynamic-linker /lib/ld-linux-aarch64.so.1 target/cache259.o "$root"/usr/lib/aarch64-linux-gnu/libc.so.6 -o target/cache259-probe
python3 -B tests/abi/guest/arm_maps.py "$runner" "$root" target/maps259-probe "$@"
python3 -B tests/abi/guest/arm_cache.py "$runner" "$root" target/cache259-probe "$@"
python3 -B tests/abi/guest/arm_firefox.py "$runner" "$firefox" "$@"
python3 -B tests/abi/guest/arm_render.py "$runner" "$firefox" "$fonts" "$root" target/screens "$@"
```
