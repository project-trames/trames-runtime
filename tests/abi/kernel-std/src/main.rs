// SPDX-License-Identifier: GPL-3.0-or-later
//! Enumerate explicit std paths, including tests, cfg branches and macro bodies.
//! Run from Runtime. Nothing in this tool is linked into either kernel.
use proc_macro2::{TokenStream, TokenTree};
use std::{
    collections::BTreeMap,
    env, fs,
    ops::Range,
    path::{Path, PathBuf},
};
use syn::{visit::Visit, UseTree};

mod graph;
mod native_mm;

fn category(parts: &[String]) -> &'static str {
    let Some(module) = parts.first().map(String::as_str) else {
        return "review";
    };
    let name = parts.get(1).map(String::as_str).unwrap_or("");
    match (module, name) {
        (
            "any" | "array" | "cell" | "cmp" | "convert" | "error" | "fmt" | "hint" | "iter"
            | "marker" | "mem" | "num" | "ops" | "option" | "pin" | "ptr" | "result" | "slice"
            | "str" | "task" | "arch" | "primitive",
            _,
        )
        | ("sync", "atomic")
        | ("time", "Duration")
        | ("panic", "AssertUnwindSafe")
        | (
            "net",
            "IpAddr" | "Ipv4Addr" | "Ipv6Addr" | "SocketAddr" | "SocketAddrV4" | "SocketAddrV6"
            | "AddrParseError",
        )
        | ("ffi", "CStr" | "c_void" | "c_char" | "c_int")
        | ("borrow", "Borrow" | "BorrowMut")
        | ("hash", "Hash" | "Hasher" | "BuildHasher")
        | ("alloc", "Layout") => "core",
        ("rc" | "vec" | "boxed" | "string", _)
        | ("alloc", "alloc" | "dealloc" | "alloc_zeroed" | "realloc")
        | (
            "collections",
            "BTreeMap" | "BTreeSet" | "btree_map" | "btree_set" | "VecDeque" | "vec_deque"
            | "BinaryHeap" | "TryReserveError",
        )
        | ("ffi", "CString")
        | ("sync", "Arc" | "Weak")
        | ("borrow", "Cow" | "ToOwned") => "alloc",
        ("sync", _) => "sync",
        ("time", "Instant" | "SystemTime" | "UNIX_EPOCH" | "SystemTimeError") => "clock",
        ("thread", _) => "execution",
        ("thread_local", _) => "tls",
        ("eprintln", _) => "diagnostic-line",
        ("print" | "println" | "eprint" | "dbg", _) => "diagnostic",
        ("panic", "catch_unwind") => "unwind",
        ("io", "" | "Error" | "ErrorKind" | "Result") => "io-error",
        (
            "io",
            "Read" | "Write" | "Seek" | "SeekFrom" | "Cursor" | "IoSlice" | "IoSliceMut" | "empty"
            | "Empty" | "Take",
        ) => "io-stream",
        ("io", _) => "io",
        ("os" | "fs" | "net" | "env" | "process" | "path" | "ffi", _) => "platform",
        ("hash", "DefaultHasher" | "RandomState") | ("collections", "HashMap" | "HashSet") => {
            "hash"
        }
        ("collections", "hash_map") if parts.get(2).is_some_and(|s| s == "DefaultHasher") => "hash",
        _ => "review",
    }
}

fn leaves(tree: &UseTree, prefix: &mut Vec<String>, out: &mut Vec<(Vec<String>, String)>) {
    match tree {
        UseTree::Path(t) => {
            prefix.push(t.ident.to_string());
            leaves(&t.tree, prefix, out);
            prefix.pop();
        }
        UseTree::Group(t) => {
            for item in &t.items {
                leaves(item, prefix, out);
            }
        }
        _ => {
            let (name, rename) = match tree {
                UseTree::Rename(t) => (t.ident.to_string(), format!(" as {}", t.rename)),
                UseTree::Name(t) => (t.ident.to_string(), String::new()),
                UseTree::Glob(_) => ("*".to_owned(), String::new()),
                _ => unreachable!(),
            };
            let mut parts = prefix.clone();
            if name != "self" {
                parts.push(name);
            }
            out.push((parts, rename));
        }
    }
}

#[derive(Default)]
struct Scan<'a> {
    no_std: bool,
    source: &'a str,
    shared: Option<&'static str>,
    imports: Vec<Range<usize>>,
    test_ranges: Vec<Range<usize>>,
    indirect: Vec<(usize, &'static str, String)>,
    entries: Vec<(usize, &'static str, String)>,
    changes: Vec<(Range<usize>, String)>,
}

fn destination(kind: &'static str, shared: Option<&'static str>) -> &'static str {
    match kind {
        "clock" | "io-error" | "io-stream" | "hash" | "diagnostic-line" | "tls" => {
            shared.unwrap_or("std")
        }
        "core" | "alloc" => kind,
        _ => "std",
    }
}

// Only mark items that require cfg(test). Mixed conditions such as
// any(test, feature = "hosted") can include production code.
fn requires_test(meta: &syn::Meta) -> bool {
    if meta.path().is_ident("test") {
        return true;
    }
    let syn::Meta::List(list) = meta else {
        return false;
    };
    let Ok(items) = list.parse_args_with(
        syn::punctuated::Punctuated::<syn::Meta, syn::Token![,]>::parse_terminated,
    ) else {
        return false;
    };
    (list.path.is_ident("all") && items.iter().any(requires_test))
        || (list.path.is_ident("any") && !items.is_empty() && items.iter().all(requires_test))
}

impl<'ast> Visit<'ast> for Scan<'_> {
    fn visit_item(&mut self, item: &'ast syn::Item) {
        use syn::{spanned::Spanned, Item};
        let attrs = match item {
            Item::Mod(m) => &m.attrs,
            Item::Fn(f) => &f.attrs,
            Item::Impl(i) => &i.attrs,
            Item::Use(u) => &u.attrs,
            Item::Struct(s) => &s.attrs,
            Item::Type(t) => &t.attrs,
            Item::Macro(m) => &m.attrs,
            Item::Static(s) => &s.attrs,
            Item::Const(c) => &c.attrs,
            _ => return syn::visit::visit_item(self, item),
        };
        if attrs.iter().any(|a| {
            a.path().is_ident("test")
                || (a.path().is_ident("cfg")
                    && a.parse_args::<syn::Meta>().is_ok_and(|m| requires_test(&m)))
        }) {
            self.test_ranges.push(item.span().byte_range());
        }
        syn::visit::visit_item(self, item);
    }

    fn visit_item_use(&mut self, item: &'ast syn::ItemUse) {
        let UseTree::Path(path) = &item.tree else {
            return;
        };
        if path.ident != "std" {
            return;
        }
        let first = path.ident.span().byte_range();
        let end = item.semi_token.span.byte_range().end;
        self.imports.push(first.start..end);
        let mut paths = vec![];
        leaves(&path.tree, &mut vec![], &mut paths);
        let mut groups = BTreeMap::new();
        for (parts, rename) in paths {
            let class = category(&parts);
            let root = destination(class, self.shared);
            let name = parts.join("::");
            self.entries.push((first.start, class, name.clone()));
            groups
                .entry(root)
                .or_insert_with(Vec::new)
                .push(format!("{name}{rename}"));
        }
        if groups.len() == 1 {
            let root = *groups.keys().next().unwrap();
            if root != "std" {
                self.changes.push((first, root.into()))
            }
        } else if groups.len() > 1 {
            use syn::spanned::Spanned;
            let start = item.span().byte_range().start;
            let prefix = &self.source[start..first.start];
            let original = &self.source[start..end];
            // Never erase comments or copy import-specific documentation.
            if original.contains("//") || original.contains("/*") {
                return;
            }
            let mut lines = vec![];
            for (root, names) in groups {
                let names = if names.len() == 1 {
                    names[0].clone()
                } else {
                    format!("{{{}}}", names.join(", "))
                };
                lines.push(format!("{prefix}{root}::{names};"));
            }
            self.changes.push((start..end, lines.join("\n")));
        }
    }
}

impl Scan<'_> {
    fn tokens(&mut self, stream: TokenStream) {
        let tokens: Vec<_> = stream.into_iter().collect();
        for (i, token) in tokens.iter().enumerate() {
            if let TokenTree::Group(g) = token {
                self.tokens(g.stream());
            }
            let TokenTree::Ident(id) = token else {
                continue;
            };
            if id != "std" {
                // Candidates only. Name resolution (including implicit traits
                // and platform cfg) remains the compiler's responsibility.
                let at = id.span().byte_range().start;
                let name = id.to_string();
                let kind = match name.as_str() {
                    "Vec" | "String" | "Box" | "ToOwned" | "ToString" | "to_owned"
                    | "to_string" => "prelude",
                    "last_os_error" => "ambient-errno",
                    "HashMap" | "HashSet" | "RandomState" | "DefaultHasher" => "hash",
                    "libc" | "parking_lot" | "rustix" | "HostWait" => "adapter",
                    name if name.starts_with("trames_")
                        && graph::adapter(&name.replace('_', "-")) =>
                    {
                        "adapter"
                    }
                    "format" | "vec" | "thread_local" | "eprintln" | "println" | "eprint"
                    | "print" | "dbg"
                        if matches!(tokens.get(i+1),Some(TokenTree::Punct(p)) if p.as_char()=='!') =>
                    {
                        "macro"
                    }
                    _ => continue,
                };
                // In no_std crates these host services must be named even
                // in tests and target-specific branches.
                if kind == "macro"
                    && !matches!(name.as_str(), "vec" | "format")
                    && !matches!(tokens.get(i.wrapping_sub(1)),Some(TokenTree::Punct(p)) if matches!(p.as_char(),':'|'$'))
                {
                    let root = destination(category(core::slice::from_ref(&name)), self.shared);
                    self.changes.push((at..at, format!("{root}::")));
                    self.entries.push((at, "host-macro", name.clone()));
                }
                self.indirect.push((at, kind, name));
                continue;
            }
            let span = id.span().byte_range();
            if self.imports.iter().any(|r| r.contains(&span.start)) {
                continue;
            }
            let mut parts = vec![];
            let mut rest = &tokens[i + 1..];
            while let [TokenTree::Punct(a), TokenTree::Punct(b), TokenTree::Ident(next), tail @ ..] =
                rest
            {
                if a.as_char() != ':' || b.as_char() != ':' {
                    break;
                }
                parts.push(next.to_string());
                rest = tail;
            }
            if parts.is_empty() {
                continue;
            }
            let class = category(&parts);
            self.entries.push((span.start, class, parts.join("::")));
            let root = destination(class, self.shared);
            if root != "std" {
                self.changes.push((span, root.into()));
            }
        }
    }
    fn rewritten(&mut self) -> String {
        let mut out = self.source.to_owned();
        self.changes.sort_by_key(|(r, _)| r.start);
        for (r, s) in self.changes.drain(..).rev() {
            out.replace_range(r, &s);
        }
        out
    }
}

fn scan<'a>(source: &'a str, shared: Option<&'static str>) -> Scan<'a> {
    let mut result = Scan {
        source,
        shared,
        ..Default::default()
    };
    let tokens: TokenStream = source.parse().unwrap();
    let file: syn::File = syn::parse2(tokens.clone()).unwrap();
    result.no_std = file
        .attrs
        .iter()
        .any(|a| a.path().is_ident("no_std") && matches!(a.meta, syn::Meta::Path(_)));
    result.visit_file(&file);
    result.tokens(tokens);
    result
}

fn collect(dir: &Path, files: &mut Vec<PathBuf>) {
    for entry in fs::read_dir(dir).unwrap() {
        let path = entry.unwrap().path();
        if path.is_dir() {
            collect(&path, files);
        } else if path.extension().is_some_and(|s| s == "rs") {
            files.push(path);
        }
    }
}

fn main() {
    let mode = env::args().nth(1).unwrap_or_default();
    if matches!(
        mode.as_str(),
        "--native-mm" | "--native-mm-clean" | "--check-native-mm"
    ) {
        native_mm::check(&mode);
        return;
    }
    assert!(matches!(
        mode.as_str(),
        "" | "--write"
            | "--check"
            | "--indirect"
            | "--deployment"
            | "--scope"
            | "--graph"
            | "--adapters"
    ));
    let mut files = vec![];
    if mode == "--check" {
        native_mm::check(&mode);
        graph::check_freestanding();
    }
    let crates = graph::resolve(mode == "--graph");
    if mode == "--graph" {
        return;
    }
    for name in crates {
        let root = graph::source_root(&name);
        let mut sources = vec![];
        collect(&root, &mut sources);
        for file in sources {
            let relative = file.strip_prefix(&root).unwrap();
            // Vulkan's native driver still belongs in the adapter inventory.
            // New files outside those explicitly hosted modules default to kernel.
            let native = name == "trames-vulkan"
                && (relative.starts_with("backend")
                    || [
                        "backend.rs",
                        "display.rs",
                        "task.rs",
                        "acceleration.rs",
                        "context/retirement.rs",
                        "context/graphs.rs",
                    ]
                    .iter()
                    .any(|s| relative == Path::new(s)));
            if (graph::adapter(&name) || native) == (mode == "--adapters") {
                files.push(file);
            }
        }
    }
    files.sort();
    let mut remaining = 0;
    for file in &files {
        let source = fs::read_to_string(file).unwrap();
        let shared = if file.ends_with("trames-shared/src/time.rs")
            || file.ends_with("trames-shared/src/diagnostics.rs")
            || file.ends_with("trames-shared/src/local.rs")
            || file.ends_with("trames-shared/src/io.rs")
            || file.ends_with("trames-shared/src/hash.rs")
            || file.ends_with("trames-shared/src/collections.rs")
            || file.starts_with("crates/trames-execution")
            || file.starts_with("crates/trames-kernel-files")
            || file.starts_with("crates/trames-kernel-net")
            || file.starts_with("vendor/trames-tcpip")
        {
            None
        } else if file.starts_with("crates/trames-shared") {
            Some("crate")
        } else {
            Some("trames_shared")
        };
        let mut result = scan(&source, shared);
        if mode == "--check" && file.ends_with("src/lib.rs") && !result.no_std {
            eprintln!(
                "{} needs unconditional #![no_std] to audit implicit imports",
                file.display()
            );
            remaining += 1;
        }
        if mode == "--deployment" {
            let mut rows = result
                .entries
                .into_iter()
                .map(|(start, class, path)| (start, class, format!("std::{path}")))
                .chain(
                    result
                        .indirect
                        .into_iter()
                        .filter(|(_, class, _)| matches!(*class, "adapter" | "ambient-errno")),
                )
                .collect::<Vec<_>>();
            rows.sort_unstable();
            for (start, class, path) in rows {
                if result.test_ranges.iter().any(|r| r.contains(&start)) {
                    continue;
                }
                let line = source[..start].bytes().filter(|&b| b == b'\n').count() + 1;
                println!("{class}\t{}:{line}\t{path}", file.display());
            }
        } else if mode == "--indirect" {
            for (start, kind, name) in result.indirect {
                let line = source[..start].bytes().filter(|&b| b == b'\n').count() + 1;
                println!("{kind}\t{}:{line}\t{name}", file.display());
            }
        } else if mode == "--write" && !result.changes.is_empty() {
            assert!(
                !file.starts_with("vendor"),
                "update pinned sources upstream: {}",
                file.display()
            );
            let out = result.rewritten();
            syn::parse_file(&out).unwrap();
            fs::write(file, out).unwrap();
            println!("{}", file.display());
        } else if mode != "--write" {
            for (start, class, path) in result.entries {
                if destination(class, shared) != "std" || class == "host-macro" {
                    remaining += 1;
                } else if mode == "--check" {
                    continue;
                }
                let line = source.as_bytes()[..start]
                    .iter()
                    .filter(|&&b| b == b'\n')
                    .count()
                    + 1;
                if mode == "--scope" {
                    let scope = if result.test_ranges.iter().any(|r| r.contains(&start)) {
                        "test"
                    } else {
                        "candidate"
                    };
                    print!("{scope}\t");
                }
                println!("{class}\t{}:{line}\tstd::{path}", file.display());
            }
        }
    }
    if matches!(mode.as_str(), "" | "--check") {
        eprintln!(
            "{} files, {remaining} portable std references in audit",
            files.len()
        );
    }
    if mode == "--check" && remaining != 0 {
        std::process::exit(1)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn grouped_imports_keep_aliases_visibility_and_cfg() {
        let input="#[cfg(unix)] pub(crate) use std::{sync::{Arc as Shared,Mutex,atomic::Ordering},time::{Duration,Instant}};";
        let out = scan(input, Some("trames_shared")).rewritten();
        assert_eq!(out.matches("#[cfg(unix)] pub(crate) use ").count(), 4);
        assert!(out.contains("alloc::sync::Arc as Shared"));
        assert!(out.contains("core::{sync::atomic::Ordering, time::Duration}"));
        assert!(out.contains("std::sync::Mutex"));
        assert!(out.contains("trames_shared::time::Instant"));
        assert!(scan(&out, Some("trames_shared")).changes.is_empty());
    }
    #[test]
    fn macro_paths_and_unicode_offsets_ignore_comments_and_strings() {
        let input = r#"// 时间 std::mem::size_of
fn f(){assert_eq!(std::mem::size_of::<u32>(),4,"std::time::Instant");}"#;
        assert_eq!(
            scan(input, None).rewritten(),
            input.replace("std::mem::size_of::<", "core::mem::size_of::<")
        );
    }
    #[test]
    fn deployment_reports_device_edges_and_waits_without_rewriting() {
        let input = "use trames_audio::Context; use trames_vulkan::Context as Gpu; use trames_wayland::Server; use trames_shared::HostWait; use parking_lot::Mutex; use trames_kernel::files;";
        let mut audit = scan(input, None);
        let names = audit
            .indirect
            .iter()
            .filter(|row| row.1 == "adapter")
            .map(|row| row.2.as_str())
            .collect::<Vec<_>>();
        assert_eq!(names, ["trames_wayland", "HostWait", "parking_lot"]);
        assert_eq!(audit.rewritten(), input);
    }
    #[test]
    fn adapters_and_lock_protocols_are_not_guessed() {
        let input = "use std::{sync::OnceLock,time::Instant,io::Error,thread,fs::File};";
        assert_eq!(scan(input, None).rewritten(), input);
        let guarded = "use std::{sync::Mutex, /* why */ time::Duration};";
        let mut audit = scan(guarded, None);
        assert_eq!(audit.rewritten(), guarded);
        assert!(audit.entries.iter().any(|(_, cat, _)| *cat == "core"));
    }
    #[test]
    fn diagnostic_lines_cover_imports_and_macro_bodies_without_rewriting_the_adapter() {
        let input = r#"use std::{eprintln as log, sync::Mutex};
macro_rules! warn { () => { std::eprintln!("warn") } }
fn f() { log!(); eprintln!(); }"#;
        let out = scan(input, Some("trames_shared")).rewritten();
        assert!(out.contains("use trames_shared::eprintln as log;"));
        assert!(out.contains("use std::sync::Mutex;"));
        assert_eq!(out.matches("trames_shared::eprintln!").count(), 2);
        assert_eq!(scan(&out, Some("trames_shared")).rewritten(), out);
        let adapter = "fn f() { std::eprintln!(); }";
        assert_eq!(scan(adapter, None).rewritten(), adapter);
    }
    #[test]
    fn resource_streams_are_portable_and_host_calls_stay_visible() {
        let input = r#"#![no_std]
use std::io::{Error as Failure, Read, stderr};
fn f() -> std::io::Result<()> { eprintln!("test"); std::println!(); Ok(()) }"#;
        let mut audit = scan(input, Some("trames_shared"));
        assert!(audit.no_std);
        let out = audit.rewritten();
        assert!(out.contains("io::Error as Failure"));
        assert!(out.contains("io::Read"));
        assert!(out.contains("use std::io::stderr;"));
        assert!(!out.contains("use std::io::Read"));
        assert!(out.contains("trames_shared::io::Result<()>"));
        assert!(out.contains("trames_shared::eprintln!"));
        assert!(out.contains("std::println!"));
        assert!(!out.contains("std::std"));
        assert_eq!(scan(&out, Some("trames_shared")).rewritten(), out);
        assert!(!scan("#![cfg_attr(not(test),no_std)]", None).no_std);
        let errno = scan("fn f() { io::Error::last_os_error(); }", None);
        assert_eq!(errno.indirect[0].1, "ambient-errno");
    }
    #[test]
    fn only_known_hash_interfaces_cross_the_boundary() {
        let input = "use std::{collections::{HashMap as Map,hash_map::Entry},hash::RandomState};fn f(){let _=std::collections::hash_map::DefaultHasher::new();}";
        let out = scan(input, Some("trames_shared")).rewritten();
        assert!(out.contains("collections::HashMap as Map"));
        assert!(out.contains("hash::RandomState"));
        assert!(out.contains("use std::collections::hash_map::Entry;"));
        assert!(out.contains("trames_shared::collections::hash_map::DefaultHasher::new()"));
        assert_eq!(scan(&out, Some("trames_shared")).rewritten(), out);
    }
    #[test]
    fn test_scopes_preserve_mixed_production_conditions() {
        let input = r#"#[cfg(all(unix,test))] mod tests { use std::thread; }
#[cfg(any(test,feature="hosted"))] fn host(){ std::thread::yield_now(); }
#[test] fn probe(){ std::thread::yield_now(); }
#[cfg(not(test))] fn normal(){ std::thread::yield_now(); }"#;
        let audit = scan(input, None);
        let mut entries = audit.entries;
        entries.sort_by_key(|e| e.0);
        let flags: Vec<_> = entries
            .iter()
            .map(|e| audit.test_ranges.iter().any(|r| r.contains(&e.0)))
            .collect();
        assert_eq!(flags, [true, false, true, false]);
    }
    #[test]
    fn execution_local_declarations_keep_initializers_and_host_adapter() {
        let input = "std::thread_local! { static USER: std::cell::Cell<bool> = const { std::cell::Cell::new(false) }; }";
        let out = scan(input, Some("trames_shared")).rewritten();
        assert_eq!(
            out,
            input
                .replace("std::thread_local", "trames_shared::thread_local")
                .replace("std::cell", "core::cell")
        );
        assert_eq!(scan(&out, Some("trames_shared")).rewritten(), out);
        let adapter = "pub use std::thread_local;";
        assert_eq!(scan(adapter, None).rewritten(), adapter);
    }
    #[test]
    fn local_clock_and_implicit_dependencies() {
        let mut audit = scan(
            "fn f(){let _=std::time::Instant::now(); let _=vec![Box::new(1)];}",
            Some("crate"),
        );
        assert!(audit.rewritten().contains("crate::time::Instant::now()"));
        assert_eq!(audit.indirect.len(), 2);
    }
}
