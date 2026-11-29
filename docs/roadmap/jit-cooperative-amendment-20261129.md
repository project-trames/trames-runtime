# Owner count-policy amendment — 2026-11-29

Live source: `/Users/main/.gemini/antigravity/brain/022c6bcd-cc3a-4d81-92da-1e289d5924e6/jit-1.30x-plan.md`

SHA-256: `2b1a10fd7f2ba70d6d416d6cd3685c8a35fb64a008a1e713659875786e26a0e0`

6. **每基本块 6 条记账指令膨胀 + 每 `16,384` 条指令触发一次 `PREFIX_SLOT` 内核重映射/断链风暴**
   - 位置：[`native.rs:679-695, 1091, 2902-2919`](file:///Users/main/dev/trames/runtime/crates/trames-jit/src/native.rs#L679-L695)、[`workers.rs:20, 1184, 1354`](file:///Users/main/dev/trames/runtime/crates/trames-session/src/workers.rs#L20)。
   - 后果：
     - 当前每个 5 指令小块发射 6 条记账指令（`cmp + b.lo + sub` 预检预算、`add mem_ops`、`add native_blocks`、`cbz` 尾检），仅计数就带来 `+100%` 动态指令膨胀；
     - 更致命的是，每跑完一个 `POLL_INSTRUCTIONS = 16,384` 时间片，剩余预算极大概率落在 `1..5`（小于下一块长度），触发 `PREFIX_SLOT` 重编译：每次执行 `munmap` + `session.invalidate()`（清空全部数据 TLB！）+ `mmap(RW)` + `ic ivau/dsb/isb` + `mprotect(RX)`，并通过 `connect(source, PREFIX_SLOT)` **把热循环原本连好的跳转边强行扯断**！单次 `gzip` 运行触发约 **10 万次** 该风暴！


#### 2.2 硬件 `PSTATE.NZCV` 全程物理常驻、消灭 `PREFIX_SLOT` 重编译风暴与回边预算摊销
- Guest `NZCV` 始终直接驻留在宿主硬件 `PSTATE.NZCV` 中：仅在 `enter_jit_trampoline` 入口执行 1 次 `msr nzcv`、出口执行 1 次 `mrs nzcv`，**块间与访存前后 0 次 `mrs/msr nzcv`**！
- **砍掉热路径非必要统计自增**：移除 [`native.rs:2909, 2914`](file:///Users/main/dev/trames/runtime/crates/trames-jit/src/native.rs#L2909-L2914) 中每块执行的 `add native_blocks` 与 `add mem_ops`（若需诊断，仅在 `TRAMES_JIT_STATS` 开启时编译发射）。
- **彻底消灭每时间片的 `PREFIX_SLOT` 内核重映射与断链风暴**：
  1. 在 [`workers.rs`](file:///Users/main/dev/trames/runtime/crates/trames-session/src/workers.rs#L20) 中将 `POLL_INSTRUCTIONS` 从 `16_384` 提升至 `65_536`（或 `131_072`），并对无硬指令上限的普通会话允许有界超调（`credit = credit.saturating_sub(retired)`，或允许部分退出 `retired > 0` 时直接进入下一轮 `credit` 申领而不触发 VM checkpoint）。
  2. 在 `run_borrowed` / `execute_blocks` 中：**只要本轮切片已推进 `retired > 0`，当剩余 `budget < node.instructions()` 时立即 `Yield { instructions: retired }` 返回外层补充额度，严禁编译 `PREFIX_SLOT`**！
  3. 仅当切片入口 `retired == 0 && budget < node.instructions()`（如 `ptrace` 单步 `budget == 1` 或有限额度单测最后 `< 64` 条指令收尾）时，直接调用内嵌解释器 `self.inner.run_with_engine(memory, budget)` 步进（或执行不调用 `connect` 断链、不 `munmap` 的轻量前缀路径），**永久根除运行期每时间片的 `munmap`/`mmap`/`mprotect`/`session.invalidate()` 风暴**！
- **免标志位预算扣减 + 区域内回边/出口摊销（Backedge & Exit-Only Counting）**：
  - 单块边界仅用 **2 条不碰 `NZCV` 的指令**：
    ```armasm
    sub  x24, x24, #insn_count         ; 注意是 SUB (0xd1000000)，绝不是 SUBS! 不改 NZCV!
    tbnz x24, #63, cold_budget_exit    ; 检测符号位是否为负 (< 0)，TBNZ 不碰 NZCV!
    ```
  - **在 Phase 3.1 多块区域/循环（`region.rs`）中进一步省去中间块计数**：
    - 区域内部所有前向无环基本块（`if / else` 分支）**0 条预算指令、0 条 `tbnz`**！
    - **仅在循环回边（Loop Backedge）与区域外部出口（Region Exit）放置 `sub x24 + tbnz x24`**！
    - 在无硬上限的生产自由运行模式下，循环体内部存在不等长 `if / else` 菱形分支时无需在分支内插补差指令，直接在回边按循环静态均值/主路径长度扣减一次；仅在有精确额度要求的测试/单步模式下保留精确路径差值（冷桩异常恢复时加上编译期已知的块内静态指令偏移即可保证 `fault_retired()` 精确）。
- **精确异常写回顺序铁律**：
  在发射带基址写回的访存（`Address::Pre` / `Address::Post` / `Address::PostRegister`）时，**必须先用 `x16` 计算访存地址并执行无写回的 `[x30, x16]` 访存指令，在访存指令之后再更新常驻基址寄存器 `Rn`**。这样一旦访存指令触发硬件信号跳入 `recovery` 冷桩，所有常驻寄存器仍保持该指令执行前的精确旧值，冷桩将常驻寄存器同步回 `Cpu` 后调用 `op.execute(cpu, memory)` 重试，零重放、零脏写泄漏。


The owner clarified that exact per-instruction counting is useful for ptrace
single stepping and explicitly precise acceptance, not ordinary production
scheduling. Phase 3 backedge/exit aggregation remains the next round.
