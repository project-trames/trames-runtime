// SPDX-License-Identifier: GPL-3.0-or-later
//! Aggregate statistics of the dynamic Guest. Storage and clock reads
//! use the same in-VM sources for sysinfo and the generated proc files.
use crate::{memory, root::Root, schedule, smp, time};
use alloc::{format, vec::Vec};
use core::{cell::Cell, time::Duration};
use trames_kernel::system_info::{Load, Snapshot, SIZE, UNIT};

struct Observer {
    idle: Cell<Duration>,
    load: Cell<Option<Load>>,
}
// SAFETY: only the dynamic launch CPU accesses these fields with IRQs
// masked. No borrow is held across WFI, a task switch or a user copy.
unsafe impl Sync for Observer {}
static STATS: Observer = Observer {
    idle: Cell::new(Duration::ZERO),
    load: Cell::new(None),
};

pub fn idle() {
    let before = time::monotonic();
    smp::sleep();
    let elapsed = time::monotonic().saturating_sub(before);
    STATS.idle.set(STATS.idle.get().saturating_add(elapsed));
}

fn tasks() -> (Snapshot, usize, u32) {
    let (tasks, running, latest) = schedule::statistics();
    let uptime = time::monotonic();
    let mut sample = STATS.load.get().unwrap_or_default();
    let load = sample.sample(uptime.as_secs(), running as u16);
    STATS.load.set(Some(sample));
    (
        Snapshot {
            uptime,
            load,
            tasks,
            ..Snapshot::default()
        },
        running,
        latest,
    )
}

fn ram(root: &mut Root, info: &mut Snapshot) -> (usize, usize) {
    // As in statfs, drop unlinked inodes after the last FD or mapping
    // has gone away before sampling either heap or shmem charges.
    root.reap_ram();
    let (total, free, private, cached) = memory::usage();
    info.total = total as u64;
    info.free = free as u64 & !4095;
    info.shared = root.shared_bytes();
    (private, cached)
}

pub fn sysinfo(root: &mut Root, at: u64) -> Result<u64, u32> {
    memory::check_store(at, SIZE)?;
    let (mut info, _, _) = tasks();
    ram(root, &mut info);
    memory::store(at, &info.encode())?;
    Ok(0)
}

pub fn proc_file(root: &mut Root, id: usize) -> Option<Vec<u8>> {
    let text = match root.node(id).name {
        b"/proc/uptime" => {
            let now = time::monotonic();
            let idle = STATS.idle.get();
            format!(
                "{}.{:02} {}.{:02}\n",
                now.as_secs(),
                now.subsec_millis() / 10,
                idle.as_secs(),
                idle.subsec_millis() / 10
            )
        }
        b"/proc/loadavg" => {
            let (info, running, latest) = tasks();
            let [a, b, c] = info.load.map(|n| (n * 100 + UNIT / 2) / UNIT);
            format!(
                "{}.{:02} {}.{:02} {}.{:02} {}/{} {}\n",
                a / 100,
                a % 100,
                b / 100,
                b % 100,
                c / 100,
                c % 100,
                running,
                info.tasks,
                latest
            )
        }
        b"/proc/meminfo" => {
            let mut info = Snapshot::default();
            let (anon, cached) = ram(root, &mut info);
            let free = info.free / 1024;
            // No swap or reclaimable LRU in this profile. Pinned shmem
            // already belongs to the occupied file or allocator pools.
            format!(
                "MemTotal: {:>14} kB\n\
                 MemFree: {:>15} kB\n\
                 MemAvailable: {:>10} kB\n\
                 Buffers: {:>15} kB\n\
                 Cached: {:>16} kB\n\
                 SwapCached: {:>12} kB\n\
                 SwapTotal: {:>13} kB\n\
                 SwapFree: {:>14} kB\n\
                 AnonPages: {:>13} kB\n\
                 Shmem: {:>17} kB\n",
                info.total / 1024,
                free,
                free,
                0,
                (info.shared + cached as u64) / 1024,
                0,
                0,
                0,
                anon / 1024,
                info.shared / 1024
            )
        }
        _ => return None,
    };
    Some(text.into_bytes())
}
