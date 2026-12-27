# Trames WebAssembly engine

This crate runs AArch64 Linux userspace in a single Wasm instance using the
Trames interpreter. The [Trames Web host](https://github.com/project-trames/trames-web)
owns the JS SDK, Web Worker, IndexedDB storage, image downloads, terminal,
packaging and end-to-end tests. The previous `web/build.py` is now
`build.py` in that repository.

The engine has a separate Cargo workspace to keep its build-std dependencies
and release profile out of native targets. From the Runtime repository run

```sh
rustup component add rust-src
cargo build --manifest-path crates/trames-web/Cargo.toml --locked --release \
  --target-dir target/web --target wasm32-unknown-unknown -Zbuild-std=std,panic_abort
```

Output is `target/web/wasm32-unknown-unknown/release/trames_web.wasm`.

## Worker contract

The host imports `env.monotonic_ms`, `env.wall_ms`, `env.random_fill` and
`env.home_file`. Each Worker owns one session. Call `reserve(n)`, copy the
static BusyBox ELF or uncompressed Alpine tar to that pointer, then call
`start(n, cols, rows)`. Restore the optional home snapshot before pumping.
Refresh JS views after calls which may grow memory.

`pump()` returns 0 for more work, a positive delay in milliseconds for the
next timer, -1 when parked on input or -2 after exit. Read and copy
`output_len()` bytes at `output_ptr()` before `drain()`. Write up to 64 KiB
at `input_ptr()` before `send(n)`. The host must yield between slices,
provide output backpressure and wake parked sessions on input.
