# Trames Web Shell

Run an interactive AArch64 Linux shell locally in a browser. Each HTML file
contains the interpreter, terminal and guest image. A static server can serve the
page. It never receives commands or guest files.

- `Alpine.html` uses the same AArch64 Alpine minirootfs pin as
  [trames-distro](../crates/trames-distro/src/lib.rs). The original musl
  loader starts the image's BusyBox ash and loads shared libraries for apk.
- `Trames.html` embeds Alpine's static BusyBox and a small starter filesystem.

## Build and try it

From the Runtime repository, use its pinned Rust nightly with rust-src, Python
3.10+, curl and Node.js 22+ for the smoke tests. The web crate has a separate
Cargo workspace to isolate the Wasm release profile and build-std dependencies.

```sh
rustup component add rust-src
python3 web/build.py
node web/tests/shell.mjs
mkdir -p target/web/preview
cp target/web/Trames.html target/web/Alpine.html target/web/preview/
python3 -m http.server 41873 --bind 127.0.0.1 --directory target/web/preview
```

Open [Alpine](http://127.0.0.1:41873/Alpine.html) or
[BusyBox](http://127.0.0.1:41873/Trames.html). A recent browser with WebAssembly,
Web Workers and gzip DecompressionStream support is required for Alpine.
The HTML can also be opened directly where local-file policies permit this.
Use a stable HTTP origin for browser storage.

The first build downloads pinned images and terminal assets and checks their
SHA-256 digests. The cache is under `target/web/downloads`. Once the assets
and Cargo dependencies are present, rebuild with `python3 web/build.py --offline`.
Pass `--target-dir PATH` to the builder and the same path as the smoke test's
first argument for a custom output directory.

Try these commands in the Alpine terminal.

```sh
cat /etc/os-release
uname -m
ldd /sbin/apk
apk --version
apk --no-network --repositories-file /dev/null info
ps
free
df -h
./demo.sh
top -d 1
```

In either shell, press **q** to leave `top`. Press **H** to show threads
(one per process here), **S** for memory details or **1** for the single
virtual CPU. Use `top -b -n 1` for a snapshot. To see a process appear
and disappear, run `sleep 10 & top -d 1`.

CPU usage measures time spent running guest tasks in the Worker, including
syscall handling. Idle time includes waits between slices. The load averages
use Trames' Linux load accounting for runnable guest tasks. Memory figures
cover guest mappings and resident frames, including shared executable pages.
These counters describe this shell session only.

## Session and storage

The status bar opens the boot timeline. Each timestamp is elapsed time from
the start of the Worker boot routine, excluding loading and parsing the HTML.
The terminal keeps a short summary visible after startup.

By default, resetting or reloading discards the session. To exercise storage,
choose **临时存储 → 开启保存** and run the following commands.

```sh
mkdir -p ~/notes
echo hello > ~/notes/day1
echo scratch > /tmp/day1
```

Wait for **主目录已保存**, reload and check `cat ~/notes/day1` and
`test ! -e /tmp/day1 && echo fresh`. Only children of `/home/demo` persist,
including dotfiles, shell history, directory entries, file modes, timestamps
and symlinks. Files outside that tree and running processes are temporary.
Each flavor uses its own IndexedDB database within the current origin.
**主目录已保存 → 删除副本** removes the saved copy and disables further
writes. It leaves the current session intact.

The Worker copies changed entries when commands yield and periodically during
long runs. Each transaction also removes deleted entries and checks a revision
to prevent an older tab overwriting newer data. A conflict or write failure
stops saving and displays a warning. Failed restores use a fresh temporary
session. Browser eviction, storage clearing or closing during a write can lose
data. Keep separate copies of important files.

## Execution and limits

The Worker drives the existing [Trames instruction stepper](../crates/trames-interpreter)
one bounded slice at a time. It uses the shared ELF load plan, syscall entry,
descriptor table, pipe buffers, terminal line discipline and path helpers.
On Wasm the interpreter uses software arithmetic fallbacks. The web adapter
provides sparse 4 KiB copy-on-write pages, a RAM filesystem, a cooperative task
queue and a subset of AArch64 Linux syscalls. Input and timer waits park a task
until an event. Terminal backpressure bounds queued output.

This demo runs Alpine userspace without booting a Linux kernel. It exposes
no host paths, host processes or guest network access. Online package installs,
services, arbitrary ELF uploads and full Linux permissions, signal handling
and job control are outside its scope. Some applets require unsupported
syscalls. Use Ctrl+C for foreground commands or reset a stuck session.
The demo budgets 64 MiB of guest pages, 32 MiB of filesystem data including
the image, 4096 nodes, 32 tasks and 256 descriptors per task. Browser and
Wasm overhead are additional. Use it for local experiments with trusted input.

The repository contains the build recipe. The generated HTML includes
third-party binaries and notices under **使用说明 → 版本与开源许可**. Keep
the generated pages local for development. Review the included packages,
notices and corresponding sources before redistributing a build.
