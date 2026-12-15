# AArch64 Guest 共享匿名映射和跨进程唤醒

[通用内核计划](../roadmap/trames-kernel-tramix-20261213.md#guest-内核同步与互斥锁) · 2026-12-15

M6 代码 `e7476c85`。接续[现有挂载的配额调用](common-kernel-guest-arm-quotactl-20261215.md)。范围为单 vCPU 动态 AArch64 Guest。

## 共享匿名映射与等待

- [共享内存对象](../../guest/aarch64/memory/address/shmem.rs)在建立 [MAP_SHARED | MAP_ANONYMOUS](https://man7.org/linux/man-pages/man2/mmap.2.html) 时取得独立身份。映射长度决定索引深度，单页直接指向数据，多页用每级 512 项的稀疏索引。首次访问才从 Guest 物理页池取页。缺页路径无需 Rust 堆分配、宿主锁或新的服务线程。
- 低地址映射按区间保留对象，避免给每个页描述符增加指针。高地址映射与文件区间共用拆分和替换流程。父子进程可在 fork 前后首次访问同一页。稀疏页表用软件位区分共享页与需要写时复制的私有页，切换为 PROT_NONE 后保留原始关系。
- [MADV_DONTNEED](https://man7.org/linux/man-pages/man2/madvise.2.html) 释放当前映射的驻留引用，后续访问从共享对象重新取回同一页。局部 munmap 和 MAP_FIXED 分割区间并保留其余偏移。最后一个映射释放时回收索引与数据。sysinfo 和 /proc/meminfo 只对共享数据页计费一次，索引占用从可用物理内存中扣除。[/proc/self/maps](https://man7.org/linux/man-pages/man5/proc_pid_maps.5.html) 输出共享权限、偏移、inode、/dev/zero (deleted) 或 [anon_shmem:name]。
- [futex](https://man7.org/linux/man-pages/man2/futex.2.html) 的等待、唤醒和 robust 清理使用共享对象身份与字节偏移。卷文件使用 inode，归档使用固定内容起点，匿名对象使用独立序号。私有 futex 仍按地址空间查找。覆盖关闭 memfd 后通过不同虚拟地址的只读别名唤醒，以及新对象占用相同地址后不能唤醒原等待者。

## 预取标志与回归

首轮 2 TiB 映射在 HVF 收到 SIGBUS，在嵌套 KVM 超时。原生 Linux 通过。Guest 原来的文件预取判断把 0x4000 当成 MAP_POPULATE，复用该判断会触发对整段保留区的预取。已按 [Linux 标志位](https://codebrowser.dev/linux/linux/include/uapi/asm-generic/mman.h.html) 和 [mmap 的预取条件](https://github.com/torvalds/linux/blob/v7.0/mm/mmap.c#L529) 校正。0x4000 是 MAP_NORESERVE，0x8000 是 MAP_POPULATE，0x10000 是 MAP_NONBLOCK。成功建立映射后才尝试预装页表。

- [映射测试](../../tests/abi/guest/arm_maps.c) 原生 Linux 18 项，HVF 和嵌套 KVM 分别在 softfloat、SIMD、clobber 每种镜像运行 26 项，共 174 项通过。新增 6 项原生对照和每份镜像 7 项，共 48 项。包括 2 TiB 预留区跨层的 7 个页、EL1 管道复制、命名和权限切分、fork、futex，以及 Guest 独立运行的 128 轮分配和计费回收。
- [文件缓存测试](../../tests/abi/guest/arm_cache.py) 原生 32 项，六组 Guest 各在低地址和高地址运行 71 项，共 884 项通过。三段分离的文件映射分别用 MAP_NORESERVE、MAP_POPULATE | MAP_NONBLOCK、MAP_POPULATE。每次审计均只读最后一段的第 0、1、2 个 8 KiB 块，另有一次路径查找。
- [稀疏映射测试](../../tests/abi/guest/arm_sparse.c) 首次在两端的 usage 用例失败。旧断言假定读取零页无需分配页表，并预期超过 8 GiB 的预留失败。改用未触及的 4 TiB 起点，分别验证 4 GiB 跨层读分配 9 页页表、256 MiB 连续写分配 130 页页表及 65,536 个数据页，解除映射后回到原值。另验证超过 8 GiB 可预留、整个 48 位空间无法一次预留。原生 4 项和六组 Guest 各 7 项通过。
- 六份 ARM 镜像通过指令与布局检查。两端另通过 prctl、两组进程族、procfs、sysinfo、凭据、Debian、进程、seccomp、间隔定时器、静态 ELF、memfd 及 Firefox 版本和帮助测试。

## 同机工作台

Firefox 153.5.1 ESR 与 code-server 4.141.0 使用原来的 76 秒会话期限和 25 秒步骤期限。表中为每种镜像完成一次全流程的记录，单位为会话建立后的累计秒数。

| 宿主 | 镜像 | 工作台 | 保存 | 终端 | 监听 | shell 退出 |
| --- | --- | ---: | ---: | ---: | ---: | ---: |
| HVF | softfloat | 3.604 | 6.251 | 8.015 | 8.309 | 8.642 |
| HVF | SIMD | 3.625 | 5.918 | 8.16 | 8.448 | 8.784 |
| HVF | clobber | 3.533 | 5.984 | 8.09 | 8.374 | 8.715 |
| 嵌套 KVM | softfloat | 7.156 | 18.701 | 50.2 | 52.12 | 52.489 |
| 嵌套 KVM | SIMD | 7.653 | 17.434 | 39.194 | 39.941 | 40.26 |
| 嵌套 KVM | clobber | 7.18 | 15.129 | 24.917 | 25.692 | 26.025 |

HVF 三组首轮均通过。嵌套 KVM 的 softfloat 和 clobber 首轮通过，SIMD 首轮等待工作区信任提示超时。失败快照显示终端输入框获得焦点，界面处于受限模式。日志还有 GitHub 认证提供程序注册超时和 Open VSX 域名解析失败，因果关系未确定。单独复核 SIMD 后通过。嵌套 KVM 三组从关闭命令面板到检测到信任提示分别为 20.368、16.649、6.969 秒。这一延迟仍不稳定，不能用单次记录给 SIMD 方案排序。

六次完成的会话均验证编辑保存、终端输出、文件监听、95 个扩展及冷启动恢复的两份数据库。每次仍有一条强制清理套接字警告和 ENOSYS 425。Guest 尚未接入 io_uring 的建立、提交、注册及其资源生命周期。本批没有扩展静态 SMP、AMD64 或 Hosted 映射路径，没有测 WHPX、可见窗口帧率或网站吞吐量。
