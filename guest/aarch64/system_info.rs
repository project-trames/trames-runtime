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

fn ram(root: &mut Root, info: &mut Snapshot) -> (usize, usize, usize) {
    // As in statfs, drop unlinked inodes after the last FD or mapping
    // has gone away before sampling either heap or shmem charges.
    root.reap_ram();
    let (total, free, private, cached, tables, shared) = memory::usage();
    info.total = total as u64;
    info.free = free as u64 & !4095;
    info.shared = root.shared_bytes() + shared as u64;
    (private, cached, tables)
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
            let (anon, cached, tables) = ram(root, &mut info);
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
                 Shmem: {:>17} kB\n\
                 PageTables: {:>12} kB\n",
                info.total / 1024,
                free,
                free,
                0,
                (info.shared + cached as u64) / 1024,
                0,
                0,
                0,
                anon / 1024,
                info.shared / 1024,
                tables / 1024
            )
        }
        _ => return None,
    };
    Some(text.into_bytes())
}

pub fn process_file(pid: u32, leaf: &[u8]) -> Result<Vec<u8>, u32> {
    use core::fmt::Write;
    let view = schedule::family::view(pid)?;
    let task = view.task;
    let name = task.name.split(|&c| c == 0).next().unwrap();
    let mut out = Vec::new();
    match leaf {
        b"comm" => {
            out.extend_from_slice(name);
            out.push(b'\n')
        }
        b"stat" => {
            out.extend_from_slice(format!("{pid} (").as_bytes());
            out.extend_from_slice(name);
            out.extend_from_slice(&[b')', b' ', view.state]);
            // Linux fields 4..52. No register addresses are exposed.
            use trames_kernel::usage::ticks;
            let (bytes, rss) = view.space.map(memory::footprint).unwrap_or_default();
            let mut fields = [0i64; 49];
            fields[0] = view.parent.into();
            fields[1] = view.group.into();
            fields[2] = view.session.into();
            fields[8 - 4] = -1;
            let own = view.usage.own;
            let kids = view.usage.children;
            fields[10 - 4] = own.minor as i64;
            fields[11 - 4] = kids.minor as i64;
            fields[12 - 4] = own.major as i64;
            fields[13 - 4] = kids.major as i64;
            fields[14 - 4] = ticks(own.user()) as i64;
            fields[15 - 4] = ticks(own.system) as i64;
            fields[16 - 4] = ticks(kids.user()) as i64;
            fields[17 - 4] = ticks(kids.system) as i64;
            fields[18 - 4] = (20 + task.nice).into();
            fields[19 - 4] = task.nice.into();
            fields[20 - 4] = view.threads.into();
            fields[22 - 4] = view.start as i64;
            fields[23 - 4] = bytes as i64;
            fields[24 - 4] = rss as i64;
            fields[38 - 4] = 17;
            fields[41 - 4] = task.policy.into();
            fields[52 - 4] = view.exit.into();
            let mut tail = alloc::string::String::new();
            for v in fields {
                write!(tail, " {v}").unwrap()
            }
            out.extend_from_slice(tail.as_bytes());
            out.push(b'\n');
        }
        b"status" => {
            out.extend_from_slice(b"Name:\t");
            for &b in name {
                match b {
                    b'\n' => out.extend_from_slice(b"\\n"),
                    b'\\' => out.extend_from_slice(b"\\\\"),
                    _ => out.push(b),
                }
            }
            let state = match view.state {
                b'T' => "T (stopped)",
                b'Z' => "Z (zombie)",
                b'S' => "S (sleeping)",
                _ => "R (running)",
            };
            let mut text = format!(
                "\nState:\t{state}\nTgid:\t{pid}\nNgid:\t0\nPid:\t{pid}\nPPid:\t{}\nTracerPid:\t0\n",
                view.parent
            );
            for (kind, [a, b, c, d]) in [("Uid", task.uid), ("Gid", task.gid)] {
                writeln!(text, "{kind}:\t{a}\t{b}\t{c}\t{d}").unwrap()
            }
            text.push_str("Groups:\t");
            for g in task.groups {
                write!(text, "{g} ").unwrap()
            }
            writeln!(
                text,
                "\nNStgid:\t{pid}\nNSpid:\t{pid}\nNSpgid:\t{}\nNSsid:\t{}",
                view.group, view.session
            )
            .unwrap();
            if let Some(id) = view.space {
                let (bytes, rss) = memory::footprint(id);
                writeln!(text, "VmSize:\t{} kB\nVmRSS:\t{} kB", bytes / 1024, rss * 4).unwrap();
                writeln!(text, "VmHWM:\t{} kB", memory::peak(id) / 1024).unwrap();
                writeln!(text, "VmPTE:\t{} kB", memory::page_table_kb(id)).unwrap();
            }
            writeln!(
                text,
                "Threads:\t{}\nSigBlk:\t{:016x}",
                view.threads, task.mask
            )
            .unwrap();
            for (kind, bits) in ["Inh", "Prm", "Eff", "Bnd", "Amb"]
                .into_iter()
                .zip(task.caps)
            {
                writeln!(text, "Cap{kind}:\t{bits:016x}").unwrap()
            }
            writeln!(
                text,
                "NoNewPrivs:\t{}\nSeccomp:\t{}\nSeccomp_filters:\t{}\nCpus_allowed:\t1\nCpus_allowed_list:\t0",
                u8::from(task.nnp), task.seccomp.0, task.seccomp.1
            )
            .unwrap();
            writeln!(
                text,
                "voluntary_ctxt_switches:\t{}\nnonvoluntary_ctxt_switches:\t{}",
                view.switches.0, view.switches.1
            )
            .unwrap();
            out.extend_from_slice(text.as_bytes());
        }
        _ => return Err(2),
    }
    Ok(out)
}
