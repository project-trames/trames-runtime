# 通用 x86 页表、高半区适配层与按需映射

日期：2026-12-04。分支 `research/amd64-kvm`，前一提交 `962e7786`。
本批将适配层与四级页表从固定低地址实验提为 Runtime 可复用库，并在 amd64 PVE
执行普通 64 位地址上的 ELF、稀疏 mmap、撤销与重映射。生产 backend/session 仍未完成。

## 代码归属与映射生命周期

新增 [trames-x86_64](../../crates/trames-x86_64/README.md)，包含纯 x86 硬件控制逻辑：

- 4 KiB 可重定位 monitor，寄存器/mailbox/栈引用为 RIP-relative。
  统一布局头同时生成 Rust 常量；KVM 验证程序断言其 blob 前缀与库产物逐字节相同。
- monitor、GDT/IDT/TSS、mailbox、特权栈位于 `0xffffffffffff0000` 高半区的
  supervisor-only 页；低地址不再为适配层保留。真实 ring-3 读取高半区 mailbox
  继续产生保护 #PF，保留完整 64 位 CR2。
- 四级、4 KiB、非 global 页表支持整个选定用户域。页分配由泛型 `TablePage`
  提供，不含 Unix FD、KVM 类型或 Windows HANDLE。
- 叶权限分开控制 user、write、NX；父项允许权限由叶收紧。物理宽度由 transport
  提供，当前实验使用 36 位；LA57、PCID/PGE 和 huge page 不在本 profile 内。
- 分配失败撤回新链接；卸载后的空表放入 retired 队列，完成真实 TLB invalidation
  后才能释放/复用，不能把任意 VM exit 当 flush。KVM 实验只在完成 OUT 且确认
  可信用户出口时确认此前入口的 CR3 flush；pending OUT 期间禁止修改表代际。

库无解释器、Linux syscall 或运行时 ISA 标签。KVM FD/ioctl 仍在 transport。
这为后续 Linux 产品 backend 和 Windows WHP 留出同一个特权/页表实现，不表示
WHP 或原生 Windows host services 已实现。

## 原 Memory 的按需导出

Runtime integration 不再遍历整个 VMA 并预导出所有页：

1. 从空用户页表进入真实 ELF，#PF 的精确地址和 Access 回到同一 frozen View。
2. `export_hardware_page` 使用原 resident/COW/backing/quota 路径，直接导出 canonical
   backing；PTE 写权限取 `HardwarePageInfo::writable`，不能只看 VMA 的 write 位。
3. 可恢复缺页保留同一个 View，更新单页映射并原 PC 重试。每次停止都发布已发生
   的硬件写；旧绑定保留到下一次已证明 flush 的用户出口。
4. syscall/永久异常才撤销本轮用户映射、释放 View、commit，再操作原 Memory。
   只保留已触达 VA/Access 提示，下一轮重新校验元数据、权限与物理身份；已 unmap
   的提示被删除，提示不拥有旧字节或映射权限。
5. 已处理的 shadow #PF 不污染任务的 Linux last trap/error/CR2。
   本批永久权限错误继续经原信号队列/帧，没有被缺页机制吞掉。

没有按普通访存叠加权限检查、软件屏障或新服务线程。一般用户指令直接由同 ISA
硬件执行；页表/host byte access 仍遵守原 quiescence 和硬件存储借用边界。

## 真实地址与稀疏映射验证

| 区域 | 实际用户虚拟地址 |
| --- | --- |
| ELF code / signal handler | `0x400000` |
| ELF data / VFS 用户指针 | `0x100000000`，超过 32 位 |
| 用户栈顶 / signal frame | `0x7fffffffe000` |
| mmap 区域 | `0x400000000000`，长度 1 MiB |

父、子 Memory 各执行：原文件 I/O 与 mprotect → #PF/handler/rt_sigreturn，之后
通过真实 amd64 mmap syscall 建立 1 MiB 区域，只触达首尾两页；mprotect 第一页为 R，
读回两页数据，再 munmap。随后同地址 MAP_FIXED_NOREPLACE 重映射，guest 独立确认
首尾页均为零，最后再次 munmap 并 exit。陈旧物理数据/PTE/TLB 会使该检查失败。

合计 24 次 Linux dispatcher syscall、2 次 rt_sigreturn、14 次可恢复 demand fault。
整个实验累计只导出 13 个 canonical 4 KiB 页，未按 1 MiB VMA 大小填充 256 页。
实际控制页池累计分配 26 页、复用 181 次，结束时含 retired 队列共 12 页；
验证 retired 表在 flush 后确实回收。
数据 COW GPA 不同、父 marker 保留、RX/R 数据未变、dirty publication、FP/GPR/TLS
与 worker 销毁后的 Memory 存续继续通过。

## 验证与限制

- 页表纯数据测试 3 项：跨四级稀疏地址与别名权限、A/D 位、deferred retirement、
  allocation rollback 和地址拒绝。ARM 本机执行这些数据测试，不执行 x86 指令。
- PVE 实际使用同一库的 monitor 和页表，原 transport、双 context FP/TLS、
  9 组 native Linux 异常对照、真实 Runtime ELF 全部复验。
- Apple 与 Linux ARM 的受影响 all-targets 检查、Linux amd64 严格 Clippy 通过；
  前批未改变的 signal/ARM session 功能测试直接复用，不重跑完整 CPU/网络/图形矩阵。
- 全部本机交叉编译，PVE 仍为单 vCPU、一核 quota、896 MiB MemoryMax、测试 swap=0、
  60s 上限。最终约 280ms、CPU 230ms、峰值约 3.1 MiB、测试 swap=0。
  宿主 running、memory PSI averages=0，约 1230 MiB available。产物 SHA256 和各阶段日志见 [记录](amd64-kvm-paging-20261204/)。

当前 KVM transport 仍是单 worker、2 MiB private RAM 与 64 KiB canonical arena 的
有界接入，不是完整产品 backend。TablePage 的运行/引用/析构边界由 transport 负责。
尚未接通生产 global VM storage/import、多 worker 撤销、pending page 等待、任意位置
抢占、完整 task/clone/exec/scheduler 和 distro。动态 mmap 与信号的实际执行不能
替代这些门槛；main 与产品 runtime pins 保持不变。
