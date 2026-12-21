// SPDX-License-Identifier: GPL-3.0-or-later
//! Explicit edges from native execution into the frozen memory model.
//! An inventory of source dependencies, not proof of runtime reachability.
use crate::{collect, leaves, Scan};
use proc_macro2::{TokenStream, TokenTree};
use std::{collections::BTreeMap, fs, path::Path};
use syn::{visit::Visit, Item};

type Edges = BTreeMap<String, usize>;

#[derive(Default)]
struct Audit {
    imports: BTreeMap<String, String>,
    edges: Edges,
    owner: String,
    tests: Vec<std::ops::Range<usize>>,
}

impl Audit {
    fn record(&mut self, id: &syn::Ident, dependency: &str) {
        let at = id.span().byte_range().start;
        if self.tests.iter().any(|r| r.contains(&at)) {
            return;
        }
        *self
            .edges
            .entry(format!("{}\t{dependency}", self.owner))
            .or_default() += 1;
    }

    fn reference(&mut self, id: &syn::Ident) {
        let name = id.to_string();
        let name = name.strip_prefix("r#").unwrap_or(&name);
        match name {
            // The same fault-around edge still reads the frozen explicit
            // index. Keep its inventory key until that dependency is gone.
            "admit_existing_hardware_pages" => self.record(id, "try_admit_existing_hardware_page"),
            "parallel_view"
            | "current_parallel_view"
            | "parallel_views_quiescent"
            | "prepare_views"
            | "prepare_parallel_views"
            | "prepare_hardware_view"
            | "admit_hardware_epoch"
            | "try_with_mapping_read"
            | "admit_hardware_page"
            | "try_admit_existing_hardware_page"
            | "commit_parallel"
            | "commit_retired_parallel"
            | "subscribe_parallel_idle" => self.record(id, name),
            _ => {
                if let Some(symbol) = self.imports.get(name).cloned() {
                    self.record(id, &symbol);
                }
            }
        }
    }

    fn tokens(&mut self, stream: TokenStream) {
        for token in stream {
            match token {
                TokenTree::Group(g) => self.tokens(g.stream()),
                TokenTree::Ident(id) if id == "parallel" => self.record(&id, "parallel::*"),
                TokenTree::Ident(id) => self.reference(&id),
                _ => {}
            }
        }
    }
}

impl<'a> Visit<'a> for Audit {
    fn visit_item(&mut self, item: &'a Item) {
        let prev = self.owner.clone();
        self.owner = match item {
            Item::Struct(t) => t.ident.to_string(),
            Item::Enum(t) => t.ident.to_string(),
            Item::Type(t) => t.ident.to_string(),
            Item::Fn(t) => t.sig.ident.to_string(),
            Item::Trait(t) => t.ident.to_string(),
            Item::Impl(t) => match t.self_ty.as_ref() {
                syn::Type::Path(p) => p.path.segments.last().unwrap().ident.to_string(),
                _ => "impl".to_owned(),
            },
            _ => prev.clone(),
        };
        syn::visit::visit_item(self, item);
        self.owner = prev;
    }

    fn visit_impl_item_fn(&mut self, f: &'a syn::ImplItemFn) {
        let prev = self.owner.clone();
        self.owner = format!("{prev}::{}", f.sig.ident);
        syn::visit::visit_impl_item_fn(self, f);
        self.owner = prev;
    }

    fn visit_trait_item_fn(&mut self, f: &'a syn::TraitItemFn) {
        let prev = self.owner.clone();
        self.owner = format!("{prev}::{}", f.sig.ident);
        syn::visit::visit_trait_item_fn(self, f);
        self.owner = prev;
    }

    fn visit_item_use(&mut self, _: &'a syn::ItemUse) {}

    fn visit_path(&mut self, path: &'a syn::Path) {
        let mut segments = path.segments.iter();
        if let Some(seg) = segments.find(|s| {
            s.ident == "parallel"
                || self
                    .imports
                    .get(&s.ident.to_string())
                    .is_some_and(|symbol| symbol == "parallel")
        }) {
            if let Some(next) = segments.next() {
                self.record(&seg.ident, &format!("parallel::{}", next.ident));
            }
        } else {
            for seg in &path.segments {
                self.reference(&seg.ident);
            }
        }
        syn::visit::visit_path(self, path);
    }

    fn visit_expr_method_call(&mut self, call: &'a syn::ExprMethodCall) {
        self.reference(&call.method);
        syn::visit::visit_expr_method_call(self, call);
    }

    fn visit_macro(&mut self, mac: &'a syn::Macro) {
        self.tokens(mac.tokens.clone());
    }
}

// Collect grouped and renamed imports before uses, even below their callers.
struct Imports<'a>(&'a mut Audit);
impl<'a> Visit<'a> for Imports<'_> {
    fn visit_item_use(&mut self, item: &'a syn::ItemUse) {
        let at = item.use_token.span.byte_range().start;
        if self.0.tests.iter().any(|r| r.contains(&at)) {
            return;
        }
        let mut paths = vec![];
        leaves(&item.tree, &mut vec![], &mut paths);
        for (path, rename) in paths {
            if let Some(i) = path.iter().position(|p| p == "parallel") {
                let symbol = path[i..].join("::");
                let local = rename.strip_prefix(" as ").unwrap_or(path.last().unwrap());
                self.0.imports.insert(local.to_owned(), symbol.clone());
                *self.0.edges.entry(format!("use\t{symbol}")).or_default() += 1;
            }
        }
    }
}

fn inventory(source: &str) -> Edges {
    let file = syn::parse_file(source).unwrap();
    let mut scan = Scan {
        source,
        ..Default::default()
    };
    scan.visit_file(&file);
    let mut audit = Audit {
        tests: scan.test_ranges,
        owner: "module".into(),
        ..Default::default()
    };
    Imports(&mut audit).visit_file(&file);
    audit.visit_file(&file);
    audit.edges
}

// These fields make a nominally software-only object carry an independent
// hardware projection. Keep actual physical ownership and page-table pins.
fn state_fields(source: &str) -> Edges {
    let mut fields = Edges::new();
    let file = syn::parse_file(source).unwrap();
    let mut scan = Scan {
        source,
        ..Default::default()
    };
    scan.visit_file(&file);
    for item in file.items {
        let Item::Struct(s) = item else { continue };
        let at = s.ident.span().byte_range().start;
        if scan.test_ranges.iter().any(|r| r.contains(&at)) {
            continue;
        }
        for field in s.fields {
            let Some(id) = field.ident else { continue };
            let name = id.to_string();
            let legacy = match s.ident.to_string().as_str() {
                "Snapshot"
                    if matches!(
                        name.as_str(),
                        "mm" | "ic_epoch" | "original_identity" | "admission"
                    ) =>
                {
                    true
                }
                "Anonymous" | "Users" if matches!(name.as_str(), "gate" | "admission") => true,
                "View" | "Snapshot" | "Registry" | "Frame" => {
                    name.starts_with("hardware") || name == "execution_state"
                }
                "Memory" | "Original" | "Mm" => name.starts_with("parallel_"),
                _ => false,
            };
            if legacy {
                // Splitting off a task handle changes neither the owner's
                // debt nor the allowance for copies of the same field.
                let owner = if s.ident == "Original" {
                    "Memory".to_owned()
                } else {
                    s.ident.to_string()
                };
                *fields.entry(format!("{owner}\t{name}")).or_default() += 1;
            }
        }
    }
    fields
}

fn differences(mut previous: Edges, actual: &Edges) -> Vec<String> {
    let mut errors = vec![];
    for (site, n) in actual {
        let before = previous.remove(site).unwrap_or(0);
        if *n != before {
            errors.push(format!("{site}: {before} -> {n}"));
        }
    }
    for (site, n) in previous {
        errors.push(format!("{site}: {n} -> 0"));
    }
    errors
}

fn manifest(data: &str) -> Edges {
    let mut rows = Edges::new();
    for line in data.lines() {
        let (key, n) = line.rsplit_once('\t').expect("dependency and count");
        let count = n.parse().expect("positive count");
        assert!(
            count > 0 && rows.insert(key.to_owned(), count).is_none(),
            "{line}"
        );
    }
    rows
}

fn check_reductions(previous: &Edges, current: &Edges) {
    for (site, count) in current {
        assert!(
            previous.get(site).is_some_and(|n| count <= n),
            "do not expand the native mm inventory: {site} ({count})",
        );
    }
}

pub fn check(mode: &str) {
    // The same binary can run at the root of a paired product checkout.
    let mut roots = Vec::new();
    if Path::new("guest/common").is_dir() {
        roots.extend([
            "guest",
            "crates/trames-session/src",
            "crates/trames-engine/src",
            "crates/trames-kvm/src",
            "crates/trames-linux/src",
            "crates/trames-kernel/src",
            "crates/trames-execution/src",
            "crates/trames-memory/src",
        ]);
    }
    for adapter in ["crates/trames-hvf/src", "crates/trames-whpx/src"] {
        if Path::new(adapter).is_dir() {
            roots.push(adapter);
        }
    }
    assert!(
        !roots.is_empty(),
        "run in Runtime or a hardware product root"
    );
    let mut files = vec![];
    for root in &roots {
        collect(Path::new(root), &mut files);
    }
    let mut rows = Edges::new();
    for path in files {
        let name = path.file_name().unwrap().to_str().unwrap();
        if name == "tests.rs" || name.ends_with("_tests.rs") || path.iter().any(|p| p == "tests") {
            continue;
        }
        let source = fs::read_to_string(&path).unwrap();
        let edges = if path.starts_with("crates/trames-memory") {
            state_fields(&source)
        } else {
            inventory(&source)
        };
        for (site, n) in edges {
            let key = format!("{}\t{site}", path.display().to_string().replace('\\', "/"));
            rows.insert(key, n);
        }
    }
    if mode == "--native-mm" {
        for (site, n) in rows {
            println!("{site}\t{n}");
        }
        return;
    }
    let mut old = Edges::new();
    if mode != "--native-mm-clean" {
        old = manifest(include_str!("../native-mm.tsv"));
        if let Some(base) = std::env::var_os("TRAMES_NATIVE_MM_BASE") {
            let previous = fs::read_to_string(base).expect("read pre-change native mm inventory");
            check_reductions(&manifest(&previous), &old);
        }
        // All hardware consumers have migrated. The inventory remains
        // comparable to older bases but can no longer grant exceptions.
        assert!(old.is_empty(), "native-mm.tsv must remain empty");
    }
    let errors = differences(old, &rows);
    assert!(errors.is_empty(), "native mm dependencies changed. Remove retired entries, never trade them for new callers:\n{}", errors.join("\n"));
    println!("Native mm: {} explicit legacy sites", rows.len());
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn aliases_and_macros_cannot_hide_existing_edges() {
        let rows = inventory(
            r#"
            fn enter(memory: &mut Old) { memory.commit_parallel(); }
            impl Space { fn setup(mm: &pm::MappingRead) { wrap!(mm.parallel_view()); } }
            use trames_memory::parallel::{self as pm, View as Old};
        "#,
        );
        assert_eq!(rows["enter\tparallel::View"], 1);
        assert_eq!(rows["enter\tcommit_parallel"], 1);
        assert_eq!(rows["Space::setup\tparallel::MappingRead"], 1);
        assert_eq!(rows["Space::setup\tparallel_view"], 1);
    }

    #[test]
    fn distinguish_test_only_paths_and_unrelated_views() {
        let rows = inventory(
            r#"
            use crate::mounts::View;
            // memory.parallel_view()
            fn run(_: &View) { println!("commit_parallel"); }
            #[cfg(all(test, unix))] mod fixtures {
                use trames_memory::parallel::View;
                fn setup() { memory.parallel_view(); }
            }
            #[cfg(any(test, target_os="none"))] fn resume() { memory.commit_parallel(); }
        "#,
        );
        assert_eq!(rows, Edges::from([("resume\tcommit_parallel".into(), 1)]));
    }

    #[test]
    fn fault_around_batch_retains_the_original_edge() {
        let old = inventory("fn fault() { v.try_admit_existing_hardware_page(); }");
        let batch = inventory("fn fault() { read.admit_existing_hardware_pages(); }");
        assert_eq!(old, batch);
        let both = inventory(
            "fn fault() { v.try_admit_existing_hardware_page(); read.admit_existing_hardware_pages(); }",
        );
        assert_eq!(differences(old, &both).len(), 1);
    }

    #[test]
    fn one_removed_caller_does_not_buy_a_different_one() {
        let old = inventory("fn old() { mm.parallel_view(); }");
        let more = inventory("fn old() { mm.parallel_view(); mm.parallel_view(); }");
        assert_eq!(differences(old.clone(), &more).len(), 1);
        let new = inventory("fn new() { mm.parallel_view(); }");
        assert_eq!(differences(old.clone(), &new).len(), 2);
        assert!(differences(old.clone(), &old).is_empty());
        assert_eq!(differences(Edges::new(), &new).len(), 1);
        assert!(differences(Edges::new(), &Edges::new()).is_empty());
    }

    #[test]
    fn prior_revision_allows_only_retirement() {
        let base = manifest("site\told\tView\t2\nsite\tsecond\tView\t1");
        check_reductions(&base, &manifest("site\told\tView\t1"));
        check_reductions(&base, &Edges::new());
        for change in ["site\told\tView\t3", "site\tnew\tView\t1"] {
            assert!(
                std::panic::catch_unwind(|| check_reductions(&base, &manifest(change))).is_err()
            );
        }
    }

    #[test]
    fn extracting_the_address_space_is_not_removing_parallel_state() {
        let before = state_fields("struct Memory { parallel_cache: Cache }");
        let after = state_fields("struct Original { parallel_cache: Cache }");
        assert_eq!(before, after);
        let duplicate = state_fields(
            "struct Memory { parallel_cache: Cache } struct Original { parallel_cache: Cache }",
        );
        assert_eq!(duplicate["Memory\tparallel_cache"], 2);
        assert_eq!(state_fields("struct Mm { parallel_cache: Cache }").len(), 1);
    }

    #[test]
    fn hardware_state_in_a_frozen_snapshot_is_debt() {
        let fields = state_fields("struct Snapshot{ hardware_generation:u64, pages: Index }");
        assert_eq!(
            fields,
            Edges::from([("Snapshot\thardware_generation".into(), 1)])
        );
        assert!(state_fields("#[cfg(test)] struct View { hardware: bool }").is_empty());
        let duplicate = state_fields(
            "struct Snapshot { mm: Arc<Mm>, original_identity: u64, ic_epoch: Arc<AtomicU64> }
             struct Anonymous { gate: Arc<Gate> } struct Users { admission: Arc<Gate> }",
        );
        assert_eq!(duplicate.len(), 5);
    }
}
