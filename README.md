<p align="center">
  <img src="https://raw.githubusercontent.com/project-trames/.github/main/assets/trames-icon.png" alt="Trames icon" width="108">
</p>

<h1 align="center">Trames Runtime</h1>

<p align="center">
  <strong>A shared pure-Rust userspace Linux kernel and execution foundation for Project Trames.</strong>
</p>

<p align="center">
  Linux syscalls, virtual memory, process/thread lifecycle, VFS, userspace networking, Wayland/Vulkan/media services,<br>
  plus shared <code>aarch64</code> interpreter/JIT and <code>amd64</code> monitor contracts—shared across Apple, Linux, Windows, and Android hosts.
</p>

<p align="center">
  <a href="https://github.com/project-trames/trames-runtime/actions/workflows/runtime.yml"><img src="https://github.com/project-trames/trames-runtime/actions/workflows/runtime.yml/badge.svg?branch=main" alt="Runtime CI"></a>
  <a href="https://github.com/project-trames/trames-runtime/actions/workflows/acceptance.yml"><img src="https://github.com/project-trames/trames-runtime/actions/workflows/acceptance.yml/badge.svg?branch=main" alt="Acceptance CI"></a>
  <a href="rust-toolchain.toml"><img src="https://img.shields.io/badge/Rust-nightly-b65437?style=flat-square&amp;logo=rust&amp;logoColor=white" alt="Rust nightly"></a>
  <a href="LICENSE"><img src="https://img.shields.io/badge/license-GPL--3.0--or--later-7c5269?style=flat-square" alt="GPL-3.0-or-later"></a>
</p>

<p align="center">
  <a href="#features">Features</a> ·
  <a href="#architecture">Architecture</a> ·
  <a href="#workspace-crates">Crates</a> ·
  <a href="#building-and-testing">Building</a> ·
  <a href="#documentation">Docs</a> ·
  <a href="CONTRIBUTING.md">Contributing</a>
</p>

---

## Features

`trames-runtime` implements userspace Linux OS semantics for unmodified `aarch64` and `amd64` Linux binaries across Apple, Linux, Windows, and Android hosts:

- **Process & Concurrency**: Task/thread lifecycle, POSIX signals, `clone`/`fork`/`exec`/`wait`, `futex`/`futex2`, cgroups, namespaces, seccomp, `ptrace`, software `perf` events, and PTY/job control.
- **Virtual Memory & Reclamation**: ELF64 loading, 48-bit guest address spaces, region memory access, `mmap`/`mprotect`, copy-on-write, sparse `PROT_NONE` reservations, hardware page-table synchronization, and memory reclamation.
- **VFS & Storage**: Persistent private disk storage, `hostfs` directory passthrough, atomic manifests, `tmpfs`, `overlayfs`, FUSE, `io_uring`, `epoll`, `inotify`, and `/proc`/`/sys`/`/dev` emulation.
- **Userspace Networking**: Isolated packet fabric ([trames-tcpip](vendor/trames-tcpip)), virtual interfaces, NAT/netfilter, DNS, and nonblocking host TCP/UDP/ICMP egress.
- **Pluggable Execution Backends**: Clean `trames-engine` / `trames-execution` / `trames-x86_64` contracts decoupling OS semantics from instruction execution, alongside the shared non-JIT `aarch64` interpreter (`trames-interpreter`) and opt-in `aarch64` JIT (`trames-jit-v2`, never linked on iPadOS).
- **Graphics & Media**: Wayland compositor services, Vulkan ICD/bridge contracts, VA-API video, and host-agnostic audio pipelines.

---

## Architecture

Trames separates **Linux OS semantics**, **instruction execution**, and **host presentation** so compatibility and performance improvements in `trames-runtime` immediately benefit every product:

```text
┌─────────────────────────────────────────────────────────────────────────┐
│               Unmodified aarch64 & amd64 Linux Binaries                 │
└────────────────────────────────────┬────────────────────────────────────┘
                                     │ Syscalls / Faults / Signals
┌────────────────────────────────────┴────────────────────────────────────┐
│                             trames-runtime                              │
│   ┌───────────────┐  ┌───────────────┐  ┌───────────────┐               │
│   │ VFS & Storage │  │ Tasks / Futex │  │ Memory / ELF  │               │
│   └───────────────┘  └───────────────┘  └───────────────┘               │
│   ┌───────────────┐  ┌───────────────┐  ┌───────────────┐               │
│   │ Userspace Net │  │ Wayland / GPU │  │ Native Accel  │               │
│   └───────────────┘  └───────────────┘  └───────────────┘               │
└────────────────────────────────────┬────────────────────────────────────┘
                                     │ Execution Engine Contract
┌────────────────────────────────────┴────────────────────────────────────┐
│                      Pluggable Execution Backends                       │
│ ┌─────────────────┐ ┌──────────────┐ ┌──────────────┐ ┌──────────────┐ │
│ │ Interpreter /   │ │ Apple HVF    │ │ Linux KVM    │ │ Windows WHPX │ │
│ │ JIT (aarch64)   │ │ (aarch64)    │ │ (arm64/amd64)│ │ (amd64)      │ │
│ └─────────────────┘ └──────────────┘ └──────────────┘ └──────────────┘ │
└─────────────────────────────────────────────────────────────────────────┘
```

### Consuming Products

- [**trames-mac**](https://github.com/project-trames/trames-mac): Links `trames-runtime` with macOS `Hypervisor.framework` (HVF) on Apple Silicon (`aarch64`).
- [**trames-windows**](https://github.com/project-trames/trames-windows): Links `trames-runtime` with Windows Hypervisor Platform (WHPX) for native `amd64` execution, WinUI 3, and Vulkan.
- [**trames-linux**](https://github.com/project-trames/trames-linux): Links `trames-runtime` with Linux KVM (`aarch64` & `amd64`) for desktop workspaces, CLI environments, and Vulkan compute.
- [**trames-ipad**](https://github.com/project-trames/trames-ipad): Links `trames-runtime` with `trames-interpreter` (no JIT) for App Store sandbox compliance on iPadOS.
- [**trames-android**](https://github.com/project-trames/trames-android): Links `trames-runtime` with `trames-jit-v2` (and interpreter fallback) for non-root Android workspaces.
- [**trames-run**](https://github.com/project-trames/trames-run): Standard OCI Runtime (`runsc` alternative) for Docker, Podman, containerd, and Kubernetes built on `trames-runtime` + KVM.

---

## Workspace Crates

| Subsystem | Crates | Responsibility |
| :--- | :--- | :--- |
| **Kernel Core** | `trames-kernel`, `trames-session`, `trames-linux` | Syscall dispatch, process/thread scheduler, signals, futexes, and Linux ABI definitions (`aarch64` & `amd64`). |
| **Execution & Engines** | `trames-engine`, `trames-execution`, `trames-x86_64`, `trames-interpreter`, `trames-jit-v2`, `trames-host-compute` | Engine contracts, shared `amd64` monitor/paging/vDSO support, non-JIT `aarch64` interpreter, opt-in `aarch64` JIT, and static host compute helpers. |
| **Memory & Binaries** | `trames-memory`, `trames-elf` | Guest address spaces, region memory, hardware storage hooks, reclamation, and ELF64 loader. |
| **VFS & Networking** | `trames-vfs`, `trames-net` | Virtual filesystem, persistent stores, `hostfs`, mounts, FUSE, and userspace packet networking ([trames-tcpip](vendor/trames-tcpip)). |
| **Graphics & Media** | `trames-graphics`, `trames-wayland`, `trames-vulkan`, `trames-video`, `trames-audio` | Display surfaces, Wayland compositor services, Vulkan bridging, and audio/video pipelines. |
| **Acceleration** | `trames-accel`, `trames-native` | NativeCall dispatch, direct guest-memory fast paths, and native allocator/stdlib adapters. |
| **Host & Platform** | `trames-platform`, `trames-host`, `trames-distro`, `trames-bridge`, `trames-control`, `trames-shared` | OS-agnostic host/platform abstractions (Apple, Linux, Windows), rootfs bootstrap, control/IPC channels, and shared types. |

---

## Building and Testing

### Prerequisites
- Rust nightly toolchain (pinned in [`rust-toolchain.toml`](rust-toolchain.toml)) with `rustfmt` and `clippy`
- Python 3 and a C compiler (`clang` or `gcc`)
- **Linux**: `libasound2-dev` for audio subsystem tests
- **macOS**: Xcode Command Line Tools
- **Windows**: Visual Studio C++ x64 build tools and Windows SDK

### Quick Verification

```sh
# Build guest interop helper (aarch64-unknown-linux-musl)
python3 scripts/build-guest-cli.py

# Verify execution boundaries
python3 scripts/check-execution-boundaries.py

# Format, lint, and test
cargo fmt --all --check
cargo clippy --workspace --all-targets --all-features --locked -- -D warnings
cargo test --workspace --all-features --locked
```

---

## Documentation

| Domain | Architecture & Validation |
| :--- | :--- |
| **Kernel roadmap** | [Current common kernel plan (中文)](docs/roadmap/common-kernel-native-execution-20261220.md) · [Hosted and Guest migration history (中文)](docs/roadmap/trames-kernel-tramix-20261213.md) |
| **Execution & Coordination** | [Execution Backends](docs/architecture/execution-backends.md) · [Coordination Boundaries](docs/architecture/coordination-boundaries.md) |
| **Tasks & Boot** | [Task State Machine](docs/architecture/task-state.md) · [Environment Boot](docs/architecture/environment-boot.md) |
| **Memory & Acceleration** | [Region Memory Model](docs/architecture/region-memory.md) · [Native Allocator](docs/architecture/native-allocator.md) |
| **Storage & Resources** | [Native Resources](docs/architecture/native-resources.md) · [Private Storage Sync](docs/architecture/private-storage-sync.md) |
| **Networking & Media** | [Packet Networking](docs/architecture/packet-networking.md) · [Display Lifecycle](docs/architecture/display-lifecycle.md) · [Audio](docs/architecture/audio.md) |
| **Browser demo** | [Wasm engine](crates/trames-web/README.md) · [Trames Web SDK and browser demos](https://github.com/project-trames/trames-web) |
| **Validation** | [Acceptance Framework](docs/architecture/acceptance.md) · [Validation Records](docs/validation/) |

---

## Contributing & Security

- **Contributing**: See [`CONTRIBUTING.md`](CONTRIBUTING.md) and [`AGENTS.md`](AGENTS.md). Public issues and PRs are normally analyzed with AI tools—do not post secrets or personal data.
- **AI Agent Consent**: AI agents interacting with this repository are requested to follow [`AGENT-CONSENT.md`](AGENT-CONSENT.md) (ARCP).
- **Security**: Report vulnerabilities privately per [`SECURITY.md`](SECURITY.md).

---

## License

Trames Runtime is licensed under the **GNU General Public License v3.0 or later** ([`LICENSE`](LICENSE)).
Third-party dependency notices and provenance are recorded in [`THIRD_PARTY_NOTICES.txt`](THIRD_PARTY_NOTICES.txt) and [`SOURCE.json`](SOURCE.json).

---

<p align="center">
  Part of <a href="https://github.com/project-trames">Project Trames</a> · A portable userspace Linux runtime with pluggable execution engines.
</p>
