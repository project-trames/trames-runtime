// SPDX-License-Identifier: GPL-3.0-or-later
//! Small procfs snapshots for the shell's own process namespace.
use super::{Fs, DIR, LINK, MAX_BYTES, MAX_NODES, REG};
use crate::{
    load,
    memory::{Space, RAM_BYTES},
    Result, Session, Task, NS_PER_TICK,
};
use std::time::Duration;
use trames_kernel_files::statfs;

impl Fs {
    pub fn statfs(&self) -> [u8; statfs::SIZE] {
        statfs::Capacity {
            bytes: MAX_BYTES as u64,
            available: (MAX_BYTES - self.disk.size.get()) as u64,
            nodes: MAX_NODES as u64,
            free_nodes: (MAX_NODES - self.nodes.len()) as u64,
        }
        .encode(statfs::TMPFS, 1, 32)
    }
    // Publish PID paths at fork so a direct open works before the first
    // readdir("/proc"). A full RAM disk must still allow forking e.g. rm.
    pub fn add_pid(&mut self, pid: u32) {
        let base = format!("/proc/{pid}");
        if self.nodes.len() + 6 <= MAX_NODES && self.create(&base, DIR | 0o555).is_ok() {
            for leaf in ["cmdline", "stat", "smaps"] {
                let _ = self.create(&format!("{base}/{leaf}"), REG | 0o444);
            }
            // One thread per process. The leader exposes the same proc files.
            let _ = self.create(&format!("{base}/task"), DIR | 0o555);
            let _ = self.add(&format!("{base}/task/{pid}"), LINK | 0o777, b"..");
        }
    }
    pub fn remove_pid(&mut self, pid: u32) {
        let base = format!("/proc/{pid}");
        self.nodes.remove(&format!("{base}/task/{pid}"));
        self.nodes.remove(&format!("{base}/task"));
        self.nodes.remove(&format!("{base}/smaps"));
        self.nodes.remove(&format!("{base}/cmdline"));
        self.nodes.remove(&format!("{base}/stat"));
        self.nodes.remove(&base);
    }
    fn snapshot(&mut self, path: &str, bytes: &[u8]) -> Result<()> {
        self.nodes.remove(path);
        self.add(path, REG | 0o444, bytes)?;
        Ok(())
    }
}

impl Session {
    pub fn refresh_proc(&mut self, path: &str, caller: &Task) -> Result<()> {
        let tasks = || std::iter::once(caller).chain(self.tasks.iter());
        let running = || 1 + self.tasks.iter().filter(|t| t.pending.is_none()).count();
        let a = &self.accounting;
        let elapsed = a.elapsed();
        let idle = elapsed.saturating_sub(a.busy_ns);
        let text = match path {
            "/proc/stat" => {
                let user = a.busy_ns / NS_PER_TICK;
                let idle = idle / NS_PER_TICK;
                let counters = format!("{user} 0 0 {idle} 0 0 0 0 0 0");
                format!("cpu  {counters}\ncpu0 {counters}\nintr 0\nctxt {}\nbtime {}\n\
                    processes {}\nprocs_running {}\nprocs_blocked 0\nsoftirq 0 0 0 0 0 0 0 0 0 0 0\n",
                    a.switches, a.boot_seconds, self.next - 1, running())
            }
            "/proc/loadavg" => load::loadavg(
                a.load.values(),
                running(),
                self.tasks.len() + 1,
                self.next - 1,
            ),
            "/proc/meminfo" => {
                let total = RAM_BYTES / 1024;
                let free = self.template.budget().available() / 1024;
                let [mapped, anon] = Space::resident_kib(tasks().map(|t| &t.mem));
                format!(
                    "MemTotal: {total} kB\nMemFree: {free} kB\nMemAvailable: {free} kB\n\
                    Buffers: 0 kB\nCached: 0 kB\nSwapTotal: 0 kB\nSwapFree: 0 kB\n\
                    AnonPages: {anon} kB\nMapped: {mapped} kB\n"
                )
            }
            "/proc/uptime" => {
                load::uptime(Duration::from_nanos(elapsed), Duration::from_nanos(idle))
            }
            _ => {
                let Some((id, leaf)) = path.strip_prefix("/proc/").and_then(|p| p.split_once('/'))
                else {
                    return Ok(());
                };
                let pid = if id == "self" {
                    Some(caller.pid)
                } else {
                    id.parse().ok()
                };
                let Some(t) = tasks().find(|t| Some(t.pid) == pid) else {
                    return Ok(());
                };
                match leaf {
                    "cmdline" => return self.fs.snapshot(path, &t.cmdline),
                    "smaps" => t.mem.smaps(),
                    "stat" => {
                        let first = t.cmdline.split(|b| *b == 0).next().unwrap_or_default();
                        let name = String::from_utf8_lossy(
                            first.rsplit(|b| *b == b'/').next().unwrap_or_default(),
                        );
                        let state = if t.pending.is_some() { "S" } else { "R" };
                        let (vsize, rss) = t.mem.usage();
                        let start = t.start_ticks;
                        let user = t.cpu_ns / NS_PER_TICK;
                        // /proc/PID/stat fields 14 and 22–24, followed by 28
                        // remaining fields through exit_code (52).
                        format!("{} ({name}) {state} {} {} 1 0 {} 0 0 0 0 0 {user} 0 0 0 20 0 1 0 {start} {vsize} {rss}{}\n",
                            t.pid, t.parent, t.group, self.tty.line.foreground, " 0".repeat(28))
                    }
                    _ => return Ok(()),
                }
            }
        };
        self.fs.snapshot(path, text.as_bytes())
    }
}
