# Native loaded-image lookup on Win32 — 2026-12-07

The first fully linked WHPX `Runtime<Cpu>` exposed an unconditional Unix
`dladdr` reference in the native stream projection provider. The Windows path
now asks the native loader for the module containing an original host code
address (`GetModuleHandleExW(FROM_ADDRESS)`), retains it during
`K32GetModuleInformation`, and returns its actual loaded image span. It rejects
null, unrelated allocation and foreign addresses without dereferencing them.
The pre-existing Mach-O/ELF implementation is target-gated and unchanged.

## Validation

- Physical Windows 11 amd64: `trames-accel --features guest-amd64 --lib`,
  **43 tests passed**, including native loader containment/invalid pointers.
- Apple arm64: same library/features, **45 tests passed**. Selected crate clippy
  (`--no-deps --all-targets -- -D warnings`) passed; the narrow feature graph
  still reports three existing dead-code warnings from trames-memory.
- Linux amd64 musl: the changed image module builds as Rust metadata with
  warnings denied. This isolated loader-module check needs no foreign C link;
  it is not a claim of a complete cross-linked Linux codec executable.
- Windows: fully linked original Runtime ELF over WHPX, both 1 and 4 CPU slots,
  passed along with 15 other WHPX CPU/resource tests.

The original SDK `emmintrin.h` had also shadowed Clang's intrinsic headers when
SDK directories were forced ahead of the resource directory; zstd then linked
calls to intrinsic spellings instead of instructions. The Windows product build
script now uses quoted `-idirafter` SDK paths. Final native links resolve zstd
SIMD symbols correctly. The vendored OpenSSL static archive retains existing
missing-debug-PDB warnings, without unresolved symbols.

This change identifies already-loaded native code only. It does not authorize
loading guest PE files or reinterpret Windows LLP64 private codec layouts as
Linux LP64. Existing amd64 native-stream admission remains unchanged.
