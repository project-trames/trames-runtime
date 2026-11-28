# Complete fixed-state system encoding/error category — 2026-11-28

Validated Runtime baseline `6393ac13daa680e165135d69bab93307f20065e7`, Android
`d275307b9b7e23dfdaf523ce02ebf231788ffd67`. This closes every complete 32-bit word
in `0xD5xxxxxx` under the existing shared CPU profile. It does not advertise all
host system registers, privileged access, scalable state or authentication keys.

## Complete scope and HINT correction

An independent LLVM 23 assembler supplies **1,060 distinct admitted words**:
all 32 operands of the existing system-register reads/writes and cache operations,
all barrier/CLREX options, CFINV/XAFLAG/AXFLAG, both timed-wait register forms and
**all 128 architectural HINT immediates**. The full **16,777,216-word** byte sweep
matches the fixture exactly; all other **16,776,156 words** produce the original
reference instruction fault with unchanged whole CPU state. This is a complete
word enumeration, including every register and modifier bit, not a sampled selector
matrix. Baseline production source independently confirms the same non-profile
fault set; only the diagnostic admission assertion exempts the new HINT words.

Arm defines the [HINT immediate space and backward-compatible behavior](https://support.arm.com/documentation/111108/2026-09/Base-Instructions/HINT--Hint-instruction-?lang=en),
with readable [Arm-authored pseudocode](https://www.scs.stanford.edu/~zyedidia/arm64/hint.html).
The previous whitelist incorrectly rejected **98** HINT values. Shared stepping,
cached interpretation and cold JIT decoding now use one stateless classifier.
Unallocated hints and disabled authentication/BTI/GCS/profiling hints retain their
NOP profile; WFx retains permitted spurious wakeups and ordinary budget scheduling.
Guest hints never operate on host LR/control state or enable new extension state.
This does not claim that active host PAC/BTI/GCS functionality is passed through.

Unknown or privileged system accesses now use the original negative instruction
cache and original instruction identity/page-permission authority. Errors occur
only at the reached PC, preserving preceding retirement. No native hot check,
guest-text modification, extra permission rule, fence, lock, service thread,
CPU bank or full-state publication is added. Existing valid system, counter,
entropy, cache and barrier execution retains its original lowering and ownership.
Architectural register names and numeric system access are distinct from safe
forwarding; see [Arm's system-register syntax](https://support.arm.com/documentation/101754/0624/armclang-Reference/armclang-inline-assembler/Access-CPU-specific-System-registers-using-instructions-that-support-the-numeric-syntax).

## Acceptance and native-code identity

- Whole-state execution covers **2,048** HINT/NZCV programs, and both reference
  engines cover **6,144** HINT/timed-wait/NZCV cases. Guest executable bytes stay
  unchanged. LDXR→HINT→STXR covers all 128 values, two budgets and three memory
  modes (**768** programs) in the original reservation domain.
- The deterministic profile executes **7,524** dirty-GPR/vector, callback and
  budget programs on the actual ARM64 Linux host. All **224** counter/random
  register operands receive separate whole-state checks: counters are bracketed,
  entropy flags/results are checked, and unrelated banks remain exact. Missing
  host gates retain reached-PC instruction faults rather than interpretation.
- **3,767** rejected words cover the byte range, single-bit neighbors and explicit
  unknown/privileged/stateful system accesses. Cold/warm runs instrument original
  fetch/page queries, catching interpreter entry even when it faults without
  incrementing the fallback-retirement counter. Code replacement can change an
  error to a valid HINT and back; removing execute permission remains a memory
  fault. Dirty-prefix fault and reservation checks also pass.
- The old exact Runtime plus the same diagnostics executes one real failing test
  for the first missing HINT (`d503213f`) and one for the extra interpreter-decoder
  page query. These are execution failures after successful compilation.
- All **2,406 original system programs** across three compiler modes have
  byte-for-byte identical native code, with no pointer normalization. The **294**
  additional programs cover 98 new hints in those modes. Each hint's entire native
  stream equals the existing NOP stream. Operation/Block/Node/Frame remain
  **192/152/264/120 bytes**. This code evidence does not establish a timing ratio
  or resolve the prior integer timing variance recorded in the vector report.

## Platforms and integration

Actual 4-KiB ARM64 Linux passes JIT **41 unit + 146 integration (187)** in Debug
and Release. The final source receives a fresh Release unit run and affected
system-category run after removing a duplicate reference barrier condition;
unchanged integration passes are reused. Shared interpreter **56 unit + 3
integration (59)** passes on Linux and Apple. Apple JIT fallback **141** passes.
Strict scoped CPU/core Clippy, amd64 cross-Clippy, formatting and a fresh
current-source iOS interpreter build pass. The independent oracle uses the
already-installed pinned LLVM 23; no new toolchain or Android tools are installed.

Android Rust core passes JIT **10**, default **1**, strict lint, feature isolation
and notice checks. Its private explicit probe exercises 128 HINTs, 64 timed waits
and 10 rejected accesses, two budgets and three cold/warm repetitions (**1,212**
programs), dirty integer/FP prefixes, precise state/faults and unchanged text.
It checks both zero fallback retirement and zero interpreter decode entries.
JNI schema 1 / 40-byte layout / flags remain unchanged. These are Linux native
and Apple CPU checks; Android SDK/NDK/JDK/APK/device work stays on Windows, and
actual app-UID/ART/large-page-device acceptance remains separate.

The isolated iPad CPU graph is reused only after verifying unchanged owner
manifests/lock and all Runtime manifests. This is not a newly successful owner-root
`--locked` graph query; the previous lock mismatch remains distinguished from the
isolated graph. No owner iPad tracked file, runtime pin or lock is modified.

During integration main advanced to `e188a11a0925e1e8503943be7f4cfe2990b07cee`
(compression stream acceleration/session callers). Its complete changed-path list
is in the receipt; none changes this tested CPU/core dependency closure, manifests,
lockfile or fixtures. Fast-forward integration preserves that published commit
and reuses the unchanged CPU acceptance. Unrelated full product suites are left
to the normal integration CI. The previous LUT Runtime/Android CI completed green.

[Source hashes, assembly fixture, complete scan logs, baseline diagnostics,
code-generation streams and platform receipts](jit-system-encoding-20261128/receipt.json)
remain frozen. Generic unrecognized **load/store/other unowned** spaces and full
stateful hardware ownership remain in the [coverage plan](../roadmap/native-jit-coverage.md).
The overall native-ISA goal remains active.
