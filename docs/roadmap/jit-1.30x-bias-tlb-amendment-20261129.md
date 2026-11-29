# Owner amendment: in-place Bias-TLB range proof — 2026-11-29

The owner updated `jit-1.30x-plan.md` after the Phase 1 checkpoint.
Source SHA-256: `8e0303c18003d3de9e312c93a34e129ec5531e4bf4fa4a6ce5bf050b6fae104c`.
The initial [frozen plan](jit-1.30x-owner-plan-20261129.md) and its measurements
remain historical. The following replaces its range-check sequence/proof.

3. **零 `NZCV` 污染的内联 Bias-TLB 指令序列**：
   设有效 guest 地址已算入 `x16`，`x26` 指向 `session.read_tlb` 基址：
   ```armasm
   ubfx x16, x16, #0, #56                 ; [1] 剥离高 8 位 TBI -> 56-bit clean_addr
   eor  x17, x16, x16, lsr #9             ; [2] 折叠高位 VPN 消除 2MiB 步长冲突
   ubfx x17, x17, #12, #9                 ; [3] 512-slot 索引 idx
   add  x17, x26, x17, lsl #4             ; [4] &read_tlb[idx]
   ; (若是写操作，紧接 1 条移位立即数加: add x17, x17, #2, lsl #12  即 +8192 指向 write_tlb)
   ldp  x17, x30, [x17]                   ; [5] x17 = cached_tag, x30 = host_bias
   sub  x17, x16, x17                     ; [6] delta = clean_addr.wrapping_sub(cached_tag)
   ; [可选 6b-6c] 仅当 op.size > 1 时发射（op.size == 1 如 LDRB/STRB 永不跨页，完全省略这两条！）:
   ; and  x17, x17, #0x7fffffffffffffff   ; [6b] 编码 0x9240fa31: 将负差值 [2^64-2^57, 2^64-1] 映射至 [2^63-2^57, 2^63-1]，彻底杜绝加 size-1 回绕过 0！
   ; add  x17, x17, #(op.size - 1)        ; [6c] 检验页内末端 offset + (size - 1) < 4096
   lsr  x17, x17, #12                     ; [7] 命中且不跨页 <=> 高 52 位全为 0
   cbnz x17, cold_slow_stub               ; [8] 零 NZCV 读写! 无需保存/恢复 PSTATE.NZCV!
   ldr  w_dst, [x30, x16]                 ; [9] 标量/单向量直接 [bias + clean_addr] 硬件访存!
   ; (注: 对 LDP/STP/LDAR/STLR/LSE/LD1 等无寄存器变址编码的指令，用 add x16, x30, x16 后寻址 [x16])
   ```
   > **无回绕完备数学证明（不依赖任何哈希无碰撞假设）**：
   > 对任意 $0 \le A < 2^{56}$ 与任意槽内标签 $T \in [0, 2^{56}) \cup \{\text{EMPTY\_TAG} = 2^{57}\}$：
   > - 当 `op.size == 1` 时（省略 `[6b-6c]`）：若 $A < T$，则 $D = (A - T) \bmod 2^{64} \in [2^{64} - 2^{57}, 2^{64} - 1]$，$D \gg 12 \ne 0$ 恒成立（即使相邻页碰撞如 `0x1ffff000` 与 `0x20000000` 同落槽 `256` 亦绝不误判）。
   > - 当 `op.size > 1` 时：若 $A < T$，$D \in [2^{64} - 2^{57}, 2^{64} - 1]$ 的 `bit 63` 恒为 `1`；经 `[6b]` 清除 `bit 63` 后落在 $[2^{63} - 2^{57}, 2^{63} - 1]$，再加 $s = \text{size} - 1 \in [1, 63]$ 后落在 $[2^{63} - 2^{57} + 1, 2^{63} + 62]$，既远大于 $4095$ 又远小于 $2^{64}$，`lsr #12` **100% 非零**；若 $A \ge T$，`bit 63` 本就为 `0`，`[6b]` 为恒等变换，精准检验 $A - T + (\text{size} - 1) < 4096$。全程 **0 分支增加、0 `NZCV` 污染、0 额外寄存器**。

