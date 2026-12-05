# Linked disk temporary file identity — 2026-12-05

Android tombstoned uses O_TMPFILE and later linkat(AT_EMPTY_PATH). The disk
allocator already reserves an inode for its object. open_tmpfile allocated a
second inode for the guest node, so publication encoded an object name which
never existed. The live FD remained usable, but reopening the store failed
with ENOENT. The existing anonymous object contained the complete bytes under
the immediately preceding inode identity.

Reuse FileData's existing disk inode when creating the anonymous node, matching
ordinary file creation. RAM-backed nodes retain their original allocation path.
No new locks, workers or synchronization are introduced.

The regression publishes bytes from an anonymous disk FD, closes/syncs, then
reopens the store and reads the published pathname. Before the fix, reopening
fails with ENOENT; after the fix, the original bytes survive.

Validation: Apple all-feature VFS tests: 1332 passed, 2 ignored. All-target,
all-feature Apple Clippy with -D warnings passed. Linux ARM64 musl compilation
is checked separately with the existing clang/musl headers and NDK llvm-ar.
Raw scoped evidence is retained locally in trames/target/mac-waydroid-20261205.

The initial sandbox-only VFS test invocation could not use native sockets and
clock notifications; the complete host-permission rerun passed. Unrelated
Runtime work in progress was excluded using a clean source snapshot with only
this patch and regression test.
