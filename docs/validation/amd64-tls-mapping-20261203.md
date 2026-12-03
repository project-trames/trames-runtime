# amd64 TLS 与映射 syscall 基础

日期：2026-12-03。分支：`research/amd64-kvm`，基于 `f69b4170`。
本批继续实现不需要 KVM 设备的 guest ABI；仍没有 amd64 vCPU/session 或 Windows host 执行。

## 原任务 TLS

`trames_kernel::x86_64::ArchPrctl` 接受 `SyscallEntry<X86_64Abi>` 的 158 号，支持
ARCH_SET_FS/GS、ARCH_GET_FS/GS。ARM entry 不可传入该 API，x32 编号不被接收。
选项按 Linux 的 int 参数截断；未知选项返回 EINVAL。

SET 更新调用方拥有的 `X86_64UserState`，同时清零对应 selector，允许基址尚未映射。
基址超出当前用户地址域返回 EPERM，并保留原状态。GET 校验 8 字节输出地址，拒绝
非 canonical 地址与顶字节标签；普通复制错误返回 EFAULT。
GET 在首次接受时捕获原值，保留可恢复输出与 PageFault，等待后不重新读取另一个值；
重复完成不会重新执行 SET。没有读取或修改宿主 FS/GS，没有新锁或资源服务线程。

`X86_64UserState` 新增 FS/GS selector，普通 clone 快照保留基址且后续修改彼此独立。
`for_exec(entry, stack)` 产生清空 TLS/FP/寄存器的基础新上下文，设置 RIP/RSP/RFLAGS。
这提供 exec 的架构状态构造器，不代表 clone/exec task 生命周期已经接入。

后端必须在原任务上保留 ArchPrctl 对象，在缺页时处理其 fault 并继续 check；最终把
更新后的保存值应用到正确 vCPU。158 没有塞入不持有 CPU/TLS 上下文的 Linux solo 文件
dispatcher；该 dispatcher 仍对 158 返回 ENOSYS，调用方须先走原任务的 ArchPrctl 入口。
CPUID faulting、FSGSBASE 能力配置、LAM、CET 与 XCOMP 管理未在本批实现。
语义依据 [Linux process_64.c][tls] 与 [prctl UAPI][prctl]。

## 映射 ABI

amd64 solo 前端新增 9/10/11/12/25：mmap、mprotect、munmap、brk、mremap。
`LinuxMemoryAbi`、`prepare_mmap_for<A>`、`admit_mmap_for<A>` 等采用静态泛型分派。
共享 syscall 主体也通过 `syscall_for<A>` 单态化，避免 amd64 的共享文件分派带入 ARM 映射助手。
生成分派/识别表的宏新增静态类型参数形式，旧调用形式保持原样。
ARM 兼容入口直接选择 Aarch64Abi，保留原标签处理、游标行为和原 Memory 校验。
没有保存运行时 architecture 字段，没有按 host target_arch 判断 guest ABI。

- amd64 的映射输入保留全部地址位，不能用 ARM 顶字节标签访问低地址映射。
  固定放置和区间扩张须留在当前用户域；无效目标在修改原映射之前被拒绝。
- 根据四级页表的 Linux 默认映射窗口，将基础 profile 上界从最初的 `2^47` 收紧为
  `2^47 - 4096`，保留顶部 guard page。ELF、signal/TLS 和映射复用该常量；LA57 未启用。
- 支持 MAP_FIXED 替换和 MAP_FIXED_NOREPLACE 的原冲突处理；实现 MAP_32BIT。
  自动搜索使用 1–2 GiB 窗口，空闲的低地址 hint 也可接受；MAP_32BIT hint 向上对齐，
  普通 hint 向下对齐；固定映射忽略 MAP_32BIT 的窗口限制。
- mmap 继续使用原文件 capability、offset、共享 backing/COW、惰性匿名映射、
  reservation、内存额度与对象锁。等待后保留原 FD 对应对象，不因 FD 被替换而重新选文件。
  冲突后的重新选址使用同架构窗口；没有另建分配器或内存服务。
- x86 基础页权限中 WRITE 或 EXEC 隐含数据可读，PROT_NONE 仍不可读/写/执行。
  对 /proc 映射报告保留应用请求的读权限；没有为了描述执行专用页而错误限制硬件访问。
  ELF 段按同一规则处理，完整匿名 BSS 页继续保持原 brk 风格权限。
- mprotect、munmap 复用原保护/回收实现，brk 保留失败时返回旧 break 的规则；
  mremap 复用原页移动/共享别名及锁定额度，增加 amd64 区域边界约束。

地址窗口与 MAP_32BIT 依据 [Linux sys_x86_64.c][mmap]、[page_64_types.h][pages]。
分配地址仍属于 Runtime 的现有布局策略，未模拟 Linux 完整 ASLR/top-down 选址。
共享实现原来未支持的 MAP_GROWSDOWN、hugetlb、MREMAP_DONTUNMAP 等仍未实现；
本批未新增较新的 MAP_ABOVE4G，也未接入 READ_IMPLIES_EXEC、pkeys 或 LAM。

本批只闭合上述映射参数和 TLS GET 输出的 amd64 地址边界。普通 read/write/iovec 等
用户复制路径仍须统一 guest 指针规则；底层 Memory 保留原 ARM 的 TBI/48 位能力。
因此当前代码尚不能作为完整 amd64 CPU 访存模型直接启用，不能据此声称任意 syscall
指针已具备 x86 语义。其余内存调用如 madvise/mincore/msync/mlock 仍待逐批适配。

## 验证

| 检查 | 结果 |
| --- | --- |
| 新增映射行为测试 | 8 项通过；涵盖边界/标签、MAP_32BIT、权限、brk、remap、COW/共享、FD 替换 |
| kernel / execution | 217 / 5 项通过，包含 3 项新 TLS 测试和已有 7 项 amd64 signal 测试 |
| ELF | 14 项通过，含新 x86 隐含读权限与 /proc 报告校验 |
| Linux 全量回归 | 571 项通过、1 项既有 ignored；静态泛型共享分派修改后重跑 |
| 类型 compile-fail doctest | syscall、ELF、ArchPrctl 各 1 项通过 |
| 分派宏 | 原调用形式和静态类型参数形式共 2 项通过 |
| Clippy | 五个受影响 crate 的 all-targets、-D warnings 通过 |
| Linux 双架构检查 | aarch64-musl / x86_64-musl all-targets cargo check 通过 |
| Apple 调用方 | session + interpreter all-targets cargo check 通过 |
| C UAPI oracle | TLS 选项、mapping 编号/flags/prot/remap flags 编译断言通过 |
| 优化 LLVM IR | 两个独立消费者不引用对方 ABI；amd64 地址适配直接返回原值，ARM 保留原掩码 |
| ELF/vDSO oracle | 实际 EXEC/PIE 装载、vDSO 符号/版本/汇编字节继续通过 |

Linux 全量中的失败来自原测试把 9 号 mmap 列为“未实现”，本批已实现该号。
改为检查仍未实现的 28 号 madvise；映射行为由新增 8 项测试独立验证。
随后因共享分派主体泛型化，重跑 Linux 层回归；未重复 CPU/图形验收。
vendor smoltcp 和 Apple ranlib 的既有警告保留。

本批未修改 session 既有的 8 参数 sleep_wait；上一批记录的严格 session Clippy 问题仍在。
新增行为代码没有 unsafe、宿主专用 API 或新增链接依赖。

```sh
cargo test --locked -p trames-kernel -p trames-execution -p trames-elf --lib
cargo test --locked -p trames-linux --lib abi::memory_tests
cargo test --locked -p trames-linux --lib abi::tests::unsupported_calls
cargo test --locked -p trames-kernel -p trames-execution -p trames-elf --doc
cargo clippy --locked -p trames-kernel -p trames-execution -p trames-elf -p trames-linux --all-targets -- -D warnings
cargo rustc --locked -p trames-linux --example syscall-aarch64-codegen -- -C opt-level=3 --emit=llvm-ir
cargo rustc --locked -p trames-linux --example syscall-amd64-codegen -- -C opt-level=3 --emit=llvm-ir
python3 tests/abi/check-static-codegen.py /path/to/cargo-target --out /tmp/amd64-codegen.json
python3 tests/abi/check-amd64-base.py --out /tmp/trames-amd64-base --uapi /path/to/ndk/sysroot/usr/include
```

C oracle 使用 kernel UAPI，仅编译不运行 guest。同名证据目录记录日志、IR/oracle 摘要
和源文件 hashes。下一批优先统一 amd64 用户复制地址规则，再处理 clone/exec 的原任务
生命周期；KVM 上的 FS/GS 切换、页表权限和真实进程启动仍需设备验收。

[tls]: https://github.com/torvalds/linux/blob/v6.18/arch/x86/kernel/process_64.c
[prctl]: https://github.com/torvalds/linux/blob/v6.18/arch/x86/include/uapi/asm/prctl.h
[mmap]: https://github.com/torvalds/linux/blob/v6.18/arch/x86/kernel/sys_x86_64.c
[pages]: https://github.com/torvalds/linux/blob/v6.18/arch/x86/include/asm/page_64_types.h
