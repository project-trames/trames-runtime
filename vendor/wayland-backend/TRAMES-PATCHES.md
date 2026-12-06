# Trames Apple platform patch

Original crate: wayland-backend 0.3.17, MIT.
Upstream revision: 72f7fe0d9e99cb720ed57ade0c3077aec533b6ab.
All original source and license files are retained.

The Rust backend already implements kqueue and Darwin socket flags for macOS.
Three source files extend those existing conditions to target_vendor=apple,
covering iOS device/simulator with the same public Unix APIs. No protocol or
wire encoding is changed. Guest credentials are supplied separately by Trames;
the upstream non-Linux fallback credentials are not used as guest identity.

## Native Win32 Rust transport (2026-12-07)

The Rust backend uses the portable fd/protocol-stream types reexported by trames-platform. Unix aliases retain the original std types and existing epoll/kqueue paths. Windows uses retained in-process byte channels with Win32 readiness events, preserving original ancillary owners and their byte positions. It has no host libwayland dependency and does not claim external Windows SCM_RIGHTS support.

Windows server embeddings retain actual live client sources through `poll_sources()` and register them in their original wait queue. IOCP is not represented as a Unix-style nestable descriptor. The deciding nonblocking dispatch pass respects disabled/suspended clients; reenable resumes buffered messages and original FD ownership. X11 control traffic uses an x11rb Stream adapter on the existing XWM thread.

Paired vendored crates are wayland-server 0.31.14, wayland-scanner 0.31.11 and wayland-sys 0.31.11 (original MIT licenses retained). Generated Rust code refers to wayland_backend::fd instead of Unix-only std paths; the independent C ABI union still uses C int. Unix listening-socket/C-client integration remains Unix-specific. Native Windows protocol coverage lives in trames-wayland and trames-platform.
