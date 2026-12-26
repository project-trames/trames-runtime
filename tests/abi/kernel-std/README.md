# Hosted kernel dependency audit

Run these commands from the Runtime root. The scanner has its own locked build so
the parser is never linked into kernel or product builds.

```sh
cargo build --locked --manifest-path tests/abi/kernel-std/Cargo.toml --target-dir target/std-audit
cargo test --locked --manifest-path tests/abi/kernel-std/Cargo.toml --target-dir target/std-audit
target/std-audit/debug/kernel-std --graph >target/std-graph.tsv
target/std-audit/debug/kernel-std --adapters >target/std-adapters.tsv
target/std-audit/debug/kernel-std >target/std-explicit.tsv
target/std-audit/debug/kernel-std --indirect >target/std-candidates.tsv
target/std-audit/debug/kernel-std --deployment >target/std-deployment.tsv
target/std-audit/debug/kernel-std --check
python3 tests/abi/kernel-std/check.py
```

The scanner resolves normal dependencies of trames-session for each selected
target and guest ABI with locked offline Cargo. The graph TSV lists target,
role, package, version and enabled features. It omits build scripts, procedural
macros and dev dependencies. Cargo tree shows dependency selection even when
a target cannot yet compile. Review features such as hosted, std-locks and std
alongside actual build and link results. The explicit adapter list in
[graph.rs](src/graph.rs) isolates hardware and platform implementations from
automatic rewriting. Their explicit references are reported by --adapters.
New local trames-* dependencies enter the kernel check by default.
The two trames-tcpip crates under vendor/ are required in the network and
Session graphs. The scanner audits their sources and leaves edits to the
upstream project so the pinned snapshot stays reproducible.

The check independently resolves ELF, engine, network, VFS, Linux, graphics,
audio, video, Vulkan, the native call registry and Session on both bare targets. It requires
the original kernel dependencies and rejects host
adapters, libc, parking_lot and activated std, hosted or std-locks features.
VFS and its consumers Linux and Session may import the featureless trames-platform DXG ABI.
Both Linux and Session must retain the kernel's `tasks` feature. This
includes VFS-backed process groups, signal delivery, timers and child waits
even on a freestanding target. Session must also retain the selected ABI.
Hosted targets must keep hosted kernel and shared features. Bare targets must
keep those features off even when a device shares the same dependency.
This checks the complete dependency closure. Compile Session itself separately to catch unresolved worker and scheduler APIs.

Use --deployment to locate explicit std references and adapter candidates
even when upstream build errors prevent type checking a crate. This excludes
syntactically test-only scopes, but includes platform-specific code and may
include separate test files referenced by an outer cfg. Review each lock and
wait protocol at the object boundary before replacing it.

check.py runs production cargo check for the engine, VFS with Linux,
media (audio, video and graphics), accel (including native routines), Vulkan, and
Session in separate invocations on both bare targets. A Session dependency
failure cannot hide a VFS failure. It always attempts
all selected groups, preserves complete logs under target/kernel-std, and
returns failure if any build fails. diagnostics.tsv groups errors by file and
location across this invocation, retaining the target and group for each
diagnostic. Use --target and --group to repeat an
affected subset, e.g. --target x86_64-unknown-none --group linux. Unlike
the source and feature audit this is expected to fail until the port builds.

Each source row contains a category, file and line, and path or identifier.
The audit visits all Rust sources under the selected crate source directories,
including tests and every cfg branch. In trames-vulkan only the native driver,
display, task, acceleration control, and native retirement and driver tests
are inventoried separately with --adapters. The wire protocol, Context,
budget and resident device boundary are kernel inputs. It splits
grouped standard library imports, keeps aliases, and reads explicit paths in
macro token trees. It excludes strings and comments. Counts measure references,
not runtime calls or the percentage of the kernel ported.

The indirect list includes prelude candidates, macros and platform libraries.
It also lists `last_os_error` as `ambient-errno` even behind module aliases.
Only native adapters can obtain errors from a host thread this way.
It includes explicit imports and already portable uses of the same names.
The tool does not resolve names or expand macros. Review aliases, reexports,
generated sources, build scripts, FFI, feature unification and implicit trait
methods against actual compiler output and final link inputs.

## Applying a whole dependency family

Add mappings only for equivalent APIs. For runtime facilities, first supply the
Hosted and freestanding implementations, then test both. Keep clocks in the
shared time module. The shared thread_local! macro preserves native TLS in
Hosted builds. In a freestanding image each CPU owns one zeroed linker bank.
An initializer can still allocate. Keep initializers used on secondary CPUs
or in nonblocking sections allocation-free. Scopes must unwind before a task
switch and be restored on the new slot. Review locking, parking and resource
ownership separately. Use a clean checkout or inspect the current diff first.

```sh
target/std-audit/debug/kernel-std --write >target/std-edits.txt
if test -s target/std-edits.txt; then
    xargs rustfmt --edition 2021 --config skip_children=true <target/std-edits.txt
fi
target/std-audit/debug/kernel-std --deployment >target/std-deployment.tsv
target/std-audit/debug/kernel-std --check
python3 tests/abi/kernel-std/check.py
python3 scripts/check-execution-boundaries.py --freestanding --instructions
```

Review every changed import and compile both Hosted ABIs, the side harnesses
that include source files directly, and the freestanding targets separately.
The check rejects known portable paths left behind, including mixed imports
with internal comments which the writer deliberately leaves for manual review.
Remaining categories stay visible for the next horizontal pass.

The kernel crate roots must use unconditional `#![no_std]`. Modules explicitly
import allocation types from `trames_shared::prelude` or `alloc`. A crate that
still needs host services declares `extern crate std` explicitly. The writer
qualifies host macros and routes resource errors and stream APIs to
`trames_shared::io`. Hosted readers, writers, seekable cursors, and vector
buffers retain their standard-library types. Freestanding builds provide
memory-backed streams and the same traits for resource providers. The
`io-stream` category covers the shared surface. The remaining `io` category
includes native pipe construction and access to standard error. Review
module imports such as `use std::io` for native calls and ambient errno.

The link probe exercises a real staged copy, including waits after partial
reads and writes, synchronization, cancellation checks, and final quota
release. Compile and run the shared unit tests under both feature selections.
Cargo can unify features when several packages are tested together, so run
the freestanding selection on its own.

```sh
cargo test --locked -p trames-shared --no-default-features --lib
cargo test --locked -p trames-shared -p trames-kernel-files --lib
python3 tests/abi/kernel-link/check.py --instructions
```

The unit tests still use a host test runner. Check the final link inputs
separately, then execute each probe on its matching ISA.

The full link transaction includes the original Session device and image
handlers. Its test providers submit PCM buffers and NV12 planes through the
production request ABI. It checks cancellation, late event delivery, sparse
page identity, alias lifetime and FD reuse. Neither hardware transport nor
the full Session executor is exercised by this transaction. The privileged
bootstrap continues to select its own minimal kernel inputs.

The registry probe authenticates real executable stubs, checks permission
changes after a cache hit, performs bulk and string operations, and exercises
the original-code fallback for C library profiles. Stream completion must
preserve the return value of an already executed guest operation. No native
C library, dynamic loader or hosted executor belongs in this link.

## Separate library inputs from tests

Run the following in Bash from the Runtime root, using a single target and
feature selection per Cargo output file. Keep the build directory available.

```sh
cargo check --locked --lib --tests --message-format=json-render-diagnostics \
    -ptrames-{execution,shared,kernel,kernel-files,kernel-net,memory,elf,net,vfs,linux,session,engine,graphics,audio,video,vulkan,bridge,accel,native} \
    >target/kernel-inputs.jsonl
target/std-audit/debug/kernel-std --scope >target/kernel-scope.tsv
python3 tests/abi/kernel-std/scope.py target/kernel-inputs.jsonl \
    <target/kernel-scope.tsv >target/kernel-groups.tsv
cut -f1,2 target/kernel-groups.tsv | sort | uniq -c
```

The scanner marks direct test functions and items that explicitly require
`cfg(test)` as `inline-test`. The join uses rustc dep-info from Cargo library
artifacts. A `test-file` appears only in a library test build. A `library-file`
appears in a regular library build and may still contain inactive branches,
test helpers, and macros. Files absent from both sets are `outside-build`.
This gives a review list for that configuration. It cannot prove that an
individual path is live or that all test-only code has been identified.

The hash family maps table types to `trames_shared::collections` and builders
to `trames_shared::hash`. Use `HashMap::default()` and `HashSet::default()`
for empty tables, including after a rewrite of an imported alias. The bare
aliases bind the builder explicitly, so hashbrown's default-hasher feature
and its constructors are unavailable. Check `--indirect` and both builds
for implicit constructor calls. The dynamic boot path supplies one private
sample per VM before the first table. Static probes must inject a test seed.

The diagnostic-line rule rewrites explicit and unqualified `eprintln!`
calls, grouped imports and macro bodies wherever the shared library is
available. Hosted reexports the standard macro. The freestanding path
retains records in a private diagnostic journal. Output to process streams
and general `std::io::stderr` handles require manual review. For an already
formatted, newline-terminated diagnostic use `trames_shared::diagnostics::line`.

## Native memory dependencies

Build in Runtime and run the resulting tool from the root of Runtime or
a paired macOS or Windows source tree. Use the same tool for all three.

```sh
cargo build --locked --manifest-path tests/abi/kernel-std/Cargo.toml --target-dir target/std-audit
audit="$PWD/target/std-audit/debug/kernel-std"
"$audit" --native-mm
"$audit" --check-native-mm
```

`--native-mm` lists the current checkout's sites by source file, enclosing
item or import, symbol and count. `--check-native-mm` and `--check` require
an empty [native-mm.tsv](native-mm.tsv) and zero sites. Runtime CI can
compare the inventory with an older revision via `TRAMES_NATIVE_MM_BASE`.
`--native-mm-clean` checks the source directly without using that file.
Run the same tool from the Runtime, Mac and Windows roots. Runtime CI
alone cannot inspect the paired product sources.

For the selected product and target use `cargo tree --locked -e features,no-dev`.
Several test targets need software execution to compare both memory paths.
The Guest linker also checks the features of the exact memory archive it
receives from Cargo.

The scan covers explicit parallel paths, selected methods and legacy fields
in [the audited modules](src/native_mm.rs). It cannot resolve arbitrary
reexports, expand macros or establish runtime reachability. Verify the
production hardware builds with software execution views excluded, and
exercise mapping, fault, handoff and teardown before declaring completion.
