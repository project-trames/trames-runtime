# AArch64 Guest 静态 ELF 与 Debian 启动验收

[通用内核计划](../roadmap/trames-kernel-tramix-20261213.md#guest-内核同步与互斥锁) · 2026-12-15

M6，Runtime `2e53767a`。在 Debian 13 软件包子集上运行原厂 default.target。补齐真实 ldconfig 和可写目录后，HVF 与 KVM 两端的控制台记录均无失败启动作业。普通传播和私有 /run 都完成重启、服务状态检查和关机。此前两个受限布局继续单独运行。

## ELF 入口与生命周期

- [启动与替换](../../guest/common/exec.rs)共用预检。ET_EXEC 保留固定地址，ET_DYN 使用重定位基址。有 PT_INTERP 时跳转到解释器，AT_BASE 记录解释器基址。静态程序的 AT_BASE 为零，直接执行自身入口。静态 PIE 的重定位由程序启动代码负责。保留入口、地址窗口、权限、文件范围和重叠检查。
- [分阶段装入](../../guest/common/exec/stage.rs)只对实际存在的解释器解析、取页和保留文件引用。程序段表按有效 PT_LOAD 增长，取消 16 段上限，仍受 ELF 解析器、地址空间和实际内存约束。冷读恢复继续核对 inode 与修订号。失败不提交新映射、不关闭原有描述符。
- 启动档案插入终端时修正实际输入编号。fork、切换任务、exec 和退出持有或释放程序及可选解释器。inotify 核对静态程序只有一次打开、访问、关闭，未打开动态加载器。最初程序仍从启动归档解析，存储卷在首个用户任务运行前挂载，之后可以从持久卷 exec。

## Debian 验收

- 新参数 `--state --ldconfig` 安装同版 libc-bin 中的 AArch64 静态 PIE。PID 1 首先用 dash、mount 和 cp 将配置放入 tmpfs，并为 /root、/var/log、/var/cache、/var/tmp、/var/spool 创建可写挂载，随后 exec 原厂 systemd。/var/lib 沿用可跨冷启动重开的卷。其余根目录仍为只读。未修改发行版服务的成功条件。
- 仅将 /etc 变为可写时，ldconfig 已能工作，tmpfiles 仍报告 73/CANTCREAT。独立诊断记录了创建 /var/log/README、/var/log/private、/var/cache/private、/root/.ssh、/var/spool 及更改 /var/tmp 权限时的 EROFS。新布局要求三个 tmpfiles 单元全部 0/SUCCESS，检查生成的目录和链接、缓存非空且 `ldconfig -p` 能解析出 libc.so.6、服务处于活动状态及各挂载停止结果。
- 两端共 120 次默认目标启停，含 48 次新配置、48 次仅挂载状态卷、24 次原始只读布局。每组包含有控制台和无控制台，状态卷布局每次用同一个卷连续启动两轮。60 份控制台记录及 612 次负向修改检查通过。新配置 24 份控制台日志均记录 `failed start jobs []`，另外 24 次无控制台运行用来宾内服务检查和冷重开标记确认。仅状态卷布局仍缺 ldconfig，原始布局还缺少 logind 的可写状态目录。
- 发行版允许 modprobe@configfs、drm、fuse 的非零退出。仍观察到回环地址重配受限和 ENOSYS 220、230、280。此次只覆盖单 vCPU 测试环境和所选软件包，未验证完整发行版、外部设备或桌面应用性能。

## 回归与复现

六种 AArch64 镜像通过指令、布局检查。两端各通过 53 套既有测试、24 次管理器启动和 27 次静态程序测试。Linux 原生对照通过固定地址、静态 PIE 和 20 段 ELF。Guest 还覆盖静态到动态再到静态的替换、最后阶段发现重叠、失败回滚、文件事件、可写文件执行和冷重开。

沿用[上一批环境](common-kernel-guest-arm-netlink-uevent-20261215.md#复现)。Debian 的 libc-bin_2.41-12+deb13u5_arm64.deb 已对照同一软件包索引核验，SHA-256 为 `889850625c686a6d0b26a8baee5fb96f33e9f3305882f3a6751bb4c9433063e1`。ldconfig 指向其解包目录的 usr/sbin/ldconfig。

```sh
clang --target=aarch64-linux-gnu -Wall -Wextra -Werror -O2 -ffreestanding -fno-stack-protector -fpie -c tests/abi/guest/arm_static.c -o target/static.o
linker="$(rustc --print target-libdir)/../bin/rust-lld"
"$linker" -flavor gnu -m aarch64elf -z max-page-size=4096 -static --image-base=0x400000 target/static.o -o target/fixed-static
"$linker" -flavor gnu -m aarch64elf -z max-page-size=4096 -pie --no-dynamic-linker target/static.o -o target/pie-static
python3 -B tests/abi/guest/arm_static.py "$runner" "$root" target/fixed-static target/pie-static "$integer" "$simd" "$clobber"
for mode in '' '--private-run'; do
    set --
    if [ -n "$mode" ]; then set -- "$mode"; fi
    python3 -B tests/abi/guest/arm_default.py --ldconfig "$ldconfig" --state "$@" "$runner" "$systemd_root" "$overlay" "$integer" "$simd" "$clobber"
done
```

在 arm64 Linux 上，arm_static.py 使用 `--native` 并省略后三个镜像参数即可单独运行原生对照。
