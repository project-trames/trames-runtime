# AMD64 mainline integration — 2026-12-05

Runtime main `2ea87d63` and the published AMD64 branch `56efe06f` are joined by
merge commit `b6bb6bee18f145cc1154ad9b991c46d8d23b5486`. Linux main `c729056`
and its published AMD64 branch `f0d2fee` are joined by
`2f9b62c`, with the Runtime submodule and runtime-version.json both pointing to
that Runtime merge. Original tested commits remain ancestors; no published
history is rewritten.

The supported execution pairs remain ARM64 on ARM64 and AMD64 on AMD64.
Guest ABI selection is compiled in. AMD64 uses KVM and has no interpreter;
native Windows execution is outside this checkpoint.

## Integration changes

The five main-only Runtime commits, including writable-code epoch/cache
invalidation and ordinary interpreter memory access changes, are retained.
Automatic Rust merges preserve their interpreter/memory implementation while
adding the branch's generic architecture contracts. Conflicts in gVisor
integrity.py, integrity_test.py and prepare.py retain the main integrity audit
and add the branch's independent peers and cross-build records.

The architecture boundary check now admits the standalone trames-x86_64 crate
and requires its dependency closure to contain only itself and trames-execution.
Runtime CI prepares both source-checked guest CLIs before all-feature checks.
Linux build CI selects guest-amd64 and the amd64 guest CLI on the AMD64 job;
ARM64/macOS jobs retain the default ARM64 profile. The Linux README describes
matching ISAs, build commands and ARM64 SMCCC/MMIO versus AMD64 OUT transport.

Mainline rustfmt is applied to the branch's Rust changes. Full-feature tests
found three test assumptions still tied to ARM64: epoll data offset, stat byte
layout and cpuinfo BogoMIPS field casing. Their existing resource/read/write
assertions now check the compiled profile. The codegen example also drops an
unused trait import. These integration fixes do not change production syscall
semantics or add runtime architecture dispatch.

## Local validation

The [evidence directory](amd64-main-integration-20261205) contains compressed
logs and an exact build receipt. Passed checks are reused when only another
package's test fixture changes:

- Runtime workspace/all-target/all-feature Clippy with warnings denied passed;
  affected Linux/VFS targets also passed after the test fixes.
- Every Runtime workspace package's all-feature tests and all doctests passed
  through the original run plus affected-package reruns. Original failures are
  retained in the logs. The final syscall package has 620 unit passes, one
  existing ignore and nine integration passes; VFS has 1,331 passes and two
  existing ignores. The interpreter has 109 unit passes and six integration
  passes; the JIT differential suite has 154 passes.
- Default ARM64 Runtime workspace tests passed separately. Both guest CLI
  artifacts were freshly source-checked and built.
- Runtime all-feature release build and reclaim-footprint example passed.
  Linux ARM64 Runtime Session and Linux product workspace checks passed.
- Linux AMD64 product workspace/all-target Clippy passed with guest-amd64.
  Apple trames-core/trames-ffi checks passed after adding the two new internal
  dependency edges to the product lockfile.
- gVisor harness/integrity/graph/comparison/syscall-entry tests and packet
  harness tests passed (42 checks total). YAML parsing, rustfmt and whitespace
  checks passed.

## Merged-source KVM regression

The normal GNU AMD64 release CLI was cross-compiled on the Mac from Runtime
`b6bb6bee` / Linux `2f9b62c`. Its SHA-256 is
`820c56342b28b8d21fe49dad848fc4098820be40542abc3b3dd60c4f0a94b5ad`.
The [build record](amd64-main-integration-20261205/cli-build.json) retains the
exact target, commands, linker flags and full commit identities. Subsequent
Runtime integration edits are confined to test bodies and this evidence record;
Linux retains the exact hardware-tested Runtime pin.

The prebuilt CLI ran on the dedicated Ubuntu AMD64 Hyper-V VM with nested KVM.
The bounded service used six guest CPUs, 3 GiB guest RAM, MemoryMax=8G, no swap,
CPUQuota=600%, TasksMax=2048, LimitNOFILE=1048576, LimitMEMLOCK=64M and a
2,400-second service watchdog. The final service completed successfully,
reporting 13.067 seconds of CPU time. Running status was checked in batches.

| Merged-source acceptance | Result |
| --- | --- |
| 16 complete original gVisor groups / 313 cases | 307 passed, six existing skips, zero failures/timeouts |
| Virtual packet stack packetdrill / 15 cases | 14 protocol passes, one separate expected negative-control failure |

The original gVisor groups are copy_file_range, exceptions, mmap, ptrace,
sigreturn, sysret, pause, select, eventfd, getdents, signalfd, sigaction, kill,
tkill, tgkill and rtsignal. Exact suite/case selection and runner hash were
checked after retrieval. The [raw archive](amd64-main-integration-20261205/kvm-evidence.tgz)
retains original XML, packet captures, stdout/stderr and plans; the
[journal](amd64-main-integration-20261205/kvm-journal.log) retains service completion.

This is targeted merged-source regression plus the branch's recorded full
gVisor acceptance, not a new 14,606-case full run. Hardware graphics/audio and
physical ARM64 execution results remain their existing scoped records. No
application deployment or device update is part of this merge.

The held Linux video edits are excluded from the merge and preserved locally.
Only the merged research/amd64-kvm branches are retired; independent checkpoints
are unaffected.
