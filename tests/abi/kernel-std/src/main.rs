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

const CRATES: &[&str] = &[
    "execution",
    "shared",
    "kernel",
    "kernel-files",
    "kernel-net",
    "memory",
    "elf",
    "net",
    "vfs",
    "linux",
    "session",
];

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
        ("io", _) => "io",
        ("os" | "fs" | "net" | "env" | "process" | "path" | "ffi", _) => "platform",
        ("hash" | "collections", _) => "hash",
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
    source: &'a str,
    clock: Option<&'static str>,
    imports: Vec<Range<usize>>,
    indirect: Vec<(usize, &'static str, String)>,
    entries: Vec<(usize, &'static str, String)>,
    changes: Vec<(Range<usize>, String)>,
}

fn destination(kind: &'static str, clock: Option<&'static str>) -> &'static str {
    match kind {
        "clock" => clock.unwrap_or("std"),
        "core" | "alloc" => kind,
        _ => "std",
    }
}

impl<'ast> Visit<'ast> for Scan<'_> {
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
            let root = destination(class, self.clock);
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
                    "libc" | "trames_platform" | "parking_lot" | "rustix" => "adapter",
                    "format" | "vec" | "thread_local" | "eprintln" | "println" | "eprint"
                    | "print" | "dbg"
                        if matches!(tokens.get(i+1),Some(TokenTree::Punct(p)) if p.as_char()=='!') =>
                    {
                        "macro"
                    }
                    _ => continue,
                };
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
            let root = destination(class, self.clock);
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

fn scan<'a>(source: &'a str, clock: Option<&'static str>) -> Scan<'a> {
    let mut result = Scan {
        source,
        clock,
        ..Default::default()
    };
    let tokens: TokenStream = source.parse().unwrap();
    result.visit_file(&syn::parse2(tokens.clone()).unwrap());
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
    assert!(matches!(
        mode.as_str(),
        "" | "--write" | "--check" | "--indirect"
    ));
    let mut files = vec![];
    for name in CRATES {
        collect(Path::new(&format!("crates/trames-{name}/src")), &mut files);
    }
    files.sort();
    let mut remaining = 0;
    for file in &files {
        let source = fs::read_to_string(file).unwrap();
        let clock = if file.ends_with("trames-shared/src/time.rs")
            || file.starts_with("crates/trames-execution")
            || file.starts_with("crates/trames-kernel-files")
            || file.starts_with("crates/trames-kernel-net")
        {
            None
        } else if file.starts_with("crates/trames-shared") {
            Some("crate")
        } else {
            Some("trames_shared")
        };
        let mut result = scan(&source, clock);
        if mode == "--indirect" {
            for (start, kind, name) in result.indirect {
                let line = source[..start].bytes().filter(|&b| b == b'\n').count() + 1;
                println!("{kind}\t{}:{line}\t{name}", file.display());
            }
        } else if mode == "--write" && !result.changes.is_empty() {
            let out = result.rewritten();
            syn::parse_file(&out).unwrap();
            fs::write(file, out).unwrap();
            println!("{}", file.display());
        } else if mode != "--write" {
            for (start, class, path) in result.entries {
                if destination(class, clock) != "std" {
                    remaining += 1;
                } else if mode == "--check" {
                    continue;
                }
                let line = source.as_bytes()[..start]
                    .iter()
                    .filter(|&&b| b == b'\n')
                    .count()
                    + 1;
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
    fn adapters_and_lock_protocols_are_not_guessed() {
        let input = "use std::{sync::OnceLock,time::Instant,io::Error,thread,fs::File};";
        assert_eq!(scan(input, None).rewritten(), input);
        let guarded = "use std::{sync::Mutex, /* why */ time::Duration};";
        let mut audit = scan(guarded, None);
        assert_eq!(audit.rewritten(), guarded);
        assert!(audit.entries.iter().any(|(_, cat, _)| *cat == "core"));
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
