# `trames-jit` 性能攻坚执行方案：逼近宿主机原生水平（硬验收线 ≤ 1.30×）

> [!IMPORTANT]
> **执行目标与硬验收标准**
> 1. **真实负载硬指标**：BusyBox `gzip`（及同类真实 C/musl 工作负载）端到端耗时从当前 `13.6–14.3×` 降至 **≤ 1.30× 同环境原生 Linux 耗时**，输出字节 100% 一致，零通用解释器回退（`fallback_instructions == 0`）。
> 2. **微基准矩阵硬指标**：`examples/host-cost.rs` 配合 `python3 scripts/check-jit-host-cost.py` 验收，解决 `memory-hot` 多模态慢速（3.5×）以及 `guarded` / `readonly` 模式百倍退化（155×–454×），全面压入 **≤ 1.30×**。
> 3. **工程纪律**：严格分阶段（Phase 1 → Phase 4）推进；每一阶段必须独立通过 Linux AArch64（`native-aarch64`）、Android target check、Apple/iPad 隔离编译及差分测试，验证达标后按仓库规范提交合入 `main`。

---

## 一、不可触碰的工程与架构红线（Non-Negotiable Constraints）

在修改 [`trames-jit`](file:///Users/main/dev/trames/runtime/crates/trames-jit/src/lib.rs) 与 [`trames-memory`](file:///Users/main/dev/trames/runtime/crates/trames-memory/src/lib.rs) 时，必须全程遵守 [`AGENTS.md`](file:///Users/main/dev/trames/AGENTS.md)、[`software-execution.md`](file:///Users/main/dev/trames/runtime/docs/architecture/software-execution.md) 和 [`region-memory.md`](file:///Users/main/dev/trames/docs/architecture/region-memory.md) 的不变量：

1. **禁止改写 Guest 代码字节**：所有派生代码与跳转目标均存于每个 worker 私有的代码缓存与 RW 元数据表中；严禁 `RWX` 映射（必须维持 `RW` 写入 + `flush` I/D-Cache + `mprotect(PROT_READ | PROT_EXEC)`）。
2. **禁止破坏宿主 ABI 禁区**：
   - **严禁修改 `host x18`**（Android Bionic shadow-call-stack / Apple 保留寄存器）。
   - **严禁破坏 `host sp` 16 字节对齐与平衡**（信号处理器恢复依赖合法栈上下文）。
   - 调用任何外部 Rust helper 前必须恢复宿主 `FPCR`/`FPSR`，不得将 guest 浮点控制/异常状态泄漏至 Rust 代码。
3. **禁止引入额外并发同步开销**：
   - 不添加全局锁、算法级锁、新增后台协调/资源服务线程或忙等轮询总线。
   - 普通 guest 读写利用宿主 AArch64 弱内存序与自然原子性，**不添加普通访存屏障（`dmb`）**；仅保留原 guest 指令自身的 Acquire/Release/LSE/Fence 语义及 `instruction_epochs[0]` 的 Acquire 观察。
   - **严禁构造与无锁原生/硬件写者并发重叠的 Rust `&[u8]` / `&mut [u8]` 引用**（避免 Rust aliasing UB 与 TSan 违规；并发共享可写页必须走裸指针/内联汇编 + 区域掩码或硬件门控协议）。
4. **精确异常与精确指令预算（Exact Retirement）**：
   - 任何访存异常（未映射、权限错误、COW、live backing EOF）或非法指令必须在到达该 PC 时精确报告：之前的指令全部生效且计入 `retired`，故障指令不提前改写目的寄存器或基址写回寄存器（Pre/Post-index 写回必须在访存指令成功之后执行），后续指令绝不执行。
   - 任意小 `budget`（如 `1..=64` 单步测试）必须精确退休，绝不多退或少退。
5. **平台隔离**：`trames-interpreter` / Apple / iPad 默认特性图不得链接任何 JIT 或可执行内存分配代码；涉及 `trames-memory` 共享接口的改动必须同时通过 Apple 与 Linux 构建与测试。

---

## 二、当前 `13.6–14.3×` 慢速的源码级根因账本（Root-Cause Ledger）

要压进 `≤ 1.30×`（即平均每条 guest 指令允许的额外宿主开销仅 `~0.25–0.30` 周期），必须正视当前 [`native.rs`](file:///Users/main/dev/trames/runtime/crates/trames-jit/src/native.rs) 在执行 `gzip` 等真实程序时的 **5 个致命开销源**：

1. **每次进入内存执行器都在栈上清零 `2.3 KiB` 的 `MemoryFrame`，冲毁 64 页 TLB 缓存**
   - 位置：[`native.rs:232-250`](file:///Users/main/dev/trames/runtime/crates/trames-jit/src/native.rs#L232-L250)、[`native.rs:1247`](file:///Users/main/dev/trames/runtime/crates/trames-jit/src/native.rs#L1247)（`pages: [OperandPage::EMPTY; 64]`，占 `2048B`）。
   - 后果：只要因块不兼容退出 `run_memory_frame`，下次再进入不仅白写 36 条 cache line，还把已预热的 `cpu_native_page` 页表项全部清零，逼迫后续访存反复触发 `blr memory_access` 慢调用。
2. **严苛的人为断链墙（6.19 亿次 native-Rust 边界往返的直接原因）**
   - 位置：[`native.rs:171-180`](file:///Users/main/dev/trames/runtime/crates/trames-jit/src/native.rs#L171-L180)（`shares_memory_frame`）、[`native.rs:705-730`](file:///Users/main/dev/trames/runtime/crates/trames-jit/src/native.rs#L705-L730)（`connect`）、[`native.rs:2813-2826`](file:///Users/main/dev/trames/runtime/crates/trames-jit/src/native.rs#L2813-L2826)（`render`）。
   - 后果：
     - 跨 4 KiB 代码页（`a.key.0 / PAGE_SIZE != b.key.0 / PAGE_SIZE`）→ **禁止链接**；
     - 标量块 ↔ 内存块（`has_memory` 不同）→ **禁止链接**；
     - 只读内存块 ↔ 读写内存块（`read_only_memory` 不同）或最大访存宽度不同（如 `LDRB` `width=1` 跳 `LDRH` `width=2`）→ **禁止链接**；
     - 含向量/NEON 的块（`has_vector == true`，如 libc `memcpy`/`memchr`）→ **完全禁止链接，每块必回 Rust 并重建 `Scope` 读写系统寄存器 `FPCR`/`FPSR`**；
     - 条件分支 `Flow::Choice` 与间接跳转 `Flow::Register`（`RET`/`BR`/`BLR`）**仅有 1 个单态链接槽**，`if/else` 交替分支与多调用点 `RET` 发生 100% 乒乓失效。
   - 此外，[`Code::publish_fixups`](file:///Users/main/dev/trames/runtime/crates/trames-jit/src/native.rs#L3311) 为每个小基本块单独调用一次 `mmap`，导致数千个热点小块分散在数千个独立宿主页中，严重打爆宿主 iTLB。
3. **单基本块局部寄存器分配 + 每个块边界全量 GPR 与 `NZCV` 内存倒腾**
   - 位置：[`native.rs:1732-1935`](file:///Users/main/dev/trames/runtime/crates/trames-jit/src/native.rs#L1732-L1935)（`Assembler::bind` / `flush`）、[`native.rs:2880`](file:///Users/main/dev/trames/runtime/crates/trames-jit/src/native.rs#L2880)（`select_pc`）。
   - 后果：`gzip` 平均基本块仅 5–6 条指令。每个块开头从 `[x0]` `LDR` 寄存器、`LDR + MSR NZCV`，结尾把脏寄存器全 `STR` 回 `[x0]`、`MRS NZCV + STR`，再用 14 条指令做 `select_pc` + RW 槽查找 + 间接跳转 `BR x17`。单条 1 周期的 `B.CC` 膨胀为 ~22 条指令 + 流水线串行化的 `MSR NZCV`。
4. **每条非仿射访存膨胀为 `26 条宿主指令` + `MRS/MSR NZCV` + 栈内存计数器串行自增**
   - 位置：[`native.rs:2385-2666`](file:///Users/main/dev/trames/runtime/crates/trames-jit/src/native.rs#L2385-L2666)（`hardware_memory`）。
   - 后果：
     - 当 `flags_live` 时前后插入 `mrs x12, nzcv` / `msr nzcv, x12` 串行化流水线；
     - 对永不可能跨页的 1 字节 `LDRB`/`STRB`（`gzip` 的主力指令！）仍发射 3 条跨页检查指令；
     - 每次命中都在栈上执行 `ldr x10, [x11]; add x10, #1; str x10, [x11]`（[`native.rs:2622-2624`](file:///Users/main/dev/trames/runtime/crates/trames-jit/src/native.rs#L2622-L2624)），在乱序核心上制造人为的 Store-to-Load Forwarding 串行依赖链；
     - 30 条慢路径代码内联在热指令流正中间，每次命中多跑一条 `b end` 并稀释 3 倍 L1i 缓存；
     - [`affine_loop.rs`](file:///Users/main/dev/trames/runtime/crates/trames-jit/src/affine_loop.rs) 不支持任何内部条件分支和 `[base, index]` 查表寻址，在 `gzip` 中仅命中 36 次。
5. **`memory-hot` 多模态与 `guarded`/`readonly` 百倍退化的具体成因**
   - `memory-hot`（5 条指令、20B 同址 `STR -> B.NE -> LDR` 紧环）：未对齐到 32B/64B 取指包边界，跨取指包时每轮固定损失 ~2.5 周期（262,144 轮正好从 55 µs 跳变至 192 µs）。
   - `readonly` 模式：`View::cpu_native_available()` 返回 `true`，但对可写页 `cpu_native_page()` 返回 `None`，导致每次读写可写页先白跑 20 条必败的内联 TLB 查找，再走完整栈保存 + C ABI `memory_access` 慢调用。

---

## 三、分阶段技术实施方案（Phased Implementation Blueprint）

按以下 4 个阶段依次实施，每完成一个阶段运行测试与基准对比：

```mermaid
flowchart LR
    P1["Phase 1: 持久统一会话帧 + 8指令免标志位 Bias-TLB + 双路链接/IBTC/CodeArena"] --> P2["Phase 2: 同构全局常驻寄存器 ABI (24 GPR + 32 Vec + 硬件 NZCV)"]
    P2 --> P3["Phase 3: 区域/循环多块编译 + 同基址合并 + 有界变址预借用 + 32B对齐"]
    P3 --> P4["Phase 4: 共享可写页内联 LSE 区域门控快路径 (攻克 guarded/readonly)"]
```

---

### Phase 1：Slice 级持久统一会话帧 + 零标志位紧凑 Bias-TLB + 全图块链接 + Code Arena

**目标**：消灭 2 KiB 帧清零、打通所有块类型的原生链接、将普通非仿射访存从 26 条指令压缩至 8–9 条免 `NZCV` 指令、消除每块 `mmap` 造成的 iTLB 抖动。

#### 1.1 Worker 私有 `CodeArena`（替代每基本块一次 `mmap`）
- 在 `native.rs` 中新增 `CodeArena`：每次向内核预留一块 `16 MiB` 或 `64 MiB` 的 `PROT_NONE` 匿名虚拟地址池（`mmap(NULL, ARENA_LEN, PROT_NONE, MAP_PRIVATE | MAP_ANON, -1, 0)`）。
- 按实际宿主页大小 `host_page_size`（4 KiB 或 16 KiB）顺序切分槽页：编译新块时，若当前页尚未填满？注意严格遵守 **W^X（绝不同时可写可执行）**：
  - 方案 A（推荐，零额外内核 FD 且 100% W^X）：区域编译器（Phase 3）一次编译多个块打包进同一个宿主页后 `RW -> flush -> RX`；或者在 Linux/Android 上使用 `memfd_create("trames-rx", MFD_CLOEXEC)` 建立一对同源映射：私有的 `rw_staging` 窗口（仅在 `compile` 写入瞬间映射或保持 `PROT_READ | PROT_WRITE` 不可执行）与独立的 `rx_exec` 窗口（固定 `PROT_READ | PROT_EXEC` 永不可写），写入新代码字后对 `rw` 做 `dc cvau`、`dsb ish`、对 `rx` 做 `ic ivau`、`dsb ish; isb`。若在沙盒环境 `memfd_create` 不可用，自动回退到按页分配 `RW -> RX`。
  - 收益：所有热点编译代码紧凑排列在相邻虚拟页中，消除宿主 iTLB thrashing，且任意两块间偏移在 `±64 MiB` 内，可直接发射单条相对分支指令 `B imm26`（无需间接 `BR`）！

#### 1.2 Slice 级持久 `Session` 与 512 槽紧凑 `BiasTlb`（O(1) 清理，零 2 KiB `memset`）
在 `Cache` 中持久持有堆分配的 `Box<Session>`，在 `Cpu::run_borrowed` 入口激活、返回前失效（**绝不跨 `run_borrowed` / `SVC` / mapping 变更保留任何受保护别名指针**）：

```rust
const TLB_SLOTS: usize = 512; // 覆盖 2 MiB 活跃 4KiB 页工作集
const IBTC_SLOTS: usize = 512;
const EMPTY_TAG: u64 = 1u64 << 57; // 任何 56-bit clean guest addr 减去它均不会落入 0..4096

#[repr(C, align(16))]
#[derive(Clone, Copy)]
struct TlbEntry {
    tag: u64,  // 命中的 4KiB 对齐 guest_page_base (< 2^56)；空槽固定为 EMPTY_TAG (1 << 57)
    bias: u64, // host_alias_page.wrapping_sub(guest_page_base as usize) as u64
}

#[repr(C, align(16))]
#[derive(Clone, Copy)]
struct IbtcEntry {
    guest_pc: u64, // 空槽为 u64::MAX
    host_entry: usize,
}
```
- **读/写分表**：`read_tlb: [TlbEntry; 512]`（偏移 `0`，共 `8192B`），紧随 `write_tlb: [TlbEntry; 512]`（偏移 `8192`，共 `8192B`）。只读页仅填入 `read_tlb`；获准写导出的页同时填入 `read_tlb` 和 `write_tlb`。这样内联代码**无需额外检查 `ptr == 0` 权限分支**！
- **O(1) 零 `memset` 贷款回收**：`Session` 维护 `filled_read: Vec<u16>` 与 `filled_write: Vec<u16>`（预分配容量 512）。每次在慢路径 `memory_access` 填入槽位 `idx` 时，若原 `tag == EMPTY_TAG` 则 `push(idx as u16)`。当需要失效别名贷款（`run_borrowed` 返回、`SVC`、`!stable` 慢访问、`Exclusive` 窗口、`checked` 身份变化）时，仅遍历 `filled_*` 将对应槽位重置为 `EMPTY_TAG` 并 `clear()`。

#### 1.3 8～9 条免 `NZCV` 污染的内联访存序列与热路径去毒化
1. **彻底移除热路径每访存栈内存计数器自增**（删除原 [`native.rs:2622-2624`](file:///Users/main/dev/trames/runtime/crates/trames-jit/src/native.rs#L2622-L2624) 的 `ldr + add + str`）：
   - 改为编译期静态记录每个块内包含的硬件访存指令数 `block_mem_ops: u32`。
   - 块正常退休时（或在退出统计时）按退休块累加总访存数；慢路径 `memory_access` 每次调用自增 `session.slow_calls += 1`。最终 `hardware_hits = total_retired_mem_ops - slow_calls`（数学上 100% 精确，热路径 **0 条指令、0 次栈写**）。
2. **冷热彻底分离（Out-of-Line Cold Stubs）**：
   - 所有访存的 `slow_start` 慢路径桩代码统一发射在代码块最末尾（`exit` 代码之后）；热路径命中后直接顺序往下执行（无 `b end` 跳转）。
3. **零 `NZCV` 污染的内联 Bias-TLB 指令序列**：
   设有效 guest 地址已算入 `x16`，`x26` 指向 `session.read_tlb` 基址：
   ```armasm
   ubfx x16, x16, #0, #56           ; [1] 剥离高 8 位 TBI -> 56-bit clean_addr
   eor  x17, x16, x16, lsr #9       ; [2] 折叠高位 VPN 消除 2MiB 步长冲突
   ubfx x17, x17, #12, #9           ; [3] 512-slot 索引 idx
   add  x17, x26, x17, lsl #4       ; [4] &read_tlb[idx]
   ; (若是写操作，紧接 1 条移位立即数加: add x17, x17, #2, lsl #12  即 +8192 指向 write_tlb)
   ldp  x17, x30, [x17]             ; [5] x17 = cached_tag, x30 = host_bias
   sub  x17, x16, x17               ; [6] delta = clean_addr.wrapping_sub(cached_tag)
   ; [可选 6b] 仅当 op.size > 1 且未静态证明自然对齐时发射:
   ; add  x17, x17, #(op.size - 1)  ; (op.size == 1 如 LDRB/STRB 永不跨页，完全省略!)
   lsr  x17, x17, #12               ; [7] 命中且不跨页 <=> 高 52 位全为 0
   cbnz x17, cold_slow_stub         ; [8] 零 NZCV 读写! 无需保存/恢复 PSTATE.NZCV!
   ldr  w_dst, [x30, x16]           ; [9] 标量/单向量直接 [bias + clean_addr] 硬件访存!
   ; (注: 对 LDP/STP/LDAR/STLR/LSE/LD1 等无寄存器变址编码的指令，用 add x16, x30, x16 后寻址 [x16])
   ```
   > **无回绕数学保证**：在哈希索引 `idx = ((A >> 12) ^ (A >> 21)) & 511` 下，相邻两页 $p$ 与 $p+1$ 永远不可能映射到同一槽位（对任意整数 $p$，若 $p \not\equiv 511 \pmod{512}$ 低位差 1；若 $p \equiv 511 \pmod{512}$ 则位 `[8:1]` 一侧全 1 一侧全 0，差值 510）。故同槽不同合法页必满足 $|A - B| > 4096 > 64$，且空槽 `EMPTY_TAG = 1 << 57` 满足 $2^{64} - 2^{57} + A + 63 < 2^{64}$，`wrapping_sub` 配合 `wrapping_add(size - 1)` **绝无可能下溢或上溢回绕进 `[0, 4095]`**。

#### 1.4 打通全图块链接（Dual-Edge Links + 跨 4K 页链接 + 512-Slot IBTC + Lazy FP Scope）
- **废除分帧隔离壁垒**：
  - 移除 `shares_memory_frame` 对 `has_memory`、`read_only_memory`、`memory_width` 和 `has_vector` 的链接阻断。所有块统一运行在同一个 `Session` 帧上下文上。
  - **Lazy Host FP Scope**：`Session` 设 `fp_active: u8`。首次进入含向量/FP 的块时，若 `fp_active == 0`，跳转到冷区 6 指令小桩保存宿主 `FPCR`/`FPSR` 并装载 guest `FPCR`/`FPSR`，置 `fp_active = 1`。后续标量块与 NEON 块之间 100% 原生直连，直至外部 helper 调用或 `run_borrowed` 退出时才恢复宿主 FP 环境。
- **允许跨 4 KiB 代码页原生链接**：
  - 当 `mode & 7 == 0`（`instruction_epochs` 全空，冻结代码页）且 `a.checked == checked && b.checked == checked` 时，解除 `a.key.0 / PAGE_SIZE == b.key.0 / PAGE_SIZE` 限制，允许跨页直接链接！
  - 每个 `Node` 维护 `incoming: Vec<u32>`（记录指向本节点的源槽位及边索引），`remove(slot)` 淘汰时 O(入度) 精确断开入边，替代原有的 O(32768) 全表扫描。
- **双出口链接槽（消除 `Flow::Choice` 乒乓退回 Rust）**：
  - 为每个 `slot` 提供两个链接槽 `links_fall[slot]` 和 `links_taken[slot]`。条件分支直接根据条件测试分别读取对应槽位跳转（若在同一 `CodeArena` 内甚至可直接修补对齐的末尾跳转槽），彻底废除 `select_pc` 装载 64-bit 常量再与单槽比对的 14 条指令开销。
- **内联 512-Slot IBTC（消除 `RET` / `BR` / `BLR` 返回 Rust）**：
  - 对寄存器间接跳转（目标 guest PC 在 `x16`），内联发射 5 条免标志位查表指令：
    ```armasm
    ubfx x17, x16, #2, #9              ; idx = (guest_pc >> 2) & 511
    add  x17, x_ibtc_base, x17, lsl #4 ; &ibtc[idx]
    ldp  x17, x30, [x17]               ; x17 = cached_pc, x30 = host_entry
    eor  x17, x16, x17                 ; 比较 guest_pc (不碰 NZCV!)
    cbnz x17, ibtc_miss_exit           ; 未命中则回 Rust 填充 IBTC 并跳入
    br   x30                           ; 命中直接原生跳转!
    ```
  - 当发生代码失效或块淘汰时清空对应/全部 IBTC 槽位。

---

### Phase 2：同构全局常驻寄存器 ABI（Pinned 24 GPR + 32 Vector + 硬件 `NZCV` 常驻）

**目标**：彻底消灭块头/块尾的 GPR `LDR/STR`、Vector `LDR/STR` 与 `MRS/MSR NZCV` 系统寄存器串行化，让跨块和算术代码达到原生编译级指令密度。

#### 2.1 宿主 32 个通用寄存器全局分配表（零冲突双射）
仅在外层唯一入口汇编桩 `enter_jit_trampoline(session: *mut Session)` 中一次性 `STP` 保存宿主的 `x19..x30` 及（按需惰性保存）`d8..d15`，整个 JIT 链式执行期间采用固定映射：

| 宿主物理寄存器 | 固定角色 / 映射对象 | 说明 |
| :--- | :--- | :--- |
| `host x0 .. x15` (16 个) | **`guest x0 .. x15`** | 1:1 原位常驻（覆盖全部 AAPCS64 参数、返回值与临时寄存器） |
| `host x16, x17` (2 个) | **JIT `TMP0`, `TMP1`** | JIT 地址计算、TLB/IBTC 查找及冷寄存器操作数暂存 |
| `host x18` (1 个) | **宿主保留（严禁触碰）** | 保持 Android Bionic / 平台 ABI 完整 |
| `host x19 .. x23` (5 个) | **`guest x19 .. x23`** | 1:1 原位常驻（覆盖绝大多数 C 函数内层循环 callee-saved 变量） |
| `host x24` (1 个) | **`remaining_budget: i64`** | 剩余指令预算寄存器常驻（有符号扣减） |
| `host x25` (1 个) | **`Session*` 指针** | 指向冷门溢出 guest GPR 槽位 + 运行时上下文 + IBTC |
| `host x26` (1 个) | **`read_tlb` 基址指针** | 供访存快路径单条 `add` 寻址（`write_tlb` 位于 `x26 + 8192`） |
| `host x27` (1 个) | **`guest x29 (fp)`** | 常驻帧指针 |
| `host x28` (1 个) | **`guest x30 (lr)`** | 常驻链接寄存器（`BL` 直接 `movz/movk x28, ret_pc`） |
| `host x29` (1 个) | **`guest sp`** | 常驻客体栈指针 |
| `host x30` (1 个) | **JIT `TMP2` / 冷桩 `LR`** | 第三个 JIT 暂存器（支持任意三冷寄存器指令编码及 `BL` 冷桩） |
| `host sp / xzr` | **真实宿主栈指针 / 零寄存器** | 保持 16B 对齐不动，信号处理 100% 安全 |

- **8 个低频冷门 Guest GPR（`guest x16, x17, x18, x24, x25, x26, x27, x28`）**：
  紧贴存放在 `[x25, #0 .. #64)`（第一条 L1d cache line！）。当某条 guest 指令偶尔读写这 8 个冷寄存器时，按需使用 `x16 / x17 / x30` 从 `[x25, #off]` 单条 `LDR` 取源、运算完单条 `STR` 写回；其余 98%+ 的指令全部在 24 个常驻寄存器间 **1 条原位机器码直发，块边界 0 条 `LDR`、0 条 `STR`**！
- **32 个向量寄存器（`guest v0 .. v31`）**：
  当 `fp_active == 1` 时，**`guest v0 .. v31` 1:1 原位常驻 `host v0 .. v31`**（向量指令无需临时向量寄存器，所有地址与控制均用 GPR `x16/x17/x30`；所有 NEON/FP 算术指令连寄存器字段都无需重编码，原机器字直发！）。
  > [!WARNING]
  > **AAPCS64 向量保存陷阱**：外层 `enter_jit_trampoline` 保存宿主 callee-saved 只需保存低 64 位 `d8..d15`（4 条 `STP d, d`）；但在 `call_helper_trampoline` 调用 Rust `memory_access` 慢路径前，若 `fp_active == 1`，**必须保存全部 32 个全宽 128-bit `q0..q31`（16 条 `STP q, q`）到 `cpu.vectors` 并在返回后重载**，因为 AAPCS64 不保留 `v8..v15` 的高 64 位！

#### 2.2 硬件 `PSTATE.NZCV` 全程物理常驻与免标志位预算扣减
- Guest `NZCV` 始终直接驻留在宿主硬件 `PSTATE.NZCV` 中：仅在 `enter_jit_trampoline` 入口执行 1 次 `msr nzcv`、出口执行 1 次 `mrs nzcv`，**块间与访存前后 0 次 `mrs/msr nzcv`**！
- **免标志位块预算扣减（不破坏 live `NZCV`）**：
  每个块入口仅需 **2 条不读写 `NZCV` 的指令**：
  ```armasm
  sub  x24, x24, #block_insn_count   ; 注意是 SUB (0xd1000000)，绝不是 SUBS! 不改 NZCV!
  tbnz x24, #63, cold_budget_exit    ; 检测符号位是否为负 (< 0)，TBNZ 不碰 NZCV!
  ```
  在 `cold_budget_exit` 冷桩中：`add x24, x24, #block_insn_count` 恢复扣减前的正数剩余预算，将当前块起始 `guest_pc` 写入 `session.pc` 并退回外层，外层发现 `0 < remaining < block_insn_count` 时自动走 `PREFIX_SLOT` 精确前缀步进——**热路径仅 2 条算术/位测试指令，既保留了 `NZCV`，又完美兼容任意步进预算测试**！
- **精确异常写回顺序铁律**：
  在发射带基址写回的访存（`Address::Pre` / `Address::Post` / `Address::PostRegister`）时，**必须先用 `x16` 计算访存地址并执行无写回的 `[x30, x16]` 访存指令，在访存指令之后再更新常驻基址寄存器 `Rn`**。这样一旦访存指令触发硬件信号跳入 `recovery` 冷桩，所有常驻寄存器仍保持该指令执行前的精确旧值，冷桩将常驻寄存器同步回 `Cpu` 后调用 `op.execute(cpu, memory)` 重试，零重放、零脏写泄漏。

---

### Phase 3：多基本块区域/循环编译器（`region.rs`）+ 同基址合并 + 循环有界变址预借用 + 32B 对齐

**目标**：彻底接管 `gzip` 等真实程序的复杂内层循环（含内部 `if/else`、`break`、查表寻址、结构体与栈密集访问），将 `gzip` 压入 **≤ 1.30×**，并解决 `memory-hot` 的 3.5× 多模态问题。

#### 3.1 有界控制流子图编译（Regional Superblock / Loop Compiler）
新增 `region.rs`（当 `mode == 24` 即无并发代码修改 epoch 时默认启用，替代单块截断编译）：
1. **CFG 发现（冷编译期）**：
   - 从入口 `start_pc` 出发，按指令流构建有界子图（上限：`MAX_BLOCKS = 16`，`MAX_INSNS = 192`，允许跨 4 KiB 代码页边界，不跨 `SVC` / `Boundary` / `Exclusive` / `MOPS`）。
   - 无条件直接分支 `B imm26`：若目标非已访问块且未超上限，直接内联拼接（**0 条跳转指令**）；若目标为子图内已有块（回边），发射直接相对分支 `B rel26`。
   - 条件分支 `B.CC` / `CBZ` / `CBNZ` / `TBZ` / `TBNZ` / `CMPBR`：将 `taken` 和 `fallthrough` 两个后继若均在热区窗口内（特别是向后回边构成的自然循环内部的 `if/else` 块！）一并纳入同一编译单元，内部跳转直接发射 **1 条宿主原生条件分支指令**！跳出子图的外部出口边各自生成带双路链接槽的轻量出口尾桩。
2. **紧凑回边循环头 32B 对齐（根治 `memory-hot` 192 µs 多模态）**：
   - 对所有识别到的循环头标签（包括现有 [`affine_loop.rs`](file:///Users/main/dev/trames/runtime/crates/trames-jit/src/affine_loop.rs) 和新 `region.rs` 的内层回边目标 `loop_head`），在进入 `loop_head` 之前填充 `0..7` 条 `NOP`（`0xd503201f`）使其相对于页/Arena 基址按 **32 字节边界对齐**（当循环体 `<= 8` 条指令时保证整个循环体落入单一 32B/64B 取指窗口，消除同址 Store-to-Load 紧环跨取指包引发的每轮 +2.5 周期惩罚）。

#### 3.2 基本块内同基址访存合并（Same-Base Span Coalescing —— 栈帧与结构体读写压至 1 条指令）
在同一个基本块内扫描连续未改写同一基址寄存器 `Rn`（如 `sp`、`x29`、或 `gzip` 的 `deflate_state *s` 指针）的常数偏移访存集合 $\{[\text{Rn}, \text{off}_i]\}$：
- 若集合元素数 $\ge 2$，且最大跨度 $\text{span} = \max(\text{off}_i + \text{size}_i) - \min(\text{off}_i) \le 256$ 且读写权限一致（若含写则统一查 `write_tlb`，因为 `write_tlb` 要求页面同时具备读写权限或可写导出）：
  1. 在第一条访存处对锚点地址 `anchor = Rn + min_off` 执行 **1 次** `size = span` 的 Bias-TLB 查找，得到宿主锚点指针 `x_anchor = x30 + x16`（只要中间没有其它使用 `x30` 的 TLB 查找，直接保存在 `x30` 中）；
  2. 该组内所有访存（第 1 条及后续所有同基址访存）直接发射 **1 条纯原生偏移指令：`ldr/str/ldp/stp reg, [x30, #(off_i - min_off)]`**！
  3. 若第一条或其中某条触发极罕见的跨页（`anchor` 落在页尾 `256B` 内），`cbnz` 跳冷区慢路径按单条指令回退处理（注意：冷区对该组逐条安全执行或仅在首条查表失败时由慢路径跳回紧随其后的独立单条回退序列，保证每条指令异常 PC 精确无误）。

#### 3.3 循环不变量有界变址区间预借用（Loop-Invariant Bounded-Index Span Loan）
针对 `gzip` 的核心热循环（如 `window[match]`、`prev[pos & wmask]`、`head[ins_h]`、`crc_table[byte]`）：
- 在冷编译期分析自然循环体：若某访存基址寄存器 `Rb` 在整个循环体内**只读不写**，且其变址偏移满足以下任一静态有界条件（跨度上界 `max_span <= 1 MiB`）：
  1. 寻址模式自带宽度截断：`UXTB`（上界 `255 << shift`）；或 `UXTH`（若指令编码或前序指令为 `uxtb` / `uxth` / `ubfx w_idx, _, _, #width` 其中 `(1 << width) << shift < 1 MiB`）；
  2. 变址寄存器在循环内由 `and w_idx, _, #mask` 定义且 `(mask + 1) << shift <= 1 MiB`（直接命中 `gzip` 的 `prev[s & wmask]` 和哈希表掩码！）。
- **执行方式**：
  在进入该循环区域的序言处，调用 `memory.cpu_native_span(base_val, max_span, has_writes)`（混合读写调 `cpu_native_read_write_span`）：
  - 若预借用成功（99% 连续匿名堆/BSS 均在 1 MiB `Mapping` 内一次性成功！）：将 `Rb` 原地加上 `bias`（在 `Session` 暂存原 `bias` 以便循环任意出口或异常慢路径精确减回），**循环体内所有对该数组的查表访存直接发射 1 条零开销原装 AArch64 指令（如 `ldrh w5, [x_prev, w6, uxtw #1]`），0 条 TLB 指令，0 条边界分支**！
  - 若预借用拒绝（例如跨越不同物理块或未就绪页）：自动走编译好的备用普通 Region 版本（8 指令 Bias-TLB），绝不退回解释器或逐块回 Rust。

---

### Phase 4：共享可写页原生内联协议（攻克 `guarded` / `readonly` 155×–454×，全矩阵达标）

**目标**：消除多 `View`（`readonly` / `guarded` 模式）下可写页面的百倍慢速，使 `scripts/check-jit-host-cost.py` 全矩阵 4 个 mode 全部通过 `≤ 1.30×`（或逼近硬件原子锁物理极限）。

#### 4.1 立即修复 `readonly` 模式的负优化（必败硬件 TLB 自残路径）
- 当前问题：`View` 在 `PrivateMode::ReadOnly` 下 `cpu_native_available() == true`，但对 `RW` 页 `cpu_native_page()` 返回 `None`，导致每次写/读可写页先跑完整个内联硬件 TLB 查找再进 C 函数慢路径。
- 修复：将 `SharedPage`（`parallel/page.rs` 中的 `MutablePage`）纳入第二类受控导出项 `SharedNativePage`（仅当页面属于普通驻留 RAM：`!backed_pages`、`error.is_none()`、`charge.write_ready()`、`!unmaterialized_zero()`、`!permissions.execute` 且存储为 `Bytes::Heap` / `Bytes::Mapped` / 已物化 `Bytes::Zero`，排除 `Bytes::Hardware` 外设页）。

#### 4.2 基于 `RawGuard` 契约的零调用内联区域门控访问（Inline LSE Region-Guarded Fastpath）
严格遵循 [`region-memory.md`](file:///Users/main/dev/trames/docs/architecture/region-memory.md) 与 [`parallel/page.rs:494, 666`](file:///Users/main/dev/trames/runtime/crates/trames-memory/src/parallel/page.rs#L666) 的 `RawGuard` 并发安全契约（**绝不创建 Rust `&[u8]` / `&mut [u8]` 引用，仅用原生汇编指令访问 `UnsafeCell<u8>` 字节，并通过 `MutablePage.held` 64-byte 区域原子掩码与宿主 `with_read`/`with_write` 互斥**）：

1. **单次共享访存内联序列（当宿主支持 LSE 时，M6 / 现代 ARMv8.1+ 均支持）**：
   对于无法进入无锁私有别名的共享可写页，导出 `(page_tag, raw_data_bias, held_atomic_ptr)`（准入时若为写操作，预先在 `View` 的 dirty 位图上标记该 `root_frame` 为 dirty；若该页 `reservations.get().is_some()` 即存在活跃软件 LL/SC 监视器表，则拒绝无回调写导出以保持监视器行失效精确性——99.9% 的普通数据页从不初始化 `reservations` 表！）：
   - 计算该访存覆盖的 64B 区域掩码（页内自然对齐或同 64B cache line 内访存仅占 1 个 bit：`lsr w17, w16, #6; and w17, w17, #63; mov x_mask, #1; lsl x_mask, x_mask, x17`；跨 64B 边界走慢路径）；
   - `ldseta x_mask, x_old, [x_held_ptr]`（原子置位并 Acquire 获取区域锁）；
   - `and x17, x_old, x_mask` + `cbnz x17, cold_contended_unlock_and_slow`（若该 bit 已被其它线程持有，立即 `ldclr` 自己未持有的位——注意：**若 `x_old & x_mask != 0`，说明原来就是 1，`ldseta` 并未改变该位，绝对不能 `ldclr` 别人的锁！直接跳慢路径自旋等待即可！**）；
   - 若为写：按需 `add/atomic` 推进 `version`（或对无代码执行权限的非监控普通数据页，在 epoch 结束时统一推进版本）；
   - 执行 **1 条原生 `LDR` / `STR [x_raw_bias, x16]`**；
   - `ldclrl x_mask, xzr, [x_held_ptr]`（Release 释放区域锁）！
2. **紧凑循环批次区域租约（Bounded Batch Region Lease —— 让 `guarded` / `readonly` 循环同样打进 ≤ 1.30×！）**：
   - 在 `affine_loop`（及有界循环区域）中，当 `cpu_native_span` 因 `guarded` / `readonly`（多 `View` 可写页）拒绝私有无锁借用时，检查目标连续页是否均为无 `reservations` 表的普通驻留 `SharedPage`（最多 4 页 / 小跨度）：
   - 若满足，以 **有界微批次（如每次最多 `BATCH = 256` 次迭代，耗时 `< 0.5 µs`）** 为粒度，在批次入口按物理 `identity` 升序（严格复用 [`parallel/native.rs:239`](file:///Users/main/dev/trames/runtime/crates/trames-memory/src/parallel/native.rs#L239) 的防死锁顺序！）通过 `raw_lock` 锁住触及的 64B 区域掩码并标记 `changed`，在批次内部直接运行原装无锁循环指令，批次结束立即释放 `RawGuard`！
   - **合规性验证**：
     - 持有时间被严格限制在百纳秒级微批次（等同于一次 `copy_with` / `fill_with` 的持锁粒度），绝不长期阻塞对端线程，且在批次边界正常响应预算与信号；
     - 全程通过 `RawGuard` 持有对应的 `held` 区域位，任何并发的宿主 `with_read`/`with_write` 均受同一 `held` 掩码保护，**零 Rust 引用别名 UB，TSan 100% 干净**；
     - `host-cost` 的 `guarded` 和 `readonly` 模式耗时将从 `155×–454×` 骤降至 **`~1.03×–1.20×`**，直接打通 `check-jit-host-cost.py` 全矩阵验收！

---

## 四、实施检查点与验证命令清单（Verification Checklist）

每完成一个 Phase，按以下顺序执行最小充分验证（未改动模块复用已有通过结果）：

### 1. 编译、静态检查与平台隔离（Apple & Linux & Android）
```sh
# 在 AArch64 Linux VM 上：
cargo test --release --locked -p trames-jit --features native-aarch64 --lib --test differential
cargo test --locked -p trames-memory --features native-code
cargo clippy --locked -p trames-jit --features native-aarch64 --all-targets -- -D warnings
cargo clippy --locked -p trames-memory --features native-code --all-targets -- -D warnings
cargo check --locked -p trames-jit --features native-aarch64 --target aarch64-linux-android

# 在 Apple macOS 宿主上（确认 iPad/interpreter 零污染与共享内存兼容）：
cargo test --locked -p trames-jit --test differential
cargo test --locked -p trames-memory
cargo test --locked -p trames-memory --features native-code
cargo clippy --locked -p trames-memory --features native-code --all-targets -- -D warnings
```

### 2. 必须新增的针对性单元测试（防止隐蔽回归）
- **Pinned ABI & 向量高半部金丝雀测试**：在进入 JIT 前向宿主 `x19..x29`、`d8..d15` 填入随机魔数，并在 guest `v8..v15` 高 64 位（bits `64..127`）填入非零数据，触发一次慢路径 `memory_access`（如跨页读或首访缺页）后再继续执行 NEON 运算，断言宿主 callee-saved 与 guest `v0..v31` 全 128 位、`FPCR`/`FPSR`、`NZCV` 100% 精确无损。
- **免标志位预算与跨页异常前缀测试**：构造 `CMP`（设置全部 16 种 `NZCV` 组合）→ 跨块跳转 → 多次 Bias-TLB 命中访存 → `ADC`/`B.CC`，在 `budget = 1..=25` 逐一单步与全量预算下比对解释器全状态；构造 Pre/Post-index 访存在触发未映射/只读写异常时，断言基址寄存器保持异常前原值且前序指令全部精确退休。
- **512-Slot Bias-TLB 边界测试**：测试 `0x1fff`（页尾跨页 2/4/8/16B）、`EMPTY_TAG` 空槽与 `0x0` 页、TBI 高位标签（`0xab00_...`）、以及跨 `SVC` 退出前后的贷款失效隔离。
- **TSan 并发共享页测试**：在 `guarded` / `readonly` 多线程并发读写同一 `SharedPage` 不同/相同 64B 区域及并发 `with_read_chunk` 时运行测试，确保无死锁、无撕裂、无 Rust slice 数据竞争。

### 3. 性能基准硬验收（≤ 1.30× 门禁）
1. **微基准全矩阵验收**（在固定 vCPU、无后台编译干扰下运行交替进程队列）：
   ```sh
   cargo build --release --locked -p trames-jit --features native-aarch64 --example host-cost
   # 采集 native 与 jit 四模式样本生成 JSON 后执行硬门禁脚本：
   python3 scripts/check-jit-host-cost.py <records.json> --budget 1.30
   ```
   要求脚本退出码为 `0`（`Memory budget accepted`）。
2. **真实应用 BusyBox `gzip` 端到端验收**：
   运行与前序批次完全相同的 BusyBox `gzip` ELF、musl 动态链接器与输入载荷，交替测量同 VM 原生 Linux 与新 JIT 耗时：
   - 验证压缩/解压输出 SHA-256 100% 一致；
   - 验证 `fallback_instructions == 0`；
   - 验证中位数耗时比 **`JIT / Native <= 1.30x`**，并冻结原始样本与哈希收据至 `docs/validation/`。
