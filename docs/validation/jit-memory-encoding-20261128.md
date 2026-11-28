# Complete load/store encoding/error category — 2026-11-28

Runtime baseline `cec48f55a166cb21134889d1b082ea8a7fe108d3`; Android baseline
`43492b0c5b2a62bc255eb31c26445d77b8b04b7f`. This completes load/store decoding and
error closure for the current shared CPU profile, using the original native
fragments, Memory/View authority and existing CPU banks.

## Complete encoding scope

An explicitly executed optimized audit enumerates all **1,073,741,824 complete
32-bit words** in A64 load/store primary groups 4/6/12/14, including every operand,
modifier and literal bit. There are **497,663,116 metadata/MOPS admissions**,
**575,415,156 unchanged-state reference instruction faults**, and **663,552 closed
capability rejections**, with **zero untranslated reference executions**. This
classifies encodings under the existing profile; it does not execute a billion
real memory instructions or promise every dynamic CPU state succeeds. Existing
MOPS stage/state/fault rules remain owned by their earlier category.

The normal independent matrix contains all **1,048,576 high/middle selectors**
at Rn=1/Rt=0. LLVM 23 finds **488,310 valid native/profile admissions**, zero
invalid admissions, and 771 allocated unadmitted words. Every unadmitted word is
classified: unavailable sanitized LOR (8), unadvertised tag-setting MOPS (360),
privileged block tags (3), overlapping LSE128 operands (12), or constrained
exclusive status overlap (388). No allocation is silently left unclassified.
The declared LLVM feature mask is retained; this is not all later host ISA.

Cold metadata decoding is separated from W^X fragment publication so the entire
space can be audited without allocating executable code for each candidate.
The same Operation layout, fragments, allocator, address calculations, ordering,
callback and reservation authority remain in production. Unknown words use the
original negative cache and instruction/page identity. No native hot preflight,
new permission rule, stronger ordering, lock, extension bank, coordinator thread
or guest-text rewrite is introduced.

## Corrected reference boundaries

The audit finds two unallocated families previously interpreted as usable:
non-temporal LDPSW and unscaled prefetch encodings with unsupported addressing
modes. Both shared reference engines now reject them before any data access.
Cold JIT decoding rejects those prefetch modes too. All **5,632** frozen reserved
words independently fail LLVM allocation and produce **actual ARM64 SIGILL**.
The raw hardware test runs fixed RX code in child processes with a child-local
SIGILL handler; it does not generate thousands of system crash reports.

Vector pair loads with identical destinations have constrained behavior. Arm's
[load-pair description](https://www.scs.stanford.edu/~zyedidia/arm64/ldp_fpsimd.html)
permits an undefined-instruction choice. The reference now matches that existing
native choice, rather than introducing software unknown-value state or issuing
a host instruction with overlapping physical targets. Related allocation and
prefetch syntax are independently checked with LLVM; see Arm's
[data-transfer instruction reference](https://support.arm.com/documentation/100076/0100/A64-Instruction-Set-Reference/A64-Data-Transfer-Instructions?lang=en).
Existing malformed exclusive/tag operations also reject encoding constraints
before alignment checks, retaining the correct reached-instruction boundary.

The frozen reference set contains **7,168** reserved/constrained words. Both
reference paths check them against three unmapped/misaligned/extreme operand
states (**43,008** cases), requiring an exact instruction fault and unchanged
whole architectural state. Independent baseline diagnostics run one real failing
reference test and one real failing extra-decoder-entry test after successful
compilation.

## Actual execution, memory and machine code

On actual 4-KiB ARM64 Linux, every admitted ordinary memory-fragment selector
executes or reaches its precise boundary through the existing abstract CpuMemory
transport: **481,734 successes**, **3,072 alignment faults**, **360 absent-host
rejections**. Whole CPU state, retirement and canonical write effects match the
reference. Native decode-entry and fallback-retirement counts are both zero.
These are real native fragments with deterministic callback operands; they are
not a claim that every case uses a direct RAM alias. MOPS has its separate
existing acceptance, and actual Memory/View aliases, COW, cross-page staging,
concurrency and fault recovery remain covered by the reused differential suite.

**15,912** rejected/corrected fixture entries check cold/warm lookup, fetch/page
tracing, explicit code replacement and execute-permission removal. Decoder-page
tracing catches interpreter entry even when an error retires zero instructions.
**4,176** dirty-GPR/vector, callback, budget and allocated-neighbor programs pass
across three memory modes. Additional checks retain the exact existing exclusive
reservation token across an instruction fault and explicit CPU resumption. Store
exclusive results retain permitted spurious failure; no successful winner is
promised.

All **4,107** old/current cold metadata/fragment cohort entries, including 601
non-fragment cases, are byte-for-byte identical. **3,506** original published
memory fragments and their operand metadata match without pointer normalization;
Operation remains **192 bytes**. The frozen SHA256 is
`d5a2ace4fccf79c4f63dc24519d1886cfe8822afd07233f508854573f091d166`.
This proves code/metadata identity for the cohort, not universal timing, KVM
parity or a resolution of prior integer timing variance. No timing claim is
made from these validation loops.

## Platforms, CI and reproduction

Linux JIT broad suites pass **44 unit + 148 integration** in Debug and Release;
the two added reservation checks pass separately in both modes, giving **194**
passed checks in the final category. The billion-word and raw-hardware audits
are two additional explicit optimized checks. They are marked long/explicit in
the normal suite and were actually run; they are not unexecuted skipped evidence.
Shared interpreter **57 unit + 3 integration (60)** passes on Linux/Apple. Apple
JIT fallback **143** passes before the native-only reservation addition, which
is inactive there. Scoped strict CPU/core Clippy, amd64 CPU cross-Clippy, current
source iOS interpreter compilation and formatting pass. Later diagnostic-only
additions reuse unchanged production/full-scan evidence and rerun affected checks.

Android Rust core passes JIT **11**, default **1**, strict lint, feature isolation
and notices on Linux/Apple. Its explicit native probe runs **636** reserved/
constrained, valid-neighbor and unknown-word programs, budgets 1/64 and three
repetitions, with dirty integer/FP prefixes, whole state, precise faults,
unchanged guest code and zero interpreter decode/retirement. JNI schema 1 /
40-byte layout / flags remain unchanged. SDK/NDK/JDK/APK and device work stays on
Windows; Linux acceptance does not establish Android app-UID/ART/large-page use.

The isolated iPad graph is reused after verifying unchanged owner manifests/lock
and every Runtime manifest; a fresh current iOS interpreter build passes. This
does not relabel the previous owner-root locked-resolution mismatch. No owner
iPad tracked files, runtime pin or lock are modified.

The previous format repair's Android CI and Runtime software-JIT job passed;
full Runtime CI then found two amd64-only unused test helpers/imports in the
parallel compression-stream addition. This batch gates those test items with
their existing AArch64/Unix callers. Scoped accel Clippy passes on Linux ARM64
and Apple; actual amd64 workspace verification is left to integration CI.
No C cross toolchain is installed for that test-only change. Actual merged
Runtime and Android workspaces receive format checks before publishing.

Reproduce exhaustive acceptance with `cargo test -p trames-jit --features
native-aarch64 --release --locked complete_load_store_words -- --ignored
--nocapture` and the same command with `reserved_load_store_corrections_are_sigill`.
The ordinary selector test can emit `TRAMES_JIT_MEMORY_ADMITTED`; verify that file
with `scripts/audit-jit-memory-encoding.py INPUT --output DIRECTORY` using the
existing pinned LLVM 23. [Receipt and frozen artifacts](jit-memory-encoding-20261128/receipt.json)
include source hashes, exact commands, counts, independent allocation reasons,
baseline failures, hardware results and old/current fragment streams. Remaining
reserved/control spaces, stateful host features and real Android acceptance stay
in the [coverage plan](../roadmap/native-jit-coverage.md).
