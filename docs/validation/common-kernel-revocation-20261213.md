# 统一变更区间与跨执行器撤销

2026-12-13 · [通用内核演进方案](../roadmap/trames-kernel-tramix-20261213.md) · Runtime `c72e7ed2` · Windows Dev `8e6d92e` · macOS `b821267` · Android `dfbc161`

## 生产路径

[变更区间](../../crates/trames-execution/src/memory/changes.rs)用 `core` 和 `alloc` 表达半开区间。没有历史时须重新验证缓存，空变更时无需验证。已经合并的日志可直接借用。对小范围编辑，按分片查命中的 2 MiB 块。遇到大范围变更时，改为遍历已缓存的块，避免按虚拟地址空间大小展开。每个块只迭代区间覆盖的叶项。amd64 与 AArch64 仍各自处理硬件描述符、跨 CPU 失效和旧页回收。

- JIT 保留宿主页粒度，按宿主页向外取整后合并，避免同一别名重复撤销。
- HVF 的 4 KiB 故障沿用 TTBR1 检查与 TTBR0 标签处理，在原映射读区间和分片锁中调用 `admit_hardware_page`。使用原始页内偏移，复用同一 Frame 的存储、权限和写入记录。发布写入成员后再安装描述符。原 2 MiB 路径保持独立。
- KVM 的 `guest-amd64` 也传给 Session 和发行版测试依赖，避免单独构建 KVM 用例时把两种用户 ABI 混在一起。

## 同一条操作序列

[共享用例](../../tests/abi/revocation.rs)在两个地址空间交替预热同一虚拟地址，执行降权、禁止访问、恢复权限、fork 后父进程写入、丢弃、同权限原址替换、解除映射和复用。检查目标字、旁页、独立地址空间、子进程内容以及错误类型、故障字节地址和访问方向。CPU 路径保留执行引擎，并检查错误 PC。原生函数走 NativeMemory 接口。操作之间按原有规则收回并提交 View。

| 执行路径 | 验证结果 |
|---|---|
| Mac 宿主解释器和原生函数 | 两项通过 |
| Linux ARM64 原生 JIT | 通过。36 次原生入口，15 次直接映射故障，12 次建立映射，3 次拒绝，0 条回退指令。无限预算模式不累计逐指令退休数 |
| Linux amd64 KVM | 真实 /dev/kvm 通过。额外 4 项通过，覆盖非活动根、部分丢弃、20 个并发读取者和活动 CPU 的 TLB 失效 |
| Windows amd64 WHPX | Dev 机器通过。额外 4 项通过，覆盖非活动根、历史过期后的 GPA 复用、部分丢弃和 20 个并发读取者 |
| Apple Silicon HVF | 签名后的默认与诊断构建均通过。额外 10 项通过，包含多核失效、共享文件、内存压力、代码发布和大页拆分 |

KVM 的 4 个工作线程进行了 96 轮主动失效，观察到 384 次中断请求，验证了通用寄存器和 SSE。机器不支持该用例的 YMM 验证。HVF 的 12 个 vCPU 完成 96 次编辑，检查了 31 个通用寄存器和 32 个 SIMD 寄存器。不同压力测试的计数不适合直接比较。

开启 `TRAMES_HVF_PROFILE` 后，HVF 共享用例记录了 11 次同步、14 次根切换、8 次叶项检查和 7 次撤销。计数来自实际同步和缺页路径，没有为了采样重新扫描页表。旧的私有根峰值和邻页预装槽位 7、11 保留为零。诊断特性关闭时相应代码不编译。

## 复测入口

- Runtime 的 `cargo test --locked -p trames-interpreter --test revocation` 运行解释器和原生函数。
- Linux ARM64 上用 `cargo test --locked -p trames-jit-v2 --features native-aarch64 --test revocation -- --nocapture`。另有 24 项 JIT 别名和共享内存测试通过。
- Linux amd64 上用 `cargo test --locked -p trames-kvm --features guest-amd64 --test revocation -- --ignored`。需可用的 KVM 设备。
- Windows 产品构建环境中用 `cargo test --locked -p trames-whpx --test revocation`。安装后验证了 Dev 版本、Alpine、托盘和呈现进程。
- Mac 产品用例在 `trames-hvf/tests/revocation.rs`。构建后需给测试可执行文件签名并授予 Hypervisor 权限，再运行 `--ignored --test-threads=1`。已纳入产品硬件验收脚本，本批仅运行受影响用例。
- 两种裸机目标的依赖检查通过。iOS 以及 Android 的 JIT 和纯解释器配置完成编译检查。没有运行移动端真机验收。

## 剩余工作

这条共用序列验证了收回 View 后的修改。并发失效仍使用各后端自己的压力测试。仍需统一并发用例，覆盖文件截断、额度耗尽、无写共享页、反复清脏和跨地址空间别名，并在 ARM64 KVM 机器复核。没有切换到 Guest 内核，也没有用这组结果推断浏览器帧率。
