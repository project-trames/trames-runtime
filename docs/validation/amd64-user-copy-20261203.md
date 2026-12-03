# amd64 用户复制 ABI

日期：2026-12-03。分支：`research/amd64-kvm`，基于 `7d76cc37`。
本批统一当前已适配 amd64 syscall 的用户字节访问规则；没有 amd64 指令执行或 KVM 设备验收。

## 编译期选择与内存模型

`trames_memory::UserAbi` 提供静态关联类型与内联工厂：

- Aarch64Abi 的 User/Owner 就是原 M/Memory；不创建包装对象，不保存架构标签。
- X86_64Abi 使用只借用原 provider 的 `X86_64UserMemory<M>`，按既有四级页表 profile
  校验未去标签的地址及完整操作范围。用户区上界保持 `2^47 - 4096`；LAM/LA57 未启用。
- 原内存提供者继续负责权限、COW、文件 backing、缺页等待、原子操作及内存次序。
  视图只做 ABI 地址域校验，不新增权限策略、全局锁、服务线程或内存 loan admission。
  原子及 chunk 操作转交原提供者，不把普通字节复制改成强一致或串行访问。
- `UserMemoryAccess` 明确暴露同一 mm 的结构修改权限。没有实现 Deref，避免通用字节
  handler 隐式绕过视图、直接调用 Memory 的 ARM 去标签方法。

`CpuMemory` 增加默认保持旧行为的 user_pointer/check_user_range；通用 CString、时间复制、
内核复制辅助函数与保留输入/输出的装饰器传递这些能力。amd64 不会在 helper 中先丢掉
顶字节，再把已经变成低地址的值交给检查器。ARM 的去标签规则保持原样。

数组、u64 和 chunk 访问转发原提供者的快路径，不重新使用通用的零初始化数组回退。
校验落在普通 read/write/check/chunk 访问边界；不会先遍历任意 syscall 的所有参数。
FD、flags、clock ID 等原有错误顺序因此保留。异步 I/O 的地址域预检不访问 backing 页，
防止在已知无效地址上先消耗 pipe/stdin 数据；实际缺页、权限和部分复制仍按原路径处理。
这与 [Linux uaccess][uaccess] 和 [read/write][rw] 中的地址域检查/实际复制分层相对应，
不声称本批重写了所有既有 Linux I/O 语义。

## 已接入范围

amd64 solo 前端的公共/共享分派在入口只选择一次关联类型，此后实际字节 handler 使用
该视图，包括路径、scalar/vector I/O、pread/pwrite、stat 家族、readlink、getdents64、
pipe 输出、getrandom、时间输出与退出的 clear_tid 写入。映射编辑显式使用原 mm owner，
继续执行上一批的 amd64 映射 ABI。

内核的 `ControlCallFor<A>` 也静态选择用户视图，涵盖已提供的 rt_sigaction、
rt_sigprocmask、rt_sigpending、sigaltstack；Actions/AltStack 与输入复制进度继续共享。
TLS ArchPrctl 的 GET 通过同一写入边界校验输出，不再另做一份相同范围预检。
信号帧/rt_sigreturn 已有的固定头部和 FP 区域校验继续使用相同 GuestAbi 用户上界。

保留复制的 Reader、Capture、Writer 和内核 Copies::View 都传递指针 ABI，等待时不
重新解释架构。有效低地址的缺页、部分读写、输出前后的状态变更与原资源责任不变。
例如 rt_sigaction 更换 handler 后 oldact 输出失败，仍保留已经完成的 handler 更新。
目录输出继续按原记录边界执行；没有添加一个会改变错误顺序的全缓冲预检。

## 验证

| 检查 | 结果 |
| --- | --- |
| 新用户视图单元测试 | 3 项通过；包含原 ARM 类型、标签/高地址拒绝、跨边界和普通权限/字符串访问 |
| Linux 全量测试（native-code） | 580 通过，1 项既有 ignored；新增 8 项 syscall 指针测试及 1 项保留 Reader 测试 |
| Memory 全量测试（native-code） | 366 通过，3 项既有 ignored |
| kernel 全量测试 | 219 通过，含两个新的 amd64 signal 输入/输出地址测试 |
| 类型 compile-fail doctest | amd64 用户视图不能作为裸 Memory 隐式传入；通过 |
| 严格 Clippy | Memory/kernel/Linux all-targets、native-code、-D warnings 通过 |
| Linux 双架构检查 | x86_64-musl / aarch64-musl all-targets、native-code cargo check 通过 |
| Apple 原调用方 | session + interpreter all-targets cargo check 通过 |
| 优化消费者 | ARM/amd64 不引用对方 ABI；ARM 用户读取与直接 Memory 读取生成相同代码 |

测试在原始 Memory 中刻意映射了超过 amd64 用户上界的地址，确保拒绝来自 ABI 校验，
而非“碰巧没有页面”。也验证标签不会改写低地址哨兵、无效 I/O 不消耗文件/pipe 数据或
目录位置、无效管道输出不泄漏 FD、非法 flags/FD/clock ID 的原有错误顺序，以及普通
跨页短读和信号输出失败的状态保留。未把全部错误都替换为提前的 EFAULT。

末次补齐 typed accessor 转发后，定向复测 Memory 的 3 项用户视图测试与 Linux 的 8 项
指针测试，并复查 Memory Clippy/双架构编译；复用其他未受影响的通过结果。
优化检查是编译产物证据，不是 syscall 吞吐/KVM 周期基准。日志与源文件 hashes 存于
同名证据目录；vendor smoltcp 和 Apple ranlib 的既有警告仍保留。

```sh
cargo test --locked -p trames-memory --lib --features native-code
cargo test --locked -p trames-linux --lib --features trames-memory/native-code
cargo test --locked -p trames-kernel --lib
cargo clippy --locked -p trames-memory -p trames-kernel -p trames-linux --all-targets \
  --features trames-memory/native-code -- -D warnings
cargo rustc --locked -p trames-linux --example syscall-aarch64-codegen -- -C opt-level=3 --emit=llvm-ir
cargo rustc --locked -p trames-linux --example syscall-amd64-codegen -- -C opt-level=3 --emit=llvm-ir
python3 tests/abi/check-static-codegen.py /path/to/cargo-target --out /tmp/amd64-codegen.json
```

## 后续边界

这不等于整个 Runtime/session 已迁移到 amd64。现有 ARM worker/direct 入口仍由 ARM
session 使用；未来 amd64 worker 必须同样携带其静态用户视图，不能直接传原 Memory。
新视图是内核用户复制接口，没有启用 amd64 解释器或导出用于 amd64 指令执行的裸指针缓存。

当前 amd64 allowlist 之外的 legacy 家族还保留显式 owner_mut 路径：io_uring、BPF、
mmsg、advanced file calls、VMA naming、mempolicy 等。扩展前必须把相应字节复制迁入
用户视图并补验证，不能仅把新编号加入 allowlist。公共裸 Memory API 继续支持原 ARM
地址空间，不能将其单独作为 amd64 guest 访存实现。

clone/exec task 生命周期、restart/rseq/seccomp/ptrace 接入及 vCPU 状态应用仍待后续批次。
用户复制 ABI 测试不能代替真实 amd64 KVM 进程启动、FS/GS 切换或页表权限验收。

[uaccess]: https://github.com/torvalds/linux/blob/v6.18/arch/x86/include/asm/uaccess.h
[rw]: https://github.com/torvalds/linux/blob/v6.18/fs/read_write.c
