# 通用内核共用地址空间索引与按需扩栈

[通用内核计划](../roadmap/trames-kernel-tramix-20261213.md#guest-内核同步与互斥锁) · 2026-12-16

## 共用哪部分

- ARM 动态 Guest 直接持有 `trames-memory::RegionLayout`，包括 Hosted 已使用的权限索引、来源边界和布局变更前的映射计数检查。删除 `trames-execution/src/memory/mapping/ranges.rs` 和低地址区的 `[bool; ENTRIES]`。原来的随机差分和拆分回滚测试随实现迁到通用内核。
- 高低地址区、ELF、brk 与初始栈进入同一个索引。虚拟大小直接读取累计字节数，fork 共享持久树根，页表、文件帧和 COW 仍归原执行后端。Guest 的 `/proc/sys/vm/max_map_count` 使用与 Hosted 相同的初始策略和数值范围。降低后仍允许减少 VMA 数的编辑。
- 参照 Linux [setup_arg_pages](https://github.com/torvalds/linux/blob/master/fs/exec.c) 与 [expand_downwards](https://github.com/torvalds/linux/blob/master/mm/vma.c)，共用初始参数页之外最多 128 KiB 的扩展，以及缺页地址取整、相邻映射、256 页保护间距、权限分段和实时栈软限额。PROT_NONE 仍占用自身区间。Hosted 将 vDSO 和 vvar 放在信号跳板上方，防止限额调高后栈撞上随机落在下方的映射。
- Hosted 每个执行视图绑定发起任务的原始限额。仅在真正的未映射访问上检查资格，按页和策略合并请求，经已有的页等待和 mm 维护路径复核后一次发布，保留缺页地址和原指令。撤销映射、调低限额及退出都要重新判定。硬件元数据探测不触发增长。
- 动态 Guest 仍由单个 vCPU 持有当前地址空间。用户复制、控制台及 futex 字访问在固定窗口锁外处理动态缺页，固定窗口的并发访问保留原来的锁。没有添加宿主锁、后台线程或轮询。

## 验证

- macOS 和 Linux ARM64 各 23 项定向测试通过，覆盖区间、来源、映射计数、exec 栈、vDSO、同一地址空间的独立限额、稀疏计费、硬件缺页取消与 fork。
- Hosted 另验初始栈、信号返回和单 CPU 执行器的存储指令重试。64 MiB 限额下写入并读回 40 MiB 深处的数据，8 MiB 限额下同一程序以 SIGSEGV 结束。初版用例误用需要多个可运行任务的测试入口，改用产品入口验证。
- HVF 与嵌套 KVM 各通过 8 组稀疏场景和 26 组映射场景。另验大参数 exec、启动向量及截断输入。原生 Linux ARM64 对照 4 组稀疏与 18 组映射。仅在独立 Guest 实例内改写 sysctl。压低后高低地址区拆分均失败且原权限不变，恢复后单一区间拆为 65,539 段，子进程合并并写入，父进程仍保持原权限和内容。
- 原生 Linux、HVF Guest、KVM Guest 另测提高软限额到 64 MiB，直接写栈顶下 40 MiB，sysinfo 再向下写一页，降到 8 MiB 后越界写返回 EFAULT 且原数据保留。
- ARM 裸机镜像检查 357,301 条指令，amd64 裸机内核通过编译检查。执行边界审计 1,089 个文件，受审计通用路径中直接引用 std 为零。

## 仍需迁移

ARM 动态 Guest 的页描述符、文件映射来源、地址窗口和物理页供应仍由旧后端持有。Guest 调整 RLIMIT_AS、完整 MAP_GROWSDOWN、锁页配额与多 vCPU 动态 Guest 仍需后续验证或接入。Hosted 栈增长当前使用已有 mm 汇合点，未测高竞争性能。本批未运行 WHPX、桌面负载或全量 gVisor。
