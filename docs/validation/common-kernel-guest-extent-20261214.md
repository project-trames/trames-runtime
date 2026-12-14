# 双核匿名内存按段扩容与归还

[通用内核计划](../roadmap/trames-kernel-tramix-20261213.md#guest-内核同步与互斥锁) · 2026-12-14

## 范围与结果

实现提交 d9067072。amd64 双核测试镜像保留 448 个常驻匿名帧，另外 64 个 4 KiB 帧在启动时没有二阶段映射。第一次需要时由启动核向宿主申请 256 KiB，全部空闲时归还。固定内存构建继续使用原来的整页池和 2 MiB 内核直接映射。

Linux KVM SSE2、Windows WHPX SSE2、WHPX AVX、WSL2 KVM AVX 各运行纯整数和 SSE2 内核。AVX 表示用户寄存器配置。8 组共 88 次启动，完成 1,056 次扩容和 1,056 次归还，另外 24 次拒绝或失效回执。运行器共处理 2,136 个区间请求。第二颗核的本地缺页完成计数合计 46,192。

| 每次动用的新增页数 | 单配置 16 轮申请和归还请求合计 | 8 组第二颗核本地缺页合计 |
|---:|---:|---:|
| 1 | 32 | 0 |
| 8 | 32 | 896 |
| 32 | 32 | 3,968 |
| 64 | 32 | 8,064 |

首个新增页由启动核写入，子线程在另一颗核写余下各页。逐次断言第二颗核只进运行器一次，启动核入口次数等于区间请求数加一。该计数只覆盖宿主用户态运行器。WHPX 满段连续跑 64 轮的每轮平均耗时为 5.92–6.09 ms，包含填满常驻池时的 448 次零页转写和跨核失效、两次宿主操作、校验与清理，不能当作单次映射延迟或应用帧时间。

## 所有权与故障验证

- KVM 使用第二个内存槽。WHPX 映射和撤销指定 GPA 范围。两端归还后分别执行保护和丢弃、取消物理提交。提供方在每次授权前填入非零内容，Guest 获得独占帧后再清零。宿主只接受预定区间和递增序号。
- Guest 收到本轮确认后才安装内核别名并发布可用位图。分配中的候选帧、已映射帧和等待失效确认的帧均占用位图中的一位。收回前用一次原子比较交换同时检查全空闲并关闭新分配，再撤掉别名并完成本地和对端失效。已交还执行槽的核在下次运行用户任务前重装 CR3。
- 对端持续读最后一页时先释放其余页，再把最后一页改成 PROT_NONE 并恢复，内容保持不变。最后一次 MADV_DONTNEED 后才允许宿主撤销授权。测试运行器在归还点独立检查用户与内核页表，包含不可访问但仍拥有帧的叶项。
- 首次拒绝、无效序号和重放已归还区间的成功回执各 8 次。第二次写回仍被拒绝，没有重复请求。macOS 上的 QEMU 系统模式还验证了四种构建在无有效回执时均不安装别名。
- 单独验证第二颗核先遇到缺页，以及 clock_gettime 的输出落在常驻页与待扩容页的交界。初版后者返回 EFAULT，KVM 记录区间请求数为零。现先检查两个跨度，需要补充时将原始调用转给启动核，避免在迁移前写入半个时间值。测试同时核对额外的调度迁移。
- 同轮回归覆盖 48 次持锁暂停、固定内存双核共享映射、单核入口和负例。原生 amd64 Linux 验证双线程 ELF。两版内核分别检查机器码，用户 ELF 逐字节一致。

## 复现

在 Runtime 目录构建。原生对照与 KVM 运行需要 amd64 Linux。

```sh
python3 -B tests/abi/guest/build.py --smp --elastic
python3 -B tests/abi/guest/build.py --smp --elastic --simd
a=target/x86_64-unknown-none/release/smp/elastic
b=target/guest-sse/release/smp/elastic
cc -pthread -std=gnu11 -Wall -Wextra -Werror -O2 tests/abi/guest/kvm.c -o target/kvm
python3 -B tests/abi/guest/elastic.py --native "$a/guest-elastic" target/kvm "$a/elastic.ram" "$b/elastic.ram"
```

AVX 版两条构建命令加 --avx，路径改用 release/avx/smp/elastic。Windows 用 cl /O2 /W4 /WX tests\abi\guest\whpx.c WinHvPlatform.lib 编译，替换运行器并省略 --native 和对应 ELF。复制运行器源码时一并携带 timing.h 与 extent.h。

## 限制

这次验证只启用一个固定位置的可归还区间，按需同步补充，空闲立即归还。拒绝在该次启动内终止补充尝试。尚未覆盖多区间水位、宿主指定回收目标和期限、设备固定页、文件脏页回写或完整 Linux 内存压力语义。产品尚未切换到此镜像。
