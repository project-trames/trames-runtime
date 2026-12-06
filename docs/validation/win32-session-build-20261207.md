# Native Win32 Session build — 2026-12-07

The complete `trames-session --features guest-amd64` dependency graph now checks
on the physical Windows x64 host. This includes the original ELF loader, Linux
syscalls, kernel, VFS, network, graphics protocols, and acceleration libraries.
No independent Windows Linux kernel or replacement syscall dispatcher was added.
The WHPX Cpu/Engine attachment and real ELF execution remain the next gate.

## Native build adaptations

- Configurable `TRAMES_PYTHON`; Windows defaults to `python`, Unix to `python3`.
  Original checked mallocng/gdtoa generators and pinned upstream sources remain.
- Clang explicitly targets Windows MSVC/COFF. ELF PIC and separate libm linkage
  remain Unix-only. Original target CFLAGS and compiler/archive overrides apply.
- The private gdtoa allocation header retains Win64 malloc's 16-byte alignment
  without relying on missing MSVC C `max_align_t`; the Unix header is unchanged.
- Native parser ambient errno uses UCRT `_errno` on Windows, preserving the
  caller's original thread-local errno and FP state. The Rust test uses each
  platform's actual errno entry, including Bionic's existing `__errno` entry.

## Validation

- Real Windows 11 x64: full Session check with guest-amd64 passed (final check
  26.59 s). This is a compilation gate, not a WHPX ELF execution acceptance.
- Windows native library: **10 passed** (0.04 s), including integer limits,
  decimal/hex/special float cursors, host FP/errno restoration, concurrent gdtoa
  cache ownership, transport layout, strings, overlap, and bounds/canaries.
- Apple native library: **10 passed** (0.06 s); all-targets clippy with warnings
  denied passed.
- Linux x86_64/musl native library checked with a temporary upstream musl 1.2.5
  headers-only sysroot; no system toolchain or target implementation changed.

Windows tools: existing VS 2022 MSVC/Windows SDK, existing Android NDK 29 clang,
Rust nightly-2026-10-16; project-local portable Python 3.13.11 and Strawberry Perl
5.40.5.1. Perl archive SHA256 was checked against official release metadata
`6619fe7eeef921ccddb4aac3972fb602a0c690a3074205b863ade998d7bc79a6`.
The SDK INCLUDE paths are passed as quoted CFLAGS with CC_SHELL_ESCAPED_FLAGS=1;
VS libraries/tools remain selected through the ordinary developer environment.

Existing smoltcp warnings and two unused display-parameter warnings in the
unimplemented Windows Vulkan surface path remain outside this build adaptation.
