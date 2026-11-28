# JIT block dispatch and memory hot paths — 2026-11-29

Runtime base `95851b771c241797f4c4ed591fe342631251a9a0`. The changed source hashes,
final Linux/Apple results and negative control are frozen in the
[receipt](jit-hotpath-20261129/receipt.json). Android delivery and physical-device
measurements are recorded in trames-android's
`docs/validation/android-jit-hotpath-20261129.md`.

## Changes

- The memory runner reuses the existing generation-checked successor handle of
  the block that actually returned. A native scalar entry may follow other
  scalar links before returning, so its entry handle is not the source owner.
  Hits avoid canonical B-tree key lookup; misses retain the original full key,
  mode, checked epoch, budget and frame compatibility rules. Changing metadata
  successor clears stale scalar raw jumps/tails. This does not publish new
  native edges or modify guest executable bytes.
- A linked entry can retire a nonempty prefix then return `NO_SLOT` because the
  next full block exceeds its remaining budget. The runner now respects that
  existing ABI return and leaves exact-prefix execution to the outer path.
  The first unpublished candidate missed this case and aborted on the phone.
  The new regression reproduces its index-32768 panic without the ABI guard,
  then verifies budget 6 retires 5 instructions and the remaining budget 1
  retires exactly one instruction at the expected PC.
- `CgroupMemoryTarget::active()` borrows its existing binding instead of
  retaining Arc owners via `resolve()`. Live migration still consults the
  current target lock; accepted/frozen allocation contexts still retain and
  charge their original owner. No policy is cached across a mutable context.
- Both the 256-entry shared translation cache and 64-entry native operand page
  cache fold the next VPN bits into the set index. This avoids systematic
  1 MiB-separated buffer collisions without growing either cache. Native code
  uses one extra EOR before UBFX; full page tags, separate read/write rights,
  invalidation and loan lifetime stay authoritative. No branch, permission
  policy, ordinary-memory fence or coordinator is added.

Native emitters remain behind the existing `native-aarch64` feature/target
configuration. Shared memory changes build on Apple and Linux; interpreter/iPad
feature graphs still exclude JIT and executable allocation.

## Regression evidence

| Check | Result |
| --- | --- |
| AArch64 Linux JIT native unit tests | 53 passed, 3 ignored |
| AArch64 Linux JIT differential programs | 157 passed |
| AArch64 Linux memory, native-code | 294 passed, 3 ignored; 6 integration tests passed |
| Apple memory, native-code | 290 passed, 3 ignored; 6 integration tests passed |
| Apple memory, default features | 281 passed, 3 ignored; 6 integration tests passed |
| Strict Clippy | Linux JIT/memory and Apple memory passed |
| Formatting and Android compile-time feature isolation | Passed in paired Android receipt |

The successor test preserves a pre-existing native scalar edge, follows the
actual returning owner, covers the partial-budget sentinel, and evicts/reuses a
successor slot to reject its stale generation. A warm 1,000-iteration loop needs
at most three additional ordered-index lookups. The 1 MiB-separated two-buffer
program retires 5,001 instructions with zero interpreter fallback and at least
1,998 of 2,000 accesses using hardware page loans. The old shared-TLB collision
fixture was moved to a pair that still collides with the new index; stale-byte,
permission and COW coverage was retained. Cgroup tests cover live rebinding,
root capture and frozen accepted-work ownership.

Reproduction on AArch64 Linux:

```sh
cargo test --locked -p trames-jit --features native-aarch64 --lib --test differential
cargo test --locked -p trames-memory --features native-code
cargo clippy --locked -p trames-jit --features native-aarch64 --all-targets -- -D warnings
cargo clippy --locked -p trames-memory --features native-code --all-targets -- -D warnings
```

On Apple, run memory tests with and without `--features native-code`, plus
native-code strict Clippy. Reuse unchanged passing results after documentation
and receipt edits.

## Physical-device implications

Same-device Debian gzip median was 2.744 s before and 2.581 s after, from only
three samples per build (5.94% lower elapsed time). Geekbench File Compression
user-CPU samples show the memory runner dropping from 26–28% to 13–14% self
share. These are exploratory observations, not a completed Geekbench score or
an overall twofold speedup. Remaining TLS capability queries and sparse frame
lookups still require profiling; the changes do not eliminate all memory slow
paths. Full commands, samples, artifacts and limitations belong to the paired
Android receipt.
