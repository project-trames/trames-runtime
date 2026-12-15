# Hosted kernel dependency audit

Run these commands from the Runtime root. The scanner has its own locked build so
the parser is never linked into kernel or product builds.

```sh
cargo build --locked --manifest-path tests/abi/kernel-std/Cargo.toml --target-dir target/std-audit
cargo test --locked --manifest-path tests/abi/kernel-std/Cargo.toml --target-dir target/std-audit
target/std-audit/debug/kernel-std >target/std-explicit.tsv
target/std-audit/debug/kernel-std --indirect >target/std-candidates.tsv
target/std-audit/debug/kernel-std --check
```

Each row contains a category, file and line, and path or identifier. The audit
visits all Rust sources under the eleven kernel crate source directories listed
in [main.rs](src/main.rs), including tests and every cfg branch. It splits
grouped standard library imports, keeps aliases, and reads explicit paths in
macro token trees. It excludes strings and comments. Counts measure references,
not runtime calls or the percentage of the kernel ported.

The indirect list includes prelude candidates, macros and platform libraries.
It includes explicit imports and already portable uses of the same names.
The tool does not resolve names or expand macros. Review aliases, reexports,
generated sources, build scripts, FFI, feature unification and implicit trait
methods against actual compiler output and final link inputs.

## Applying a whole dependency family

Add mappings only for equivalent APIs. For runtime facilities, first supply the
Hosted and freestanding implementations, then test both. Keep clocks in the
shared time module. Locking, parking, TLS and resource ownership require a
separate review. Use a clean checkout or inspect the current diff first.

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
