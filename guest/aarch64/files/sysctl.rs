// SPDX-License-Identifier: GPL-3.0-or-later
//! Dynamic EL1 instance policy. Each VM boots from a fresh data segment.
//! No host state, shared service or allocation on the admission path.
use super::{process, Root};
use alloc::{format, vec::Vec};
use core::sync::atomic::{AtomicU32, AtomicU64, Ordering::Relaxed};
use process::uts::Field;
use trames_kernel::files::{keyrings::Setting as KeySetting, pipe::quota};
use trames_kernel::{
    credentials::capabilities,
    files::{sysctl::unsigned, MAX_FDS, MIN_NR_OPEN},
};

static MAP_COUNT: AtomicU32 = AtomicU32::new(trames_kernel::regions::MapCount::DEFAULT);
pub(crate) fn max_map_count() -> usize {
    MAP_COUNT.load(Relaxed) as usize
}
static NR_OPEN: AtomicU32 = AtomicU32::new(super::DEFAULT_NR_OPEN);
static MOUNT_MAX: AtomicU32 = AtomicU32::new(trames_kernel::files::mount::DEFAULT_MOUNT_MAX);
pub(crate) fn mount_max() -> usize {
    MOUNT_MAX.load(Relaxed) as usize
}
static FILE_MAX: AtomicU64 = AtomicU64::new(i64::MAX as u64);
static FILES: AtomicU64 = AtomicU64::new(0);
static THREADS: AtomicU32 = AtomicU32::new(crate::memory::DEFAULT_THREADS);
static PID_MAX: AtomicU32 = AtomicU32::new(4194304);
static NET: trames_kernel::net::IpSettings = trames_kernel::net::IpSettings::new();
pub(super) fn listen_backlog(requested: u32) -> u32 {
    NET.listen_backlog(requested)
}
static DGRAM: AtomicU32 = AtomicU32::new(10);

pub(crate) fn nr_open() -> u32 {
    NR_OPEN.load(Relaxed)
}
pub(super) fn datagram_backlog() -> u32 {
    DGRAM.load(Relaxed)
}
pub(crate) fn threads_max() -> u64 {
    u64::from(THREADS.load(Relaxed))
}
pub(crate) fn task_allowed(live: usize, last: u32) -> bool {
    live < THREADS.load(Relaxed) as usize && last + 1 < PID_MAX.load(Relaxed)
}

// The single execution slot checks before creating objects. An accepted
// open already owns a Description before it can park on provider I/O.
// Duplicates, fork, SCM_RIGHTS and pending transfers share that charge.
pub(super) fn admit(n: u64) -> Result<(), u32> {
    if FILES.load(Relaxed) + n > FILE_MAX.load(Relaxed) && !process::sys_admin() {
        Err(23)
    } else {
        Ok(())
    }
}
pub(super) struct Charge;
impl Charge {
    pub(super) fn new() -> Self {
        FILES.fetch_add(1, Relaxed);
        Self
    }
}
impl Drop for Charge {
    fn drop(&mut self) {
        FILES.fetch_sub(1, Relaxed);
    }
}

#[derive(Clone, Copy)]
pub(crate) enum Setting {
    Uts(Field),
    Identifier { boot: bool },
    Entropy,
    Threshold,
    MinReseed,
    MountMax,
    MapCount,
    Pipe(quota::Setting),
    NrOpen,
    FileMax,
    FileNr,
    Threads,
    PidMax,
    LastCap,
    Keys(KeySetting),
    Somaxconn,
    Datagram,
}
impl Setting {
    pub(super) fn check_write(self, uid: u32) -> Result<(), u32> {
        if uid != 0
            || matches!(self,Self::Uts(field) if field.mutable().is_none())
            || matches!(
                self,
                Self::LastCap | Self::FileNr | Self::Identifier { .. } | Self::Entropy
            )
        {
            Err(13)
        } else {
            Ok(())
        }
    }
    pub(super) fn read(self, keys: &process::keys::Registry, pipes: &quota::Limits) -> Vec<u8> {
        let value = match self {
            Self::Uts(field) => return field.line(),
            Self::Identifier { boot } => return super::memory::entropy::identifier(boot).to_vec(),
            Self::Entropy | Self::Threshold => trames_kernel::entropy::BITS,
            Self::MinReseed => 60,
            Self::Pipe(setting) => return format!("{}\n", pipes.read(setting)).into_bytes(),
            Self::MapCount => MAP_COUNT.load(Relaxed),
            Self::MountMax => MOUNT_MAX.load(Relaxed),
            Self::NrOpen => nr_open(),
            Self::FileMax => return format!("{}\n", FILE_MAX.load(Relaxed)).into_bytes(),
            Self::FileNr => {
                return format!("{}\t0\t{}\n", FILES.load(Relaxed), FILE_MAX.load(Relaxed))
                    .into_bytes()
            }
            Self::Threads => THREADS.load(Relaxed),
            Self::PidMax => PID_MAX.load(Relaxed),
            Self::LastCap => capabilities::LAST,
            Self::Keys(setting) => keys.read(setting),
            Self::Somaxconn => NET.get(trames_kernel::net::IpSysctl::Somaxconn) as u32,
            Self::Datagram => DGRAM.load(Relaxed),
        };
        format!("{value}\n").into_bytes()
    }
    pub(super) fn write(
        self,
        keys: &process::keys::Registry,
        pipes: &quota::Limits,
        bytes: &[u8],
        pos: u64,
    ) -> Result<usize, u32> {
        let (min, max) = match self {
            // Legacy tunables accept writes but do not reconfigure a seeded pool.
            Self::Threshold | Self::MinReseed => return Ok(bytes.len()),
            Self::Identifier { .. } | Self::Entropy => return Err(13),
            Self::Pipe(setting) => return pipes.write(setting, bytes, pos).map_err(|e| e.0),
            Self::MapCount => (0, i32::MAX as u64),
            Self::MountMax => (1, u32::MAX as u64),
            Self::NrOpen => (MIN_NR_OPEN as u64, MAX_FDS as u64),
            Self::FileMax => (0, i64::MAX as u64),
            Self::Threads => (1, (1 << 30) - 1),
            Self::PidMax => (301, 4194304),
            Self::Keys(setting) => return keys.write(setting, bytes, pos).map_err(|e| e.0),
            Self::Somaxconn => (0, i32::MAX as u64),
            Self::Datagram => (0, 1023),
            Self::FileNr | Self::LastCap | Self::Uts(_) => return Err(13),
        };
        let (value, n) = unsigned(bytes, pos, min, max).map_err(|e| e.0)?;
        if let Some(value) = value {
            match self {
                Self::MapCount => MAP_COUNT.store(value as u32, Relaxed),
                Self::MountMax => MOUNT_MAX.store(value as u32, Relaxed),
                Self::NrOpen => NR_OPEN.store(value as u32, Relaxed),
                Self::FileMax => FILE_MAX.store(value, Relaxed),
                Self::Threads => THREADS.store(value as u32, Relaxed),
                Self::PidMax => PID_MAX.store(value as u32, Relaxed),
                Self::Somaxconn => NET
                    .set(trames_kernel::net::IpSysctl::Somaxconn, value as i32)
                    .map_err(|e| e.0)?,
                Self::Datagram => DGRAM.store(value as u32, Relaxed),
                Self::Pipe(_)
                | Self::Keys(_)
                | Self::FileNr
                | Self::LastCap
                | Self::Uts(_)
                | Self::Threshold
                | Self::MinReseed
                | Self::Identifier { .. }
                | Self::Entropy => unreachable!(),
            }
        }
        Ok(n)
    }
}
impl Root {
    pub(crate) fn sysctl(&self, id: usize) -> Option<Setting> {
        let name = self.proc_sys_path(id)?;
        Some(match name {
            b"/proc/sys/vm/max_map_count" => Setting::MapCount,
            b"/proc/sys/fs/mount-max" => Setting::MountMax,
            b"/proc/sys/fs/nr_open" => Setting::NrOpen,
            b"/proc/sys/fs/file-max" => Setting::FileMax,
            b"/proc/sys/fs/file-nr" => Setting::FileNr,
            b"/proc/sys/kernel/random/boot_id" => Setting::Identifier { boot: true },
            b"/proc/sys/kernel/random/uuid" => Setting::Identifier { boot: false },
            b"/proc/sys/kernel/random/poolsize" | b"/proc/sys/kernel/random/entropy_avail" => {
                Setting::Entropy
            }
            b"/proc/sys/kernel/random/write_wakeup_threshold" => Setting::Threshold,
            b"/proc/sys/kernel/random/urandom_min_reseed_secs" => Setting::MinReseed,
            b"/proc/sys/kernel/hostname" => Setting::Uts(Field::Host),
            b"/proc/sys/kernel/domainname" => Setting::Uts(Field::Domain),
            b"/proc/sys/kernel/ostype" => Setting::Uts(Field::Type),
            b"/proc/sys/kernel/osrelease" => Setting::Uts(Field::Release),
            b"/proc/sys/kernel/version" => Setting::Uts(Field::Version),
            b"/proc/sys/kernel/threads-max" => Setting::Threads,
            b"/proc/sys/kernel/pid_max" => Setting::PidMax,
            b"/proc/sys/kernel/cap_last_cap" => Setting::LastCap,
            b"/proc/sys/net/core/somaxconn" => Setting::Somaxconn,
            b"/proc/sys/net/unix/max_dgram_qlen" => Setting::Datagram,
            _ => match KeySetting::at(name) {
                Some(setting) => Setting::Keys(setting),
                None => Setting::Pipe(quota::Setting::at(name)?),
            },
        })
    }
}
