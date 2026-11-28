# Native JIT working set and lazy heap — 2026-11-29

Base Runtime: `805a1761ddfc2cff63cf73a9216c872e06d223a4`.
Android consumer base: `10df278fc193515c7da4c1f00bb1a30b1d51c5c9`.

The ordinary dynamically linked Alpine TLS/package-manager workload exceeded
our 128-block cache. Cold compilation repeatedly displaced live translations;
lazy private heap pages also missed the existing protected CPU alias path.
Android HTTPS on the same app UID succeeded while the guest sometimes reached
TLS ClientHello too late and received EOF. An 8-second delay before replaying
the same guest ClientHello also produced EOF on a native Android socket; an
immediate replay received ServerHello. This is evidence for timing sensitivity
on that tested network path, not a universal server timeout or a TLS bug claim.

## Changes and ownership

- Bound the native working set at 32,768 slots per worker. Clock replacement
  retains recently used translations; one reserved scheduling-prefix slot keeps
  small budget variants from displacing ordinary code. High link offsets use
  a translation-time ADD/LDR encoding. Allocate Node metadata on compilation,
  rather than touching a full large Node array for idle engines.
- Share identical immutable RX memory helper fragments through worker-local
  weak metadata and Rc ownership. Publication still uses W^X, guest text stays
  unchanged, and no reference count operation runs per guest instruction.
- Hash native recovery-site registration into a bounded 1,048,576-site table,
  shared by worker-private caches. Signal recovery uses lock-free atomics;
  retirement holes do not terminate collision searches. No handler allocation
  or new service thread is introduced.
- Give reached private anonymous pages deferred physical slots. Logical zero
  reads still allocate no unpaid RAM. Materialization follows existing quota
  admission and the same OnceLock used by heap zeros. Exclusive/read-only
  ownership comes from the existing frozen-epoch proof, not another lock.
- On 4 KiB hosts, publish protected CPU aliases once per eligible lazy Frame.
  Coalesce them into sparse 1 MiB CPU windows; each Frame retains its window,
  and weak window metadata does not retain unused VA. Mapping edits occur only
  at joined boundaries. Larger host granules retain the established path.
- An unrelated deferred file mapping no longer disables private resident RAM
  aliases globally. Backed, unpaid, executable, error, userfault and guarded
  pages still decline to their original access paths.
- Within one CPU/Memory borrow, already compiled compatible memory blocks may
  reuse admitted page aliases, including intervening integer blocks. Direction
  or width changes reset the affine union, retaining the page table's separate
  read/write permissions. No alias survives a syscall, complex boundary or
  runner return. Vector entries keep their existing FP scope and ABI.

Default/interpreter builds still exclude JIT and native fixups at compile time.
The memory zero-page representation retains its original OnceLock algorithm;
no ordinary-access fence, coordinator or global byte lock is added. Upstream
musl inputs are marked `-text` so Git autocrlf cannot invalidate pinned hashes.

## Validation

Native ARM64 Linux passes **52 unit + 156 integration checks**, with three
explicit long audits ignored. Native memory passes **289 Apple / 293 Linux**
checks (three ignored each); feature-off Apple memory passes **280** (three
ignored). Scoped strict Clippy passes on both hosts.

Exact commands, source hashes and results are recorded in
[receipt.json](jit-working-set-20261129/receipt.json). Memory coverage includes
lazy read-before-write, quota failure, pin exclusion, multi-view exclusion,
fork isolation, deferred Pending file access, small adjacent VMAs and alias
retirement. JIT coverage includes cache eviction/generation safety, exact budget
prefixes, high-slot branch/SVC links, shared helper retirement and a warm loop
crossing read/write and integer blocks followed by unmap/remap on another CPU
entry. Existing differential tests retain precise retirement, faults, CPU/FP
state, permissions and zero generic fallback.

The Android consumer's existing Alpine passed four repeated certificate-checked
HTTPS downloads (2.78 / 3.00 / 2.86 / 3.69 seconds) around a forced-refresh
`apk update` (31.63 seconds; both repositories, 26,175 packages). The earlier
narrower candidate took 64.25 seconds for that update and still failed a later
HTTPS request; it was not accepted. These are observations on one 4 KiB phone,
not a KVM comparison or a guarantee for every host/network. Android's separate
network acceptance record captures the final restart check.
