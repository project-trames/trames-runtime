# M4 首次特权执行与嵌套缺页

[通用内核计划](../roadmap/trames-kernel-tramix-20261213.md#guest-内核同步与互斥锁) · 2026-12-14

## 运行结果

`4fb5cfbe` 首次在 amd64 KVM 运行。随后两台机器使用相同的两份 RAM 文件。每次运行都只调用一次对应的 vCPU 运行接口，唯一返回测试进程的事件是 32 位 OUT，端口 `0xf4`，结果 `0x4d340001`。WHPX 运行于 Windows 开发机的独立测试进程，未替换任何产品安装。

| 内核 | KVM 停止 RIP | WHPX 停止 RIP | 最终内核反汇编检查 |
|---|---|---|---|
| A 整数 | 0x10de9 | 0x10de9 | 1,378 条 |
| B SSE2 | 0x118c9 | 0x118c9 | 2,003 条 |

这说明此次运行未要求用户态虚拟机管理器处理短调用和这两次缺页。硬件到 hypervisor 的退出次数没有测量，尚无吞吐、尾延迟或应用性能结论。A 和 B 共用的静态用户 ELF 逐字节相同，SHA-256 为 `bec2eebef8b18c37f22a8e3d51ab5718ae323af508b2154576d69c2250beceb9`。

## 边界

- 受信测试映像固定使用 2 MiB 内存、一个 vCPU、一个初始任务。构建器装入两个静态 ELF 并准备初始页表。Guest 设置 GDT、TSS、缺页门和 SYSCALL 入口，切到 CPL3。内核主栈常驻 64 KiB，两侧留空。用户程序将 RSP 暂时指向未映射地址，设置 DF 和 CF，验证切栈、返回位置和标志，检查其余通用寄存器。
- 测试入口只识别 getpid、gettid、sched_yield 和测试退出，未知调用返回 ENOSYS。短调用使用通用任务 ID 查询。让出时在 Guest 短锁内使用通用放置算法选择同一个任务。编译器可常量折叠固定身份，不能用它代表实际多任务调用成本。
- 用户首次读取一页已预留的零页，写后再读。让出时特意在取得队列锁前访问另一页内核专用的预留页。两次缺页分别使用自己的驻留状态和短锁，检查错误码、权限与首次访问，写入页表并在本 CPU 失效。其余缺页失败。尚无通用地址空间、弹性内存和多核失效。
- A 检查最终内核无浮点和向量指令。B 根据同一裸机目标重建 core 和 alloc，允许 SSE2，每次进入使用独立的栈上 FXSAVE64 区，设置已知内核浮点环境并主动覆盖向量。用户比较 x87、MXCSR 和 XMM0–15，嵌套缺页还须保留外层内核的 XMM15。两版均未开启 OSXSAVE。AVX、任务迁移、异步中断、紧急栈和恢复中断测试仍待实现。

## 复现

在 Runtime 根目录使用仓库指定工具链、rust-src、llvm-tools、x86_64-unknown-none 与 clang。以该批提交复现。运行器只接受配套受信映像，分别在支持 KVM 与 WHPX 的 amd64 主机用普通用户限时运行，Windows 使用 x64 开发命令行。

```sh
python3 -B tests/abi/guest/build.py
python3 -B tests/abi/guest/build.py --simd
cmp target/{x86_64-unknown-none,guest-sse}/release/guest-user
cc -pthread -Wall -Wextra -Werror -O2 tests/abi/guest/kvm.c -o target/guest-kvm
for dir in x86_64-unknown-none guest-sse; do
    timeout 8 target/guest-kvm "target/$dir/release/guest.ram"
done
```

```bat
cl /W4 /WX /O2 tests\abi\guest\whpx.c WinHvPlatform.lib
whpx.exe target\x86_64-unknown-none\release\guest.ram
whpx.exe target\guest-sse\release\guest.ram
```

复查原有通用内核独立链接与边界，AArch64 和 amd64 分别检查 102,652 和 115,734 条指令。此次未改变 Hosted 产品执行路径。
