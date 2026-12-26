// SPDX-License-Identifier: GPL-3.0-or-later
//! Small procfs snapshots for the shell's own process namespace.
use super::{Fs, DIR, MAX_BYTES, MAX_NODES, REG};
use crate::{memory::Budget, ticks, Result, Task};
use std::collections::VecDeque;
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
        if self.nodes.len() + 3 <= MAX_NODES && self.create(&base, DIR | 0o555).is_ok() {
            for leaf in ["cmdline", "stat"] {
                let _ = self.create(&format!("{base}/{leaf}"), REG | 0o444);
            }
        }
    }
    pub fn remove_pid(&mut self, pid: u32) {
        let base = format!("/proc/{pid}");
        self.nodes.remove(&format!("{base}/cmdline"));
        self.nodes.remove(&format!("{base}/stat"));
        self.nodes.remove(&base);
    }
    fn snapshot(&mut self, path: &str, bytes: &[u8]) -> Result<()> {
        self.nodes.remove(path);
        self.add(path, REG | 0o444, bytes)?;
        Ok(())
    }
    pub fn refresh_proc(
        &mut self,
        path: &str,
        caller: &Task,
        others: &VecDeque<Task>,
        budget: &Budget,
    ) -> Result<()> {
        let tasks = || std::iter::once(caller).chain(others.iter());
        match path {
            "/proc" => {
                for key in ["meminfo", "uptime"] {
                    self.refresh_proc(&format!("/proc/{key}"), caller, others, budget)?;
                }
            }
            "/proc/meminfo" => {
                let free = budget.available() / 1024;
                let meminfo = format!("MemTotal: 65536 kB\nMemFree: {free} kB\nMemAvailable: {free} kB\nBuffers: 0 kB\nCached: 0 kB\nSwapTotal: 0 kB\nSwapFree: 0 kB\n");
                self.snapshot(path, meminfo.as_bytes())?;
            }
            "/proc/uptime" => self.snapshot(
                path,
                format!("{:.2} 0.00\n", ticks() as f64 / 1e9).as_bytes(),
            )?,
            _ => {
                let Some((id, leaf)) = path.strip_prefix("/proc/").and_then(|p| p.split_once('/'))
                else {
                    return Ok(());
                };
                let Some(t) = tasks().find(|t| {
                    if id == "self" {
                        t.pid == caller.pid
                    } else {
                        Some(t.pid) == id.parse().ok()
                    }
                }) else {
                    return Ok(());
                };
                match leaf {
                    "cmdline" => self.snapshot(path, &t.cmdline)?,
                    "stat" => {
                        let first = t.cmdline.split(|b| *b == 0).next().unwrap_or_default();
                        let name = String::from_utf8_lossy(
                            first.rsplit(|b| *b == b'/').next().unwrap_or_default(),
                        );
                        let state = if t.pending.is_some() { "S" } else { "R" };
                        let stat = format!(
                            "{} ({}) {} {} {} 1 0 {} 0 0 0 0 0 {} 0 0 0 20 0 1 0 0 0 0{}\n",
                            t.pid,
                            name,
                            state,
                            t.parent,
                            t.group,
                            caller.group,
                            t.cpu_ns / 10_000_000,
                            " 0".repeat(28)
                        );
                        self.snapshot(path, stat.as_bytes())?;
                    }
                    _ => {}
                }
            }
        }
        Ok(())
    }
}
