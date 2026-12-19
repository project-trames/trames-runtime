# 隐式 VM exit 消除与三端真机实测报告（P0 / P1 / P2 / P3 / P5）

2026-12-19 · Runtime 基线 `c15cd6db` · 三端物理真机实测：
- **AArch64 HVF**：Apple Silicon Darwin 27.0.0（24 MHz 虚拟计数器）
- **amd64 KVM**：物理机 `root@pve.lan`，Linux 6.14.8-2-pve，Intel J4105（无 AVX/APICv，开启 x2APIC + TSC-deadline）
- **amd64 WHPX**：物理机 `192.168.2.2`，Windows 11 Pro 26300，Intel Core i7-12700K（开启 AVX + x2APIC + APICv）

## 1. P0a 三端单操作成本表（4 vCPU）

通过 `session_exit_bench`（[exit_bench.rs](../../guest/common/exit_bench.rs)）实测：

| 操作 | Apple Silicon HVF (ns/op) | Linux x86_64 KVM J4105 (ns/op) | Windows 11 WHPX i7-12700K (ns/op) | 结论 |
|---|---:|---:|---:|---|
| 定时器编程 (`cntv` / `wrmsr`) | 55.9–126.9 | 2,925.9 (`tsc_deadline`) | 337.2 (`x2apic_timer`) | x86 每次定时写均陷入；ARM 直通 |
| EOI (`ICC_EOIR1` / `x2apic_eoi`) | ~100 | 4,105.5（无 APICv） | **71.0**（硬件 APICv 吸收） | WHPX x2APIC EOI 零拦截 |
| `rdmsr(FS_BASE)` | — | **36.8** | **20.2** | **KVM/WHPX 均硬件直通，零拦截** |
| `wrmsr(FS_BASE)` | — | **45.2** | **40.9** | 同上；**P4（FSGSBASE）已证伪无需开启** |
| `tlbi vae1` / `invlpg` | 193.1 (`vae1is`: 196.9) | 47.8 | 43.4 | ARM `vae1is` 仅 +3.8 ns |
| `cr3_reload` | — | 137.0 | 64.5 | 本地指令 |
| 定时器到期 + `WFI`/`HLT` + EOI | 178.8 | 6,584.2 | **107,146.6**（107 µs） | WHPX 定时器到期成本极高 |
| 跨核 `WFI`/`HLT` ↔ IPI 单程 | 4,455.1 | 6,810.3 | **8,841.9**（8.84 µs） | 跨核 futex 乒乓的主延迟源 |

## 2. 实施内容

- **P0（账本与跨端硬件计数）**：新增零开销编译开关 `cfg(session_exit_probe)`（`HEADER` 词 116..127，`TRAMEXT1`）统计 `timer_write` / `timer_cancel` / `timer_fire` / `timer_stale` / `ipi_wake` / `ipi_map` / `ipi_recv` / `idle_ns` / `eoi` / `msr_rd` / `msr_wr`；HVF 采集 `hv_vcpu_get_exec_time` 与 `hv_vcpu_get_wait_for_interrupt_time`（[arm_session_smp.h](../../tests/abi/guest/arm_session_smp.h)），KVM 接入 `KVM_GET_STATS_FD`（[kvm.c](../../tests/abi/guest/kvm.c)，按 `d->size` 步进读取），WHPX 接入 `WHvGetVirtualProcessorCounters`（[whpx.c](../../tests/abi/guest/whpx.c)，`Runtime` / `Activity(Intercepts)` / `Apic` 三组）；新增 [session_exit_audit.py](../../tests/abi/guest/session_exit_audit.py) 与 [session_exit_load.c](../../tests/abi/guest/session_exit_load.c)。
- **P1（`tickless-alone` 空转时间片消除 + 零额外锁内联中断绑定）**：
  - [trames-engine](../../crates/trames-engine/src/lib.rs) 新增 `MemoryPause::maintenance_deadline()`、`Cpu::PREEMPT_IPI` 与 `Cpu::resident_interrupt()`；
  - [trames-session](../../crates/trames-session/src/run_queue.rs) 在 `Epoch::refresh_ready` 仅对 `newly_contended` 槽调用 `PREEMPT_IPI`；[Domain::enter_with_interrupt](../../crates/trames-session/src/run_queue/domains.rs) 与 [Group::enter_with_interrupt](../../crates/trames-kernel/src/task_control.rs) 在既有锁内一次性绑定每核预分配的 `CpuInterrupt`，跳过 Guest 上无意义的 `preemption_slots` 锁；
  - [guest/common/session.rs](../../guest/common/session.rs) 与 [guest/common/cpu.rs](../../guest/common/cpu.rs) 实现四态 `exec_state`（`KERNEL` / `USER_ARMED` / `USER_TICKLESS` / `USER_KICKED`）：独占核且无显式截止时省略 250 µs 时间片（全核繁忙时仅装载 `maintenance_deadline`），并发 IPI 原子合并为最多 1 次。
- **P2（amd64 lazy 定时器重编程 + x2APIC / TSC-deadline）**：
  - [guest/amd64/session/time.rs](../../guest/amd64/session/time.rs) 将硬件 `ARMED` 与逻辑截止解耦，`arm(0)` 延迟撤防、快速切换复用未到期硬件截止，并在用户态与 HLT 内过滤陈旧中断；
  - 通过 `HEADER` 词 110 能力位（bit 0 = AVX、bit 1 = x2APIC、bit 2 = TSC-deadline）由 [kvm.c](../../tests/abi/guest/kvm.c)（x2APIC + TSC-deadline）与 [whpx.c](../../tests/abi/guest/whpx.c)（尝试 x2APIC 并自动回退 xAPIC）协商，不向内核引入 `cpuid` 指令。
- **P3（IPI 节制与 AArch64 `tlbi vae1is`）**：
  - 用户态 IPI 经 `exec_state` 合并；[guest/aarch64/session/cpu.rs](../../guest/aarch64/session/cpu.rs) 在多核权限升级（RO→RW）使用 `tlbi vae1is` 清除同 mm 兄弟核陈旧只读表项，撤销与回收保留既有静止协议。
- **P5（≤40 µs 自适应空闲短自旋）**：
  - [trames_shared::spin::Idle::wait_with_poll](../../crates/trames-shared/src/spin.rs) 与 [Resident](../../crates/trames-shared/src/embedding/resident.rs) 在置位 `WAITING` 前执行初始为 0、上限 40 µs、落空减半归零、>40 µs 休眠立即清零的自适应短自旋，命中时省去双端 IPI 与 `WFI`/`HLT`；循环每 16 次迭代执行一次 `spin_loop` 以避免 KVM PLE。

## 3. Apple Silicon HVF（4 vCPU）优化前后对比

| 负载 | 指标 | 基线（P0） | 优化后（P1+P3+P5） | 变化 |
|---|---|---:|---:|---|
| `alone`（200 ms） | `timer_write` / `cancel` / `fire` | 803 / 803 / 802 | **0 / 0 / 0** | **-100%** |
| `alone`（200 ms） | `eoi` / CPU 0 entries | 808 / 925 | **6 / 120** | **-99.3% / -87%** |
| `idle`（200 ms） | CPU 0 / 1–3 `exec_ns` | 1.94 ms / 24–29 µs | **1.35 ms / 23–26 µs** | 稳态空闲零增长 |
| `pingpong`（4,000 次跨核 futex） | 总耗时 | 26.48 ms | **0.91 ms** | **29x 提速** |
| `pingpong` | `timer_write` / `ipi_wake` / `idle` | 3,928 / 3,928 / 3,928 | **1 / 7 / 7** | **-99.8% 以上** |
| `pingpong` | CPU 0 / CPU 1 `exec_ns` | 8.52 / 7.87 ms | **1.62 / 0.98 ms** | **-5.2x / -8.1x** |
| `arrive`（独占核突增竞争） | 唤醒到运行延迟 | 139.3 µs | **23–33 µs** | **4–6x 提速** |
| `contended`（8 线程 / 4 核） | `preempt` / 墙钟 | 2,355 / 152.0 ms | **2,354 / 151.7 ms** | 公平抢占不变 |

## 4. amd64 KVM（`pve.lan`）与 Windows 11 WHPX（`192.168.2.2`）真机实测结果

全部 11 项镜像（`idle4`、`alone4`、`pingpong4`、`contended4`、`arrive4`、`mm4`、`writes4`、`mappings4`、`quantum4`、`alone1`、`quantum1`）在 KVM 与 WHPX 上 **11/11 全部通过**，每 vCPU 仅 1 次终结返回（`KVM_RUN=1` / `WHvRunVirtualProcessor=1`）：

| 负载 | Linux KVM（J4105，x2APIC+TSC-DL） | Windows 11 WHPX（i7-12700K，x2APIC） |
|---|---|---|
| `alone4`（200 ms） | `timer_w/c/f=0/0/0`，`mmio=0`，`halt=1`，`pf_taken=1744/1971 exits` | `timer_w/c/f=0/0/0`，`cpu0 msr=14 hlt=0 npf=1755`，闲置核 `total_ns=111–128 µs` |
| `alone1`（200 ms） | `timer_w/c/f=0/0/0`，`ipi=0`，`eoi=0` | `timer_w/c/f=0/0/0`，`msr=8`（`msr_rd=658` 全直通！），`npf=1759` |
| `idle4`（200 ms） | `timer_w/c/f=1/0/1`，`idle=4` | `timer_w/c/f=1/0/1`，`cpu1–3 total_ns=113–123 µs`（稳态零自旋） |
| `pingpong4`（4,000 次跨核 futex） | **12.77 ms**，`timer_w/c=1/0`，`ipi=188`，`mmio=0` | **1.77 ms**（442 ns/handoff），`timer_w/c=1/0`，`ipi=27`，`hlt=9+17` |
| `contended4`（8 线程 / 4 核） | `timer_w/c/f=2274/17/2079`（99.3% 撤防省掉），`mmio=0` | `timer_w/c/f=2435/9/2224`，`eoi=2440` 中 WHPX `eoi=0`（APICv 吸收），`msr_rd=25382` 零拦截 |
| `arrive4` | `user_ipi=1`，`latency=166 µs`（J4105） | `user_ipi=1`，`latency=137 µs` |
| `quantum4` / `quantum1` | `renew=0 cap=0 timer_c=0`，`preempt=257/256` | `renew=0 cap=0 timer_c=0`，`preempt=256/256` |
| `mm4` / `writes4` / `mappings4` | 全部 `exit=0`，`timer_w/c` 为 `3/2`、`1/0`、`0/0` | 全部 `exit=0`，`timer_w/c` 为 `2/1`、`0/0`、`0/0` |

## 5. 硬件账本结论与后续决策

- **P4（FSGSBASE）确认不做**：WHPX `alone1`（658 次 `rdmsr` -> `msr=8`）与 `contended4`（25,382 次 `rdmsr` -> 0 次额外 MSR 拦截）以及 KVM 微基准（36.8 ns）实锤 FS/GS base MSR 硬件直通，无需为内核改变用户态 ABI。
- **P6（二阶段 EPT / NPF 预填）成为剩余最大隐式 exit**：KVM `alone4` 中 `pf_taken=1,744` 占总 VM exit（1,971）的 **88.5%**；WHPX `alone4` 与 `mappings4` 中 `npf` 达 1,755–3,449 次（占短运行期总耗时 ~35%）。后续按需在 Linux KVM（`MADV_POPULATE_WRITE` + `MADV_HUGEPAGE`）与 Windows WHPX（`WHvAdviseGpaRangeCodePopulate`）推进。

## 6. 验证记录

- **单元测试**：Apple 宿主 `trames-shared`（4/4）、`trames-engine`（491/491）、`trames-kernel`（111/111）、`trames-session` `run_queue::`（18/18）全部通过。
- **跨平台构建**：`x86_64-unknown-linux-gnu`（`trames-shared`、`trames-engine`）、`x86_64-unknown-none` 与 `aarch64-unknown-none-softfloat`（1/4 核生产及探测内核 + `inspect_code`）、`root@pve.lan` Linux GCC 编译 `kvm.c`、Windows 11 MSVC 编译 `whpx.c` 全部零警告通过。
- **三端真机回归**：Apple Silicon HVF、Linux x86_64 KVM、Windows 11 WHPX 全部通过。
