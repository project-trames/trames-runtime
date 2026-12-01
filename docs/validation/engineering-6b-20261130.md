# Engineering6B — subsystem configuration convergence

[Exact17-name migration, rollback limits and process-vs-manifest scope](../architecture/acceleration-configuration.md).
Base Runtime20979ee286aa3e135ce35ec56b76d8fc4efa9157. Six memory and11 Vulkan
fine variables removed immediately, no aliases. Mature2048 View row capacity,
TLB reuse, lazy versions and idempotent export publication are unconditional.
Three Snapshot policy bools/hot branches removed. Memory/VFS coarse controls
remain; one new Vulkan coarse control selects the previous stage strategies
at their original cold admissions. Existing CPU `[flags]`/diagnostics preserved.

These controls are host-process environment options, not newly implemented
per-environment memory/Vulkan/VFS manifest flags. Unknown manifest fields still
fail. No global environment mutation pretends to isolate concurrently running
VMs. This remaining configuration scope is explicit in the migration guide.

## Four alternating cohorts /112 fresh processes

Same-source original B2/B3/B4 and separate admitted B3/B4, actual staged coherent
provider and driver-backed cold record/End/submit benchmark on both hosts.
Apple16KiB product static MoltenVK, Linux4KiB Lima on same physical Apple machine.
Linux singleB2/record pinnedCPU2, multiworker cells mask0–3. No builders/tests/
guest work overlap timers. Setup excluded by operation timers, included by wait4
process costs. Every checksum/operation count identical across8 memory runs/cell.
No sample omitted, including first-cohort slower admittedB3 and GuardedB2 samples.
These results are relative to immediately preceding code, not cumulative early-
round gains and not a false-overflow-profile experiment.

| Host / workload / mode-or-workers | Base ms | Candidate ms | Gain |
| --- | --- | --- | --- |
| apple / admitted b3 / 1 | 3.519500 | 3.514875 | 1.0013x |
| apple / admitted b3 / 4 | 50.511459 | 49.397146 | 1.0226x |
| apple / admitted b4 / 2 | 8.008313 | 7.883958 | 1.0158x |
| apple / admitted b4 / 4 | 11.309688 | 11.064292 | 1.0222x |
| apple / original b2 / exclusive | 83.842792 | 83.757937 | 1.0010x |
| apple / original b2 / guarded | 94.062145 | 100.272875 | 0.9381x |
| apple / original b2 / readonly | 19.116062 | 19.100333 | 1.0008x |
| apple / original b3 / 1 | 11.346666 | 11.151355 | 1.0175x |
| apple / original b3 / 4 | 44.175854 | 48.956626 | 0.9023x |
| apple / original b4 / 2 | 69.386021 | 69.186062 | 1.0029x |
| apple / original b4 / 4 | 141.645583 | 140.832375 | 1.0058x |
| apple / vulkan record / 0 | 0.001729 | 0.002292 | 0.7545x |
| apple / vulkan record / 1024 | 0.036771 | 0.037041 | 0.9927x |
| apple / vulkan record / 256 | 0.014833 | 0.012979 | 1.1428x |
| apple / vulkan staged / guarded/1 | 2.703875 | 2.468313 | 1.0954x |
| apple / vulkan staged / guarded/4 | 4.422458 | 3.666812 | 1.2061x |
| apple / vulkan staged / serial/1 | 3.006979 | 2.905083 | 1.0351x |
| linux / admitted b3 / 1 | 4.219761 | 4.203741 | 1.0038x |
| linux / admitted b3 / 4 | 51.438038 | 50.340596 | 1.0218x |
| linux / admitted b4 / 2 | 9.228755 | 8.801066 | 1.0486x |
| linux / admitted b4 / 4 | 12.818702 | 12.180617 | 1.0524x |
| linux / original b2 / exclusive | 86.647613 | 83.960168 | 1.0320x |
| linux / original b2 / guarded | 100.889340 | 100.592194 | 1.0030x |
| linux / original b2 / readonly | 18.474926 | 18.794385 | 0.9830x |
| linux / original b3 / 1 | 12.546118 | 12.500201 | 1.0037x |
| linux / original b3 / 4 | 52.594082 | 48.256591 | 1.0899x |
| linux / original b4 / 2 | 71.031445 | 71.244280 | 0.9970x |
| linux / original b4 / 4 | 141.813014 | 142.057971 | 0.9983x |
| linux / vulkan record / 0 | 0.001125 | 0.001541 | 0.7298x |
| linux / vulkan record / 1024 | 0.047167 | 0.048709 | 0.9683x |
| linux / vulkan record / 256 | 0.025125 | 0.016979 | 1.4798x |
| linux / vulkan staged / guarded/1 | 2.648716 | 2.637341 | 1.0043x |
| linux / vulkan staged / guarded/4 | 3.780656 | 3.652344 | 1.0351x |
| linux / vulkan staged / serial/1 | 2.937237 | 2.950716 | 0.9954x |

Vulkan record value is **record+End total**, not submit or whole GPU roundtrip;
full component values remain in metrics.json. Staged uses actual provider/merge
and stand-in native allocation, not a GPU queue. Original B4 lacks complete idle
stripe admission; admitted benchmark remains separate, never substituted.

## Regressions retained, not explained away

- apple original b2 guarded: -6.19% speed.
- apple original b3 4: -9.77% speed.
- apple vulkan record 0: -24.55% speed.
- apple vulkan record 1024: -0.73% speed.
- linux original b2 readonly: -1.70% speed.
- linux original b4 2: -0.30% speed.
- linux original b4 4: -0.17% speed.
- linux vulkan record 0: -27.02% speed.
- linux vulkan record 1024: -3.17% speed.
- linux vulkan staged serial/1: -0.46% speed.

Apple original GuardedB2 -.062 relative speed and original4-workerB3 -.098 are
material negative cells. B3 uses four shared Views without complete private/
stripe admission; it retains original region RMW. The source audit finds no new
per-read RMW/check in this change: removed snapshot policy controls affect dirty
publication/retirement and cold table acquisition, while cached scalar reads keep
their original backend. This narrows the changed mechanisms but does **not**
establish a physical/layout/compiler cause. Empty recording is a cold microsecond
cell (candidate2.292us Apple/1.542us Linux), and also regresses materially. Shared
coarse OnceLock replaces per-stage cells at existing admissions; no new static
scope collection was added. Causes remain unproved; no favorable rerun or changed
warmup definition replaces these samples. Optimizations remain enabled as owner
requested; this phase does not claim universal>=1.00x or old5A<=5% goal solved.

## Checks, reuse, layout and rollback

Memory native348 Apple/352 Linux units, default324 Apple/327 Linux, integrations2+4, manual
ignores3; same native unit suite passes with coarse memory off both hosts.
Interpreter84 units plus2+1+2 integrations both hosts; Linux157 native units4
manual ignores and159 exact native differential cases pass. Vulkan78/79 units
(30/16 manual/driver ignores) pass with coarse on and off. Actual driver26/12
pass default-on; actual coherent-byte/clean-token fallback test1 each also passes
with Vulkan coarse off. No new driver was built.

Strict all-target production/test Vulkan lint both hosts; memory strict lint
currently has only named `items_after_test_module` exception for the pre-existing
bench-only impl placement. Two old needless_borrow test warnings fixed here; the
initial failing strict attempt is retained. Pure6C split removes the last
exception. No blanket source allow. RootFFI, actual AndroidCore nativeJIT consumer,
MacHVF/LinuxKVM compatibility checks and iOS device/simulator Vulkan checks pass.
No physical mobile install; unchanged guest scenes and unrelated network/VFS
acceptance reused rather than rerun for configuration-only changes.

Removed-name subprocess receipt sets former slot/reuse/export/version options to
off/256 and still observes slots2048/reuse=true/exports=true/lazy=true. Source has
no reads/aliases for any17 removed names. Current native-bench layout: View568B,
Frame176B, Snapshot792B, MutablePage176B. No baseline-layout saving claimed for
three removed bools because padding/layout may absorb them. No new heap field,
ordinary-write counter, fence, global lock, busy wait or service thread.

wait4 CPU/RSS include allocations, dataset materialization, thread startup,
loading and teardown; they are not per-operation costs:

| Host / arm | Median process CPU ms | Median max RSS MiB |
| --- | --- | --- | --- |
| apple / base | 187.375 | 12.688 |
| apple / candidate | 195.178 | 12.695 |
| linux / base | 204.284 | 12.535 |
| linux / candidate | 204.790 | 12.535 |

Per-case raw costs are authoritative; pooling dissimilar workloads above is only
process-scale context, not a universal cost comparison. Complete rollback uses
paired Runtime/product pins. Coarse memory-off does not undo stable row/version
policy; Vulkan-off can decline optional dedicated import requests; VFS-off never
re-enables per-operation sync. Old fine variables silently have no effect, so
migrate launch configuration using the linked table. Continue6C pure split and
final all-track gap index. [All receipts/source/ELF identities](engineering-6b-20261130/manifest.json).
