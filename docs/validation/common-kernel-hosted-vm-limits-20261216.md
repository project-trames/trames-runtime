# 通用内核的进程资源策略与虚拟地址空间限额

[通用内核计划](../roadmap/trames-kernel-tramix-20261213.md#guest-内核同步与互斥锁) · 2026-12-16

实现提交 `9633a0ff`。

## 复用范围

- `trames-kernel::limits::Policy::initial` 统一建立初始软硬限额，启动端提供文件、描述符、可锁内存和消息队列的初始配置。ARM 动态 Guest 删除基于映射窗口总长度的默认限额。地址空间默认软硬限额均为无限，实际可用的用户地址区间由页表布局决定，参见 [Linux 初始限额](https://github.com/torvalds/linux/blob/master/include/asm-generic/resource.h)。
- 将原 VFS 的内存策略移到 `trames-memory::regions::MemoryPolicy`。Hosted 的缺页请求直接保留原子字段对象，移除临时的动态分派。Guest 在进程记录中内嵌同一类型，缺页期间不用重新借用任务。普通 fork 和 vfork 均复制调用者的限额，即使正在借用其他进程的页表。
- `RegionLayout::admits_growth` 在同一个索引版本上读出已映射字节和实际覆盖量。PROT_NONE 计入，固定替换只扣目的区间中已占用的部分，参考 [Linux mmap 的空间检查](https://github.com/torvalds/linux/blob/master/mm/vma.c)。无限额时跳过区间查询。两端的 mmap、brk 和缺页扩栈都执行此检查，Hosted 保留 mremap 和文件映射回调后的复核。
- exec 按新映像的映射量复核实时限额。Hosted 读取完成后的原始内存对象，Guest 使用已验证且互不重叠的 PT_LOAD 区间、解释器与初始栈。超过限额沿既有进程组退出路径交付 SIGSEGV。Guest 的立即完成与存储等待恢复均在释放文件对象借用后处理失败。

## 验证记录

- macOS 与 Linux ARM64 各通过 27 项内核、内存与 Linux 定向测试，覆盖限额交换、权限、虚拟空间、固定替换、mremap、栈增长和缺页撤销。另在两端各验证 7 项 Hosted 进程用例，包含异步读取期间调低限额、目标进程权限、执行器重试与 exec 成功路径。初版用例在清理前读取了最终退出状态，修正为分别验证已发出 SIGSEGV 终止请求、尚未发布最终状态。
- 同一 ARM64 程序在原生 Linux 通过 6 项，在 HVF 和嵌套 KVM 各通过 10 项。覆盖 64 MiB 限额下的固定替换与失败回滚、父子进程独立调整、vfork、降低限额后已有内容的保护和释放、堆与栈增长、exec 成功继承和失败后的 wait4 状态。
- 首次回归发现移除旧上限后，同名导入使稀疏映射误用低地址区大小，现直接按各窗口寻找可用区间。测量空闲页的两个函数分别放在单个代码页中，防止两次采样之间的取指缺页改变计费。
- ARM 镜像扫描 355,431 条指令，未见 hypercall。amd64 裸目标的内核检查和执行边界审计通过，审计范围 1,090 个文件。未重跑整套 gVisor、桌面或图形验收。

## 仍有差异

ARM 动态 Guest 仍是单 vCPU 验证。两端的 ELF 映射器、页表后端和等待机制仍有各自实现。尚未验证有限额时每一种辅助映射对应的精确 ELF 边界、并发修改时序、WHPX 与多 vCPU 动态映像。Guest 仍未支持所有其他资源限额的修改，例如 RLIMIT_DATA。
