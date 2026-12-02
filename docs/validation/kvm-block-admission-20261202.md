# Canonical anonymous block admission — 2026-12-02

`parallel::View::hardware_block_range` exposes an already admitted native range
without allocating, touching bytes, or creating page descriptors. The complete
2 MiB span must remain one private RW anonymous VMA with the same canonical
hardware allocation. Bounded RSS, active cgroup accounting and userfault policy
keep the existing individual-page path.

Each range records the account's COW generation at admission. A later fork can
withdraw block eligibility; a fork predating a newly allocated range does not
permanently disqualify it. Partial protection/unmap also withdraws eligibility.
The query retains an owner only for its caller; a backend's inactive translation
cache must keep weak owners. Backend mappings must be revalidated at Runtime's
mapping/COW generation boundary and invalidated before reentry. This optional
query changes no interpreter, syscall, native byte-access or guest race semantics.

The Linux consumer must admit a fresh range before `View::check`, since the latter
can materialize a separate canonical page and thereby exclude range admission.
Block translation still uses the existing hardware/host byte gate. A host borrow
of one 4 KiB subpage does not gain a new whole-range lock.

Scoped validation used the existing Apple and Linux build caches:

- Apple `trames-memory --lib`: 333 passed, 3 ignored.
- ARM64 Linux `trames-memory --lib`: 336 passed, 3 ignored.
- Real ARM64 Linux KVM, 4 KiB host pages, both SMCCC and MMIO: 36 library tests
  passed per transport. Coverage includes an already-forked address space, real
  CPU writes to a far page with no wrapper, untouched residency, subsequent fork
  isolation, partial permission revocation and neighboring page host borrowing.
- Linux consumer core-memory matrix: 77/77, including native references and both
  transports at one, two and four workers. This is core-memory qualification,
  not a GPU/audio/video or whole-product release claim.
- KVM consumer Clippy with warnings denied passed; the Apple host's KVM crate
  cfg build passed. Unsupported hosts still cannot report a hardware pass.

Raw commands, source and binary fingerprints, attempt logs and remaining original
application failures are recorded by the paired product validation:
`trames-ipad/docs/validation/kvm-followup-20261202.md`.
