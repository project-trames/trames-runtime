// SPDX-License-Identifier: GPL-3.0-or-later
//! rustc --edition=2021 -O tests/perf/pause-dependencies.rs -o target/deps
//! Compare closure queries with the repeated scan in d98c9cd0. Measure layout replacement separately.
//! Exclude backend interruption and checkpoint work.
extern crate alloc;
#[path = "../../crates/trames-kernel/src/execution/dependencies.rs"]
mod dependencies;
use dependencies::Dependencies;
use std::{
    collections::{BTreeMap, BTreeSet},
    hint::black_box,
    time::Instant,
};

type Keys = BTreeSet<(u8, u64)>;
fn scan(entries: &BTreeMap<u64, Keys>, mut ids: BTreeSet<u64>) -> BTreeSet<u64> {
    let mut keys: BTreeSet<_> = ids
        .iter()
        .flat_map(|id| entries[id].iter().copied())
        .collect();
    loop {
        let mut changed = false;
        for (&id, entry) in entries {
            if !ids.contains(&id) && entry.iter().any(|key| keys.contains(key)) {
                ids.insert(id);
                keys.extend(entry.iter().copied());
                changed = true;
            }
        }
        if !changed {
            return ids;
        }
    }
}

fn main() {
    maintenance();
    println!("graph domains reached scan_ns indexed_ns");
    for (name, n) in [
        ("single", 1),
        ("isolated", 4096),
        ("wide", 1),
        ("unrelated", 2),
        ("common", 2),
        ("pair", 4096),
        ("star", 4096),
        ("forward", 512),
        ("reverse", 512),
    ] {
        let mut entries = BTreeMap::new();
        let mut deps = Dependencies::default();
        for id in 0..n {
            let keys = match name {
                "wide" | "common" => (0..1024).map(|i| (1, i)).collect(),
                "unrelated" => (0..1024).map(|i| (1, i + id * 1024)).collect(),
                "pair" if id < 2 => Keys::from([(0, 1)]),
                "star" => Keys::from([(1, 1)]),
                "forward" | "reverse" => Keys::from([(1, id), (1, id + 1)]),
                _ => Keys::new(),
            };
            deps.replace(id, keys.clone());
            assert_eq!(deps.isolated(id), keys.is_empty());
            entries.insert(id, keys);
        }
        let seed = BTreeSet::from([if name == "reverse" { n - 1 } else { 0 }]);
        let expected = scan(&entries, seed.clone());
        let mut samples = [Vec::new(), Vec::new()];
        let repeat = match name {
            "single" => 1000,
            "reverse" | "forward" | "star" => 1,
            _ => 100,
        };
        for turn in 0..16 {
            for mode in [turn % 2, 1 - turn % 2] {
                let start = Instant::now();
                for _ in 0..repeat {
                    let ids = black_box(seed.clone());
                    let result = if mode == 0 {
                        scan(&entries, ids)
                    } else {
                        deps.closure(ids)
                    };
                    black_box(result);
                }
                let time = start.elapsed().as_nanos() / repeat;
                if turn != 0 {
                    samples[mode].push(time);
                }
            }
        }
        assert_eq!(deps.closure(seed), expected);
        for values in &mut samples {
            values.sort_unstable();
        }
        println!(
            "{name} {n} {} {} {}",
            expected.len(),
            samples[0][7],
            samples[1][7]
        );
    }
}

// Include materializing the new key set, replacing the old one and
// freeing it. Both exclude the common lookup of the scheduler entry.
fn maintenance() {
    println!("keys updates scan_ns indexed_ns");
    for (n, change) in [
        (0, false),
        (2, false),
        (2, true),
        (1024, false),
        (1024, true),
    ] {
        let mut indexed = Dependencies::default();
        let make = |step: usize| {
            (0..n)
                .map(|k| (1, k + u64::from(change && step % 2 == 1)))
                .collect::<Keys>()
        };
        let mut old = make(0);
        indexed.replace(0, make(0));
        let repeat = if n > 2 { 100 } else { 10000 };
        let mut samples = [Vec::new(), Vec::new()];
        for turn in 0..16 {
            for mode in [turn % 2, 1 - turn % 2] {
                let start = Instant::now();
                for step in 0..repeat {
                    let keys = black_box(make(step));
                    if mode == 0 {
                        *black_box(&mut old) = keys;
                    } else {
                        indexed.replace(black_box(0), keys);
                    }
                }
                let ns = start.elapsed().as_nanos() / repeat as u128;
                if turn != 0 {
                    samples[mode].push(ns);
                }
            }
        }
        black_box(&old);
        black_box(&indexed);
        for values in &mut samples {
            values.sort_unstable();
        }
        println!("{n} {change} {} {}", samples[0][7], samples[1][7]);
    }
}
