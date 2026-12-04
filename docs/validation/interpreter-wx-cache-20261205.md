# Interpreter W^X decode-cache coherence — 2026-12-05

Firefox ESR 153.8.0 on the physical iPad reproduced a SIGILL in generated code.
The interpreter reported word `0x00000000` at `0x11872d11bfe0`; the corresponding
minidump contained `0xd100229f` there. Earlier dumps faulted on ordinary
`ldr w16, [x9, #8]` bytes. This was stale decoded metadata, not missing LDR support.
Raw crash files remain local and are not included in the repository.

## Defects and changes

A writable, non-executable epoch intentionally avoids per-store byte-version
updates when no code or exclusive monitor needs them. Switching an allocation
RX → RW, editing it, and returning to RX can therefore preserve its physical
identity and byte version.

- The View page identity omitted the page's mapping/protection generation.
  It now includes that generation alongside the allocation and byte revision,
  invalidating private decoded rows across W^X edits while retaining unrelated
  pages.
- Shared decoded pages used only allocation and byte revision as their key.
  Mutable, read-only allocations now arm the existing lazy byte observer and
  include its epoch in the physical key. Checked writes mark that observer;
  retired raw writer grants retain their existing version publication. The
  full-page publication check validates the same key before adoption.

No new per-store RMW, ordinary-access lock, code-byte copy, coordinator, or JIT
configuration override was introduced. Immutable/shared decoded rows and lazy
second-worker publication remain enabled.

## Regression and verification

`writable_epoch_cannot_reuse_a_readonly_publication_after_code_changes` constructs
an actual second-worker publication containing an unfilled zero word, fills that
word in a later RW epoch, then executes it as RX. Before the fix it reproduced
SIGILL on the old zero word even though memory held SVC. The fixed test verifies
a changed physical publication token and successful SVC execution.

`worker_cache_tracks_wx_edits_even_without_a_shared_publication` independently
checks the private worker cache across the same protection cycle: MOV x0,1 must
be replaced by MOV x0,9.

Apple ARM64: interpreter 109 unit + 6 integration tests passed; memory 372 unit
+ 7 integration tests passed, with 3 existing ignored tests. Linux ARM64:
interpreter 109 + 6 and memory 376 + 7 passed, with 3 existing ignored tests.
All-feature/all-target strict Clippy passed on both hosts. The iOS device release
Rust archive built successfully with source-checked native graphics inputs.

Physical app-level acceptance is recorded by the embedding product; it uses the
existing Debian installation and Firefox profile without deleting browser data.
