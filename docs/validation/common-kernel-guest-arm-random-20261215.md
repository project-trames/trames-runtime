# AArch64 Guest 的随机设备、启动标识与 Debian 状态卷

[通用内核计划](../roadmap/trames-kernel-tramix-20261213.md#guest-内核同步与互斥锁) · 2026-12-15

M6，Runtime `655eff42`。Debian 的默认挂载传播和私有 /run 两组均能启动 systemd-random-seed。剩余启动失败作业为 ldconfig 和 systemd-logind。将持久卷挂到 /var/lib 后，关机保存也成功，下一次启动使用同一卷。

## 随机设备与 VM 状态

- [通用内核](../../crates/trames-kernel/src/entropy.rs)提供 UUID v4 格式化和种子混合。AArch64 动态启动使用已有的宿主随机页。每次填充 4096 字节，[Guest 游标](../../guest/aarch64/memory/entropy.rs)由设备、getrandom 和后续 exec 共享。fork 不复制游标。首次生成的 boot_id 保存到本次 VM 结束，uuid 每次读取重新取样。
- 用户输入仅作为补充。写入时用 SHA-256 累积种子并跳过已部分消耗的块，后续每 32 字节输出都需要一个未复用的 32 字节提供方数据块。新功能 `guest-entropy` 显式引入关闭 std 的 RustCrypto sha2 和软件实现。链接检查仍核对精确依赖集合。未增加宿主锁、等待线程或逐次随机数请求。
- [设备](../../guest/aarch64/files/random.rs)在初始 /dev 和 devtmpfs 均提供 1:8、1:9 两个字符设备。支持标量、向量、定位读写、sendfile 输入、跨页短读、缺页续传、权限撤销和通知。原生对照中，已播种的 /dev/random 在 poll 和 epoll 报可读，/dev/urandom 在 poll 报可读写，epoll 注册返回 EPERM。O_PATH 不获得随机数端点。
- 系统启动前已有可用熵。RNDGETENTCNT 和 entropy_avail 均报告 256，poolsize 为 256。调整计数、追加种子、清除和重新播种需要 CAP_SYS_ADMIN。计数已饱和，清除接口不撤销可用性，RNDRESEEDCRNG 丢弃页内剩余数据，下次读取重新取页。两个历史可写参数保留 256、60 的读值。未模拟未播种的物理设备，也未对混合过程作独立密码学审计。

## 持久化与 Debian

[启动头](../../tests/abi/guest/arm_alpine.py)在 0x11f0d0 保存可选挂载路径长度，字节从 0x11f100 开始，限制在 argv 之前。零长度沿用 /tmp。只允许[精确匹配空归档目录](../../guest/common/store.rs)，不跟随链接，不覆盖已有文件树。通知使用实际父目录和末级名称。仅改变单卷在 Guest 中的挂载位置，提供方仍按原句柄操作同一私有树，TRMOBJ12 和磁盘格式保持不变。

[Debian 验收](../../tests/abi/guest/arm_default.py)从允许失败列表删除种子服务。在原 /tmp 布局下，/var/lib 只读，加载成功但关机保存进程退出 1，尽管停止作业结果为 done。新增 `--state` 组将卷挂在 /var/lib，启用发行版 tmp.mount，并额外检查保存进程退出 0、单元回到 dead、随后卸载状态卷。每次关机后独立重新挂卷，确认种子非空、权限 0600，并比较两次关机后内容的摘要。测试不输出种子或摘要。

## 结果与下一步

- macOS、Linux 各通过 2 项通用熵源单测、Clippy 和工程依赖边界检查。六种内核镜像通过布局及指令检查。原生 AArch64 Linux 通过 [9 个对照场景](../../tests/abi/guest/arm_random.c)。发生跨页错误时，Linux 的短读可能在页尾前的机器字停止，测试要求有进展且不越过有效范围。
- HVF、嵌套 KVM 各通过 50 组回归及 24 次管理器相关启动。每端三种镜像，各 17 个随机设备场景及 9 种非法挂载输入，共 102 次随机设备验证、54 次启动拒绝验证。冷页审计核对两个块的读取，权限拒绝不取用户页。HVF 首轮归档上限用例遗漏两个新设备名额，修正输入后复验 16,384 个总节点可加载，超限一个节点被拒绝。
- 两端共完成 72 次 Debian 启停，含原布局 24 次和持久化布局 48 次，有无控制台及两种传播设置。36 份控制台日志均保留 journald 就绪、看门狗、刷新和 initctl 监听。120 份删改载入、保存或卸载事件的日志均被拒绝。tmpfiles-setup 仍以单元允许的 65/DATAERR 退出。运行器仍记录 ENOSYS 220、230、280。
- 只读 /var/lib 下 logind 报 238/STATE_DIRECTORY，可写后进至 226/NAMESPACE。独立 HVF 跟踪显示 unshare 和根目录传播设置成功，接着将 / 递归绑定到 /run/systemd/mount-rootfs 时返回 EOPNOTSUPP。[挂载入口](../../guest/aarch64/files/mount.rs)只接受已有挂载对象，尚未覆盖归档根目录。ldconfig 仍缺少发行版二进制。未验证 WHPX 或 Firefox 性能。

## 复现

沿用[前批](common-kernel-guest-arm-fifo-20261215.md#复现)的运行器、Debian 输入和探针编译方式，编译 arm_random.c。重新运行 arm.py 生成整数、SIMD 和向量破坏镜像。原生 Linux 对照用普通用户运行，在 arm_random.py 后添加 `--native`。

```sh
cargo test --locked -p trames-kernel --no-default-features --features guest-entropy --lib entropy::tests
python3 -B tests/abi/guest/arm_random.py "$runner" "$root" target/random-probe "$integer" "$simd" "$clobber"
for layout in '' '--state'
do
    python3 -B tests/abi/guest/arm_default.py $layout "$runner" "$systemd" "$overlay" "$integer" "$simd" "$clobber"
    python3 -B tests/abi/guest/arm_default.py $layout --private-run "$runner" "$systemd" "$overlay" "$integer" "$simd" "$clobber"
done
```
