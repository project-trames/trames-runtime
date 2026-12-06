# Native Windows distro registry and storage — 2026-12-07

The shared cold distro layer now builds on Win32. Production Linux memory,
files, credentials and archive content remain original Runtime/VFS resources.
This adds the native storage foundation for the Windows manager; it does not
complete environment startup, interactive stdio or WinUI window presentation.

## Native resources

- Registry directories get a real protected inheritable Windows DACL at
  creation: current process user, SYSTEM and Administrators. Existing directories
  must be original real directories owned by that user or Administrators before
  applying the same private DACL. An already-identical protected ACL is reused
  without recursively rewriting existing store descendants. The native directory handle excludes rename
  during verification; leaf reparse points and ordinary files are rejected.
- Metadata/owner/lifecycle locks use retained native files and std File locks.
  Native no-follow opens reject substituted reparse targets. Metadata publication
  retains fsync/FlushFileBuffers and real directory write barriers; copied native
  files use writable flush handles where Windows requires them.
- Control/network endpoints use per-user temporary paths and actual AF_UNIX
  identities. Existing Apple/Linux socket paths remain unchanged.
- UUIDs and guest machine IDs use the real native Windows entropy provider.
  Unix continues reading its original /dev/urandom source.
- Directory rootfs snapshots retain native volume/file IDs and hard-link counts;
  archive imports remain checked guest-VFS operations and never extract on host.
  Private native temp files have an explicit protected DACL at CREATE_NEW,
  retained duplicate handles and native delete-on-close; the bounded snapshot/
  decompression flow is unchanged. Generated Windows backup/store paths become POSIX archive names once;
  untrusted archive names still use the strict original allowlist.

## Acceptance

- Physical Windows 11 amd64: **58 distro tests accounted for as passing**.
  The first run passed 53; three machine-ID tests exposed remaining Unix random
  file opens and one grant test used a Unix-only host path. The fixed native
  entropy/grant cases passed, plus a new complete private-store roundtrip.
  Passing unaffected cases were reused.
- The new roundtrip creates a disk-backed environment, persists a 131089-byte
  file and machine ID, backs up/restores and clones the private store, checks
  fresh environment/machine identities, changes the restored/copied file and
  reopens the original to prove independent data and identity. Existing backup
  destinations are rejected without changing their bytes.
- Windows platform private-directory/temp-file tests: **3 passed**, checking real native
  ACL protection/inheritance, ordinary-file rejection, and a real NTFS junction
  rejected before modifying its target ACL, plus exclusive private-file creation
  and cleanup after the last duplicate handle closes.
- Apple host: original **59 distro tests passed**, the new disk roundtrip passed,
  and affected machine-ID/grant tests passed after the entropy helper moved.
- Linux amd64 musl: distro all-targets check passed using the actual cross C
  target and musl headers. Apple iOS target build also passed.
- Selected distro all-targets clippy with warnings denied passed on Apple and
  Windows. Windows platform all-targets clippy also passed.

The two existing SDK tests using Unix hostfs mounts are now explicitly Unix-only,
matching the existing hostfs backend gate. Portable private-VFS SDK installer
checks still run on Windows. This does not claim native Windows shared-folder
mount support or a completed graphical environment lifecycle.
