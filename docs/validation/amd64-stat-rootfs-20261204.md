# 原生 stat 续体与 rootfs ELF 校验

2026-12-04，独立 `research/amd64-kvm`，基于 `6c57296a`。

amd64 stat/lstat/fstat/newfstatat 现在转换为共享资源操作，使用原 PathQueries、
FileWork、快照、copyout 与 page-wait 游标。VFS 的 canonical 128 字节元数据保持
不变；retained task graph 的输出数组在编译期选择 ARM 128 字节或 amd64 144 字节。
没有新增架构 enum 或运行时 tag，ARM encoder 直接返回原记录。原生 solo frontend
与未被 direct 资源接管的 fallback 仍保留自己的 wire 编解码。

原生 fstat 受控用例在第二页等待后关闭并复用 fd，修改已写前缀，再恢复 copyout；
验证保留原 inode/size、nlink/mode 的原生偏移、144 字节尾部清零、前缀不重写且
不越过输出长度。普通 stat 的缺页和 OFD 生命周期语义继续复用原实现。
AT_EMPTY_PATH 的 null path 和 AT_FDCWD 查询在 shared 参数/路径准备中保持可用。

增加原生 legacy access/mkdir/rmdir/link/unlink/symlink/readlink/rename/chmod/chown
等参数转换，接回既有 *at 资源操作；同时补 getpgrp/getpgid/getsid/setsid/setpgid。
syscall 号与原参数仍保留在 CPU、seccomp 和 trace，转换只用于内部资源处理。
数字依据同一 Linux v6.14 syscall_64.tbl。

rootfs 的命令校验新增 validate_command_for<A>，脚本链最终 ELF 使用 A 的机器类型；
默认 validate_command 仍选择 AArch64。该入口不根据 ELF 自动切换执行器。
rootfs archive importer 本身未改；Linux KVM 接入者仍须固定一致的 task/CPU profile。

本机验证：amd64 copyout 定向 17 项、Session ABI/文件系统集成 5 项、默认 ARM
Direct I/O 412 项、Session lifecycle 30 项和所选 ELF 校验 1 项通过；Linux ARM
Session/Distro 检查、Apple Session 双 profile 和 Distro 严格 clippy 通过。
优化消费者验证 ARM retained stat encoder 与直接返回 128 字节记录合并为 alias，
先前的 user-copy/Session adapter 静态隔离 gate 也通过。

[记录目录](amd64-stat-rootfs-20261204/) 保存以上输出与源摘要。后续真实动态 musl、
BusyBox 与 rootfs 的硬件验收由 Linux 研究分支固定本提交后另记；以上数据测试不
替代硬件执行。完整 CLI、其他 wire 布局、图形和 debugger 等仍需后续接入。
