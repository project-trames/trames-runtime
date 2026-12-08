# Windows Zink prerequisites · 2026-12-08

Validated on the existing Windows amd64 dev installation at 192.168.2.2 with an
NVIDIA GeForce RTX 4070 SUPER. Stable and its data remain separate and unchanged.

The optional Mesa EGL/Gallium pair now uses the selected guest ELF architecture,
with libc selected from the existing guest loader and bundle layout. Cold startup
installs the pair under `/usr/local/lib/trames/graphics`; the product adds that
path only when Vulkan is enabled. Distro-owned graphics libraries are preserved.
The existing SDK reader accepts the larger bounded Gallium asset when reusing an
installed pair, rejects incomplete pairs, and preserves identical library inodes.

Windows ordinary buffers no longer receive an implicit HOST_ALLOCATION_EXT
creation contract. The original NVIDIA driver reports memoryTypeBits=0x1f for
an ordinary 1 MiB buffer, and 0xf with the external-host flag: the latter excludes
type 4, the CPU-visible device-local BAR heap. This narrowed the guest's native
choices and led Mesa to allocate a nonmappable type before vkMapMemory. The
mapping rejection was correct; preserving original buffer requirements fixes
the cause. Windows retains the driver's allocation and directly shares its
coherent mapped storage through the existing Allocation/guest memory path.
Other platforms keep their existing dedicated external-host optimization.

Validation:

- The new real-driver regression fails before the fix (15 versus 31), then passes
  for transfer-only and general buffer usage. BAR type 4 maps successfully,
  direct=true, and guest writes are visible in the retained native mapping.
- Independent original Vulkan clients agree on memory types from core1, core2
  and memory-budget queries. All HOST_VISIBLE types (2, 3 and 4) map successfully.
- Distro SDK tests: Apple AArch64 9, Apple amd64-ABI 9, Windows amd64 8 passed.
- Vulkan unit tests: Apple 83 passed/36 ignored; Windows 83 passed/22 ignored.
  The native BAR regression runs separately rather than counting as an ignored
  result. Apple affected-package Clippy and Linux amd64-musl checks passed.
- The paired amd64 Mesa build reuses the original shared Mesa 25.1.9 patches;
  its compiler, SDK package hashes, sources and library hashes are recorded by
  the Windows product builder. Firefox's original EGL probe identifies Zink on
  the real RTX. Product-level WebGL/window acceptance is recorded in the Windows
  repository; no graphics preference, software Vulkan device or GL version
  override is introduced by these Runtime changes.

Full CPU, gVisor and unrelated Vulkan CTS checks were not repeated for this
cold-SDK and Windows buffer-creation change. No video decoding claim is made.
