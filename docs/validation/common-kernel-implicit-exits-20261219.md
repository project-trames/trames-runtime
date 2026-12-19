# 隐式 VM exit 消除与度量报告（P0 / P1 / P2 / P3 / P5）

2026-12-19 · Runtime 基线 `c15cd6db`（接续 amd64 xAPIC `0x120`/ICR 清理）· 宿主 Apple Silicon Darwin 27.0.0 HVF

## 1. P0a 单操作成本微基准（Apple Silicon HVF，4 vCPU，24 MHz）

通过 `session_exit_bench` 探针（[exit_bench.rs](../../guest/common/exit_bench.rs)）实测：

| 操作 | 次数 | 均耗时 (ns/op) | 结论 |
|---|---:|---:|---|
| `cntv_arm_disarm` | 50,000 | 126.9 | AArch64 虚拟定时器直通，编程本身不 exit |
| `cntv_rearm` | 50,000 | 55.9 | 更新 `cntv_cval_el0` 直通 |
| `tlbi_vae1` | 50,000 | 193.1 | 本地 TLB 失效 |
| `tlbi_vae1is` | 50,000 | 196.9 | 广播失效仅多 3.8 ns，适合权限升级广播 |
| `tlbi_aside1` / `tlbi_aside1is` | 50,000 | 261.4 / 241.6 | 广播与本地成本接近 |
| `timer_expire_wfi_eoi`（立即到期） | 1,000 | 178.8 | 硬件直投 PPI 27 |
| `sgi_self_wfi_eoi` | 2,000 | 1,612.4 | `ICC_SGI1R_EL1` 触发 EL2 截获（1.61 µs） |
| `idle_ipi_oneway`（跨核 WFI↔SGI） | 1,000 | 4,455.1 | 跨核休眠唤醒单程 4.46 µs，为 futex 乒乓主要延迟源 |

## 2. 实施内容

- **P0（账本与跨端计数）**：新增零开销编译开关 `cfg(session_exit_probe)`（`HEADER` 词 116..127，`TRAMEXT1`）统计 `timer_write` / `timer_cancel` / `timer_fire` / `timer_stale` / `ipi_wake` / `ipi_map` / `ipi_recv` / `idle_ns` / `eoi` / `msr_rd` / `msr_wr`；HVF 采集 `hv_vcpu_get_exec_time` 与 `hv_vcpu_get_wait_for_interrupt_time`，KVM 接入 `KVM_GET_STATS_FD`，WHPX 接入 `WHvGetVirtualProcessorCounters`；新增 [session_exit_audit.py](../../tests/abi/guest/session_exit_audit.py) 与 [session_exit_load.c](../../tests/abi/guest/session_exit_load.c)。
- **P1（tickless-alone 空转时间片消除 + 零额外锁内联中断绑定）**：
  - [trames-engine](../../crates/trames-engine/src/lib.rs) 新增 `MemoryPause::maintenance_deadline()`、`Cpu::PREEMPT_IPI` 与 `Cpu::resident_interrupt()`；
  - [trames-session](../../crates/trames-session/src/run_queue.rs) 在 `Epoch::refresh_ready` 仅对 `newly_contended` 槽调用 `PREEMPT_IPI`；[Domain::enter_with_interrupt](../../crates/trames-session/src/run_queue/domains.rs) 与 [Group::enter_with_interrupt](../../crates/trames-kernel/src/task_control.rs) 在既有锁内一次性绑定每核预分配的 `CpuInterrupt`，消除重复加锁并跳过 Guest 上无意义的 `preemption_slots` 锁；
  - [guest/common/session.rs](../../guest/common/session.rs) 与 [guest/common/cpu.rs](../../guest/common/cpu.rs) 实现四态 `exec_state`（`KERNEL` / `USER_ARMED` / `USER_TICKLESS` / `USER_KICKED`）：独占核且无显式截止时省略 250 µs 时间片（全核繁忙时仅装载 `maintenance_deadline`），并发 IPI 通过 `exec_state` 原子合并为最多 1 次。
- **P2（amd64 lazy 定时器重编程 + x2APIC / TSC-deadline）**：
  - [guest/amd64/session/time.rs](../../guest/amd64/session/time.rs) 将硬件 `ARMED` 与逻辑 `timer` 解耦：`arm(0)` 延迟撤防，快速任务切换在 1 个时间片松弛内复用现有硬件截止，用户态/HLT 中过滤陈旧到期并按需重装；
  - 复用 `HEADER` 词 110 能力位（bit 0 = AVX、bit 1 = x2APIC、bit 2 = TSC-deadline），在 [kvm.c](../../tests/abi/guest/kvm.c)（x2APIC + TSC-deadline）与 [whpx.c](../../tests/abi/guest/whpx.c)（尝试 x2APIC 并自动回退 xAPIC）协商，不向内核引入 `cpuid` 指令。
- **P3（IPI 节制与 AArch64 `tlbi vae1is`）**：
  - 结合 `exec_state` 合并用户态 IPI；[guest/aarch64/session/cpu.rs](../../guest/aarch64/session/cpu.rs) 在多核权限升级（RO→RW）使用 `tlbi vae1is` 清除同 mm 兄弟核陈旧只读表项，撤销与回收仍保留既有静止协议。
- **P5（≤40 µs 自适应空闲短自旋）**：
  - [trames_shared::spin::Idle::wait_with_poll](../../crates/trames-shared/src/spin.rs) 与 [Resident](../../crates/trames-shared/src/embedding/resident.rs) 新增可选短自旋窗口，在置位 `WAITING` 前轮询 `PENDING`，命中时发送端省去硬件 IPI、接收端省去 `WFI`/`HLT` 与 EOI；
  - 初始预算为 `0`（闲置核零自旋），短唤醒（≤40 µs）自适应增长（4–40 µs），落空减半归零，任何 >40 µs 休眠立即清零，循环每 16 次检查一次 `spin_loop` 以避免 KVM PLE。

## 3. Apple Silicon HVF（4 vCPU）优化前后实测对比

| 负载 | 关键指标 | 基线（P0） | 优化后（P1+P3+P5） | 变化 |
|---|---|---:|---:|---|
| `alone`（200 ms 单任务） | `timer_write` / `timer_cancel` / `timer_fire` | 803 / 803 / 802 | **0 / 0 / 0** | **-100%** |
| `alone`（200 ms） | `eoi` / CPU 0 entries | 808 / 925 | **6 / 120** | **-99.3% / -87%** |
| `idle`（200 ms 休眠） | `timer_write` / `timer_fire` | 4 / 2 | **1 / 1** | **-75% / -50%** |
| `idle`（200 ms 休眠） | CPU 0 / 1–3 `exec_ns` | 1.94 ms / 24–29 µs | **1.35 ms / 23–26 µs** | 稳态空闲 CPU 无增长 |
| `pingpong`（4,000 次跨核 futex） | 总耗时 | 26.48 ms | **0.91 ms** | **29x 提速** |
| `pingpong` | `timer_write` / `timer_cancel` | 3,928 / 3,928 | **1 / 1** | **-99.97%** |
| `pingpong` | `ipi_wake` / `idle` / `eoi` | 3,928 / 3,928 / 3,929 | **7 / 7 / 10** | **-99.8%** |
| `pingpong` | CPU 0 / CPU 1 `exec_ns` | 8.52 ms / 7.87 ms | **1.62 ms / 0.98 ms** | **-5.2x / -8.1x** |
| `arrive`（独占核突增竞争） | 唤醒到运行延迟 | 139.3 µs | **23–33 µs** | **4–6x 提速** |
| `contended`（8 线程 / 4 核） | `preempt` / 墙钟 | 2,355 / 152.0 ms | **2,354 / 151.7 ms** | 公平抢占保持不变 |
| `session_mm`（4 核共享 mm） | `timer_write` / `timer_fire` / `ipi_map` | 1,968 / 31 / 3 | **1 / 0 / 0** | 几乎归零 |

## 4. 验证记录与未覆盖项

- **单元测试**：Apple 宿主 `trames-shared`（4/4）、`trames-engine`（491/491）、`trames-kernel`（111/111）、`trames-session` `run_queue::`（18/18）全部通过。
- **跨平台构建**：`x86_64-unknown-linux-gnu`（`trames-shared`、`trames-engine`）、`x86_64-unknown-none`（1 核与 4 核生产及探测内核，通过 `inspect_code` 409 万条指令审计）、`aarch64-unknown-none-softfloat`（1 核与 4 核生产及探测内核，通过 `inspect_code` 375 万条指令审计）全部通过。
- **HVF 回归**：`session_writes`（`--shared-mm` 与写回）、`session_mappings`（默认、`--executable`、`--pressure`、`--cow`、`--cow-tasks`）、`session_quantum`（1 核与 4 核）全部通过。
- **待硬件复测项**：amd64 KVM 与 Windows WHPX 真机上的 P0a 成本表、x2APIC/TSC-deadline 运行时验收、P4（FSGSBASE 是否值得）以及 P6（二阶段 EPT/Stage-2 缺页预填）留待对应硬件环境执行。
