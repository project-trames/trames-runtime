# Thunk / Vulkan Phase 3 — 2026-11-30

Continues Runtime `477d3a3d`. Adds negotiated compact argument envelopes and
64KiB variable recording tapes, retaining the existing fixed packet for older
hosts and explicit rollback. Common recording commands use stack or borrowed
payloads; warm transport does not allocate. Allocation-free replay of every
supported graphics/synchronization command is not established by this round.

## Transport and compatibility

Backend accepts 0–128 argument bytes in multiples of eight, zeroes absent
arguments and reads only the supplied prefix. Invalid sizes fail before guest
memory access. Guest CALL/COMMAND macros infer argument count at compile time;
a compile-time array bound preserves the previous maximum of 16 arguments.
Error tracing reads only present words, including zero-argument errors.

Guest bootstrap calls retain 128-byte envelopes. Actual physical-device discovery
negotiates capability bit 19 before selecting compact calls; older hosts retain
128-byte arguments. Guest option `TRAMES_VULKAN_COMPACT_WIRE=0|false|off` keeps
the original envelope. Its gate/option remains process-cached, without repeated
getauxval/getenv calls. The new host remains compatible with old ICDs.

Tape capability bit 18 selects operation 277. Each command buffer lazily owns
65536 payload bytes plus a 16-byte header, allocated through its original guest
allocator. Older hosts / `TRAMES_VULKAN_COMMAND_TAPE=0|false|off` use operation
276 and the original 64-record packet. The mode is cached on that command buffer.
Both options are guest environment variables, set before process initialization;
they are separate from the host CPU configuration flags.

Each tape frame contains one u64 header, its actual scalar arguments and owned
variable payload. Header bits 0–15 encode operation, 16–20 argument count and
32–47 total frame qwords; other bits are reserved. Payload offsets are relative
to that frame and zero remains NULL. Nested structures and arrays are copied
before the public command returns. Scalar draw frames occupy 56 bytes (1170
per full tape); shorter pipeline-bind frames can approach 2048. Descriptor-heavy
frames with arrays fit fewer, so the input's 1000–2000 estimate is not universal.
EndCommandBuffer is a terminal frame and flushes the tail together with End.

Oversized payloads flush the accepted prefix then use the original immediate
operation. Allocation failure uses that same immediate path. Failed publication
clears pending counts before invoking the host and is never replayed by the
frontend. Reset/begin retain tape allocation; command-buffer release frees it.
Guest pool flushing resumes from its last stable matching child under the
existing device-list lock, avoiding repeated scans of already visited prefixes.
It does not retain an unrelated pool's pointer across calls. No new lock or
worker is introduced; Vulkan's original external synchronization still applies.

## Host replay and hot commands

Backend retains a Vec<u64> snapshot. It grows only to peak requested length and
does not re-zero warmed tails on smaller/larger subsequent packets. One guest
read completes before any native effects. A linear preflight checks every frame's
length, reserved bits, operation, argument count, device/command ownership and
terminal End position. Replay decodes already-proven fields without repeating
header admission. The existing Packet memory embedding now borrows frame bytes
without another payload allocation; reads cannot escape that owned frame.

This preserves the existing fault distinction: a snapshot fault precedes effects;
a malformed envelope records nothing; a malformed later payload/resource can
reject after an accepted prefix, but returns a packet/Vulkan error and cannot
enter a guest-mm fault checkpoint that would replay it. Resource and original
Vulkan checks remain at their existing command handlers, rather than duplicating
a whole resource-validation pass. Original ExecuteCommands and End completion
collection boundaries remain inside replay.

The outer call's Device reference is reused for the whole fixed/variable batch
and graphics handler, removing repeated Arc atomics. Descriptor bind already
uses its Phase 2 stack arrays. CopyBuffer uses bounded stack words/regions;
PushConstants uses 128 stack bytes; viewport/scissor variants use scalar arrays;
vertex bind variants use bounded stack handle/offset/stride arrays. Vertex and
stride tracking use direct indexed Vec slots instead of trees, retaining capacity
across reset while dropping old resource references.

UpdateBuffer borrows owned packet bytes through the existing CpuMemory synchronous
read-chunk interface. The [Vulkan command contract](https://docs.vulkan.org/refpages/latest/refpages/source/vkCmdUpdateBuffer.html)
copies source bytes into command-buffer storage during that call. Immediate guest access keeps that interface's original
permissions and region protocol; cross-fragment staging reuses a separate byte
Vec. No guest pointer or region guard escapes the native call. There is no new
CPU/native memory policy, global lock, per-store bookkeeping or busy polling.

## Costs and remaining work

A tape-enabled guest command buffer retains 65552 bytes versus the old 25096
bytes (about 39.5KiB extra); legacy mode now uses 25104 bytes, including new mode
metadata. Guest allocation callbacks and ordinary free own these allocations.
The host adds two Vec headers (48 bytes/Backend), up to 64KiB logical tape
bytes and 64KiB logical immediate-update staging, outside existing guest RAM/GPU
allocation accounting. Geometric Vec growth can reserve more capacity, approaching
128KiB for each cache; capacity is retained until device/Backend retirement. Device retirement releases these caches and Phase 2
update scratch. Initial growth still allocates and initializes storage.

Stack CopyBuffer words plus native regions occupy about 3KiB; PushConstants uses
128 bytes, vertex variants a few hundred bytes. Bounded initialized arrays avoid
unsafe uninitialized byte borrows but still initialize unused stack capacity.
Vertex tracking headers do not enlarge Object; their lazy allocations are reused.

Complex image/buffer barriers, dynamic-rendering attachments, synchronization2
arrays and query/feedback tracking still have temporary/state allocations.
New resource membership can grow Phase 2 indexes. Therefore the verified zero
allocation result applies to warmed transport and the measured viewport stream,
not every Vulkan recording command, every first recording or native driver C
allocations. Wider packets can hold the existing Context lease longer; the
legacy option retains smaller publications when that tradeoff matters.

## Validation and measurements

Apple units: 75 passed, 24 ignored; Linux: 76 passed, 10 ignored. Strict
release Clippy passes on both. Twenty-two serial patched MoltenVK and eight
Linux lavapipe cases pass. The final End completion-boundary amendment passes
its actual GPU byte-output case separately on both hosts; unchanged unrelated
passes are reused. Locked FFI, Mac, Linux, Android host-app and iOS device/
simulator checks pass against final source. No installation/release is claimed.

A final single-row descriptor update also uses its negotiated 64-byte prefix;
Apple sanitizer fixtures and a four-CPU actual template-compute follow-up pass.
The earlier complete matrix covers the same tape implementation.

New tests cover prefix-only transport reads at an unmapped-page boundary,
zero-argument envelopes, invalid sizes, malformed frame headers/owners/terminal
End, snapshot faults before effects, malformed later payloads without checkpoint
replay, reused snapshot allocation and exact GPU transfer bytes after merged End.
C serialization passes Apple ASan/UBSan and Linux UBSan: old/new protocols,
2500 draws in three tape publications including End, nested mutable input
snapshots, 64KiB oversized fallback, reset reuse, thread handoff, 260 interleaved
pool children, custom allocator/OOM and failed-publication paths. A separate
fixture negotiates compact calls through actual ICD discovery and verifies old
hosts, disabled options, implicit zero tails and zero-argument error tracing.
Phase 0 frontend gate/wait/reset checks remain green on Linux. Original-musl ICD
build, current-source artifact verification and mismatch rejection pass.

The original Alpine loader -> ICD -> final Runtime -> Apple GPU comparison
passes five compute/render modes at one and four CPUs (10 pairs), with byte-equal
compute and pixel output. Compared with the Phase 2 ICD on the same Runtime,
worker calls are 159 -> 153 for default/template compute, 158 -> 152 coherent,
104 -> 101 compatible dynamic rendering, and 119 -> 116 clear attachments.
These small scenes mainly save merged-End calls. With both guest options
explicitly disabled, four-CPU template compute and compatible dynamic rendering
match old output and restore 159 / 104 calls. Complete Zink/application FPS is
not measured. The integration runner uses the preserved existing CLI checkout
`be4f9a7d`; its unrelated gitlink is not part of this delivery.

Four alternating cycles per host compare the same `tape-cost` source appended
to baseline Runtime `477d3a3d`. Linux runs before Apple, with no builders or other
tests during timing. Each arm records 65536 actual native viewport commands.
The caller's Rust allocation counter is disabled for timing and measured in a
separate warm pass. Its lightweight allocator wrapper is present in all arms;
native driver C allocations and other threads are outside the counter.

| Arm | Commands/publication | Rust allocations/publication | Apple ns/command | Linux ns/command |
| --- | ---: | ---: | ---: | ---: |
| Baseline fixed packet | 64 | 131 | 59.738 | 67.227 |
| New fixed packet | 64 | 3 | 32.406 | 43.916 |
| New tape | 1024 | 0 | 30.327 | 39.539 |

Tape throughput improves 1.970x Apple / 1.700x Linux over baseline. Relative to
new fixed packets, tape adds 1.069x / 1.111x in this host-only kernel; guest HLT
and serialization savings are outside this timing. Serialized bytes for this
shared-viewport benchmark are 136.5 -> 56 per command. Warm framing/viewport
allocation acceptance passes, while the input's all-command zero-allocation
objective remains partial for the complex cases listed above. Continue Phase 4.

[Receipt manifest](thunk-vulkan-phase3-20261130/manifest.json) retains all raw
cycles, allocation counts, scripts, native and C logs, guest output/pixels and
frozen artifact identities. Paired product receipts retain build logs.
