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
target/std-audit/debug/kernel-std --check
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

The check also resolves the production trames-elf graph on both bare targets.
It requires the original trames-memory and trames-shared implementations and
rejects host adapters, libc, parking_lot and activated std, hosted or std-locks
features on this path. Verify compilation separately with cargo check for the
same target. This check only constrains dependency selection.

Each source row contains a category, file and line, and path or identifier.
The audit visits all Rust sources under the selected crate source directories,
including tests and every cfg branch. It splits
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
target/std-audit/debug/kernel-std --check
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

## Separate library inputs from tests

Run the following in Bash from the Runtime root, using a single target and
feature selection per Cargo output file. Keep the build directory available.

```sh
cargo check --locked --lib --tests --message-format=json-render-diagnostics \
    -ptrames-{execution,shared,kernel,kernel-files,kernel-net,memory,elf,net,vfs,linux,session,engine,graphics,bridge} \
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
