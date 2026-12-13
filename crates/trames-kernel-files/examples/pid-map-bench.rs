// SPDX-License-Identifier: GPL-3.0-or-later
//! One nested namespace, no host locks or task construction. Compare the
//! previous forward map + scan with the common core under the same ID stream.
use std::{
    collections::BTreeMap,
    hint::black_box,
    sync::{Arc, Weak},
    time::Instant,
};
use trames_kernel_files::pid::{publish, Numbers, State};

const OPS: u32 = 16384;
const ROUNDS: usize = 11;

#[derive(Default)]
struct Scan(BTreeMap<u32, (u32, Weak<u32>)>);
#[derive(Default)]
struct Indexed {
    root: State,
    child: State,
    direct: Numbers<u32>,
    nested: Numbers<u32>,
}

trait Map: Default {
    fn add(&mut self, local: u32, owner: Arc<u32>);
    fn remove(&mut self, owner: &Arc<u32>);
    fn lookup(&self, local: u32) -> Option<u32>;
}

impl Map for Scan {
    fn add(&mut self, local: u32, owner: Arc<u32>) {
        self.0.insert(*owner, (local, Arc::downgrade(&owner)));
    }
    fn remove(&mut self, owner: &Arc<u32>) {
        if self
            .0
            .get(owner.as_ref())
            .is_some_and(|(id, weak)| *id != 1 && core::ptr::eq(weak.as_ptr(), owner.as_ref()))
        {
            self.0.remove(owner.as_ref());
        }
    }
    fn lookup(&self, local: u32) -> Option<u32> {
        self.0
            .iter()
            .find(|(_, entry)| entry.0 == local)
            .map(|(g, _)| *g)
    }
}

impl Map for Indexed {
    fn add(&mut self, _: u32, owner: Arc<u32>) {
        let mut path = [
            (&self.root, &mut self.direct),
            (&self.child, &mut self.nested),
        ];
        publish(&mut path, *owner, || Ok(owner)).unwrap();
    }
    fn remove(&mut self, owner: &Arc<u32>) {
        self.nested.retire(**owner, owner);
    }
    fn lookup(&self, local: u32) -> Option<u32> {
        self.nested.global(local)
    }
}

fn sample<M: Map>(live: u32, owners: &[Arc<u32>]) -> [f64; 2] {
    let mut map = M::default();
    for i in 1..=live {
        map.add(i, owners[i as usize].clone());
    }
    let start = Instant::now();
    let mut sum = 0u64;
    for i in 0..OPS {
        let local = 1 + (i.wrapping_mul(2654435761) & (live - 1));
        sum += black_box(map.lookup(black_box(local))).unwrap() as u64;
    }
    let read = start.elapsed();
    assert_eq!(sum, u64::from(OPS) * u64::from(live + 1));
    let start = Instant::now();
    for i in 0..OPS {
        map.remove(&owners[(i + 2) as usize]);
        let local = i + live + 1;
        map.add(local, owners[local as usize].clone());
    }
    let churn = start.elapsed();
    assert_eq!(map.lookup(1), Some(2));
    assert_eq!(map.lookup(OPS + 1), None);
    assert_eq!(map.lookup(OPS + live), Some(2 * (OPS + live)));
    [read, churn].map(|d| d.as_secs_f64() * 1e9 / OPS as f64)
}

fn main() {
    let owners: Vec<_> = (0..=OPS + 4096).map(|i| Arc::new(i * 2)).collect();
    println!("live scan_ns indexed_ns scan_replace_ns indexed_replace_ns");
    for live in [8, 64, 512, 4096] {
        let mut samples = [[0.; ROUNDS]; 4];
        for i in 0..=ROUNDS {
            let scan = || sample::<Scan>(live, &owners);
            let index = || sample::<Indexed>(live, &owners);
            let ([old, old_write], [new, new_write]) = if i % 2 == 0 {
                (scan(), index())
            } else {
                let result = index();
                (scan(), result)
            };
            if i > 0 {
                for (column, value) in samples.iter_mut().zip([old, new, old_write, new_write]) {
                    column[i - 1] = value;
                }
            }
        }
        let [a, b, c, d] = samples.map(|mut s| {
            s.sort_by(f64::total_cmp);
            s[ROUNDS / 2]
        });
        println!("{live} {a:.1} {b:.1} {c:.1} {d:.1}");
    }
}
