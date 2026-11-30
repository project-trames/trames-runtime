# Byte-proved unchanged upload fragments

5.5B adds a long-fragment equality check to the existing word upload backend.
The original synchronize_chunk first reads at most4KiB into an owned stack buffer;
no unleased guest slice or pointer crosses that read. If its bounded CPU bytes
match the owned shadow baseline, original byte-ownership rules require no native
write. Return0 before the per64-bit merge. GPU-owned native bytes may differ and
must remain untouched. Changed inputs keep the original per-byte mask/word merge;
download never uses CPU equality to skip GPU observation. Short fragments below
128B retain the old word path.

This works with original Memory/View checked staging, including shared mutable
RAM, without a new page-pointer cache, write counter, ordinary fence, lock,
coordinator or service. It allocates no production buffer: the4KiB stack staging
and baseline already existed. Existing word-backend rollback disables it too.
The added threshold branch/call can lose for sparse/dense updates. A late first
dirty byte can require an equality scan and then the old merge scan; current
sparse benchmark changes bytes from offset0 and does not bound sparse-tail cost.
That extra-read tradeoff is recorded, not presented as a universal speedup.

**This is not O(1) per-page dirty-token skip.** All staged bytes are still read
and counted scanned. Existing serial clean tokens can still skip earlier; shared
Views still decline data_page_identity. Memory returns a global write revision;
ordinary stack/package writes invalidate it. Existing dirty/version markers are
not complete writer tokens: cached native write rows can retain a grant across
another worker's synchronization, with dirty publication amortized at admission/
retirement. Clearing a sticky bit mid-grant would miss a later store. Hardware,
backing, monitor, charge, opaque callback and raw-export lifetimes also need an
explicit complete-writer observation contract. No new ordinary store counter or
whole-worker pause is added to manufacture such a contract.

A future O(1) protocol needs cold writer-grant admission/retirement and separately
owned observer state, preserving original dirty-commit accounting. Existing
fields cannot simply be reinterpreted/reset without proving every writer and
concurrent admission. Until that work exists, exact byte comparison is the safe
partial acceleration. No zero-scanned-byte claim is implied.

Tests retain the original byte-reference oracle across heads/tails/alignment,
partial failures and GPU/CPU ownership. New clean128B/4KiB cases preserve different
GPU bytes, then merge changed CPU endpoints. Actual driver partial4093B mapping
with a mutable shared View, unrelated stack edit, GPU byte128 and CPU byte129
verifies upload/readback ownership. Manual frozen benchmarks cover original
clean/sparse/dense kernel and actual synchronize_chunk for4MiB serial/one/four
workers; disjoint owned native storage there is a stand-in, not GPU queue timing.
