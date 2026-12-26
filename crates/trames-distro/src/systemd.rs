// SPDX-License-Identifier: GPL-3.0-or-later
//! Shared userspace-container boot policy; no host kernel or hot-path proxy.
extern crate alloc;
use self::alloc::{boxed::Box, format, rc::Rc, string::String, sync::Arc};
use trames_vfs::{LocalSocket, Vfs, AT_FDCWD};
type Result<T> = core::result::Result<T, Box<dyn core::error::Error>>;
fn directory(vfs: &mut Vfs, path: &[u8], mode: u32) -> Result<()> {
    vfs.mkdir_at(AT_FDCWD, path, mode)?;
    Ok(())
}
pub fn file(vfs: &mut Vfs, path: &[u8], bytes: &[u8]) -> Result<()> {
    let fd = vfs.open_at(AT_FDCWD, path, 0xc1, 0o644)?;
    let mut remaining = bytes;
    while !remaining.is_empty() {
        let n = vfs.write(fd, remaining)?;
        remaining = &remaining[n..];
    }
    vfs.close(fd)?;
    Ok(())
}
fn bind(vfs: &mut Vfs, source: &[u8], destination: &[u8]) -> Result<()> {
    let fd = vfs.open_at(AT_FDCWD, destination, 0x42, 0o600)?;
    vfs.close(fd)?;
    vfs.mount(Some(source), destination, None, 4096, None)?;
    Ok(())
}

/// The same distribution target for all product-managed container boots.
#[cfg(not(target_os = "none"))]
pub fn manager_argv() -> Vec<String> {
    [
        "/usr/lib/systemd/systemd",
        "--system",
        "--unit=multi-user.target",
    ]
    .map(String::from)
    .into()
}

/// PID 1 can manage either the entire virtual machine or a container
/// whose parent owns the login session. Both use the same kernel objects.
#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Deployment {
    Container,
    Machine,
}

/// Match systemd's container interface using only guest VFS objects. /run and
/// /dev are per boot; no host mount, device or shutdown operation is involved.
#[cfg(not(target_os = "none"))]
pub fn prepare(vfs: &mut Vfs) -> Result<Monitor> {
    // Use the same cached physical RAM capacity as the in-memory VFS,
    // even when the persistent root has a separate disk quota.
    let bytes = trames_vfs::StorageLimits::memory().file_bytes as usize;
    prepare_with_memory(vfs, bytes)
}

/// Prepare a container with an explicit physical memory budget.
#[cfg(not(target_os = "none"))]
pub fn prepare_with_memory(vfs: &mut Vfs, memory_limit: usize) -> Result<Monitor> {
    prepare_for(vfs, memory_limit, Deployment::Container)
}

/// Seed the same physical capacity that Session will expose to PID 1.
/// Linux reports zero blocks for explicitly unlimited tmpfs. Use the
/// normal memory-derived defaults for the boot mounts, including /run.
pub fn prepare_for(vfs: &mut Vfs, memory_limit: usize, deployment: Deployment) -> Result<Monitor> {
    if vfs.open_executable(b"/usr/lib/systemd/systemd").is_err() {
        return Err(
            "systemd executable is missing; prepare the image or use env configure NAME --init systemd"
                .into(),
        );
    }
    // Seed pseudo mounts before loading PID 1; the scheduler publishes live
    // process and memory metadata on entry.
    vfs.set_runtime_info(
        1,
        trames_vfs::RuntimeInfo {
            memory_limit,
            ..Default::default()
        },
    );
    vfs.enable_terminal()?;
    vfs.mount(
        Some(b"tmpfs"),
        b"/run",
        Some(b"tmpfs"),
        2 | 4,
        Some(b"mode=755"),
    )?;
    bind(vfs, b"/dev/pts/0", b"/run/console")?;
    vfs.mount(
        Some(b"tmpfs"),
        b"/dev",
        Some(b"tmpfs"),
        2,
        Some(b"mode=755"),
    )?;
    // The boot tmpfs hides the shell-mode pseudo nodes. Recreate the same
    // guest-only device providers before PID 1 starts.
    directory(vfs, b"/dev/net", 0o755)?;
    let umask = vfs.set_umask(0);
    for (name, major, minor) in [
        ("null", 1, 3),
        ("zero", 1, 5),
        ("full", 1, 7),
        ("random", 1, 8),
        ("urandom", 1, 9),
        ("tty", 5, 0),
        ("fuse", 10, 229),
        ("net/tun", 10, 200),
    ] {
        vfs.mknod_at(
            AT_FDCWD,
            format!("/dev/{name}").as_bytes(),
            0o20666,
            major * 256 + minor,
        )?;
    }
    vfs.set_umask(umask);
    bind(vfs, b"/run/console", b"/dev/console")?;
    // The final bind has its own mount reference. Retire the staging
    // alias before PID 1 enumerates mounts and creates shutdown jobs.
    vfs.umount(b"/run/console", 0)?;
    vfs.unlink_at(AT_FDCWD, b"/run/console", false)?;
    directory(vfs, b"/dev/pts", 0o755)?;
    directory(vfs, b"/dev/shm", 0o1777)?;
    vfs.mount(
        Some(b"devpts"),
        b"/dev/pts",
        Some(b"devpts"),
        2 | 8,
        Some(b"newinstance,mode=620,ptmxmode=666"),
    )?;
    vfs.symlink_at(b"pts/ptmx", AT_FDCWD, b"/dev/ptmx")?;
    vfs.symlink_at(b"/proc/self/fd", AT_FDCWD, b"/dev/fd")?;
    vfs.mount(
        Some(b"tmpfs"),
        b"/dev/shm",
        Some(b"tmpfs"),
        2 | 4,
        Some(b"mode=1777"),
    )?;
    let readonly = u64::from(deployment == Deployment::Container);
    vfs.mount(None, b"/sys", None, 32 | readonly | 2 | 4 | 8, None)?;
    // No module loader exists in this kernel. Stock units observe
    // the real capability state, rather than requiring masks or edited units.
    let module = 1u64 << 16; // Linux CAP_SYS_MODULE
    vfs.credentials.caps.bounding &= !module;
    vfs.credentials.caps.permitted &= !module;
    vfs.credentials.caps.effective &= !module;
    for path in [
        b"/run/systemd".as_slice(),
        b"/run/systemd/system",
        b"/run/host",
    ] {
        directory(vfs, path, 0o755)?;
    }
    if deployment == Deployment::Container {
        directory(vfs, b"/run/systemd/system/console-getty.service.d", 0o755)?;
        directory(vfs, b"/run/systemd/system/systemd-logind.service.d", 0o755)?;
        // Like shell mode, the local owner gets a root console without a guest
        // password. Keep the original service's TTY, lifetime and restart policy.
        // The guest owns the transient /run mount. Inherit only desktop
        // variables supplied to PID 1, leaving headless boots unchanged.
        file(
            vfs,
            b"/run/systemd/system/console-getty.service.d/50-trames.conf",
            b"[Service]\nExecStart=\nExecStart=/bin/sh -l\n\
              Environment=HOME=/root TERM=xterm-256color LANG=C.UTF-8\n\
              PassEnvironment=XDG_RUNTIME_DIR WAYLAND_DISPLAY GDK_BACKEND QT_QPA_PLATFORM MOZ_ENABLE_WAYLAND MOZ_GTK_TITLEBAR_DECORATION\n",
        )?;
        // A skipped unit leaves D-Bus waiting for login1 to acquire its name
        // until the activation timeout. Mask only the activation alias in the
        // boot tmpfs so callers get an immediate failure.
        vfs.symlink_at(
            b"/dev/null",
            AT_FDCWD,
            b"/run/systemd/system/dbus-org.freedesktop.login1.service",
        )?;
        // The container's parent handles seats. A machine boot retains
        // the distribution's original login manager and console policy.
        file(
            vfs,
            b"/run/systemd/system/systemd-logind.service.d/50-trames.conf",
            b"[Unit]\nConditionVirtualization=!container\n",
        )?;
    }
    let fd = vfs.local_create(2 | trames_vfs::O_NONBLOCK | trames_vfs::O_CLOEXEC, 0)?;
    let socket = vfs.local_socket(fd)?.unwrap();
    socket.set_reuse(16, 1)?; // SO_PASSCRED: only PID 1 may announce boot readiness.
    vfs.local_bind(&socket, b"\x01\x00/run/host/notify\x00")?;
    // Retain the endpoint itself. PID 1 closes extra numeric FDs at startup.
    vfs.close(fd)?;
    // local_socket returns a fresh projection over the original shared
    // resource. Move that projection into the executor without an Rc.
    Ok(Monitor {
        socket: Rc::try_unwrap(socket).map_err(|_| trames_vfs::Errno(16))?,
        signals_ready: false,
        ready: false,
        shutdown_sent: false,
    })
}

pub struct Monitor {
    socket: LocalSocket,
    signals_ready: bool,
    ready: bool,
    shutdown_sent: bool,
}
impl Monitor {
    pub fn ready(&self) -> bool {
        self.ready
    }
    pub fn subscribe(&self, signal: &Arc<trames_vfs::IoSignal>) -> trames_vfs::IoSubscription {
        self.socket.subscribe(signal)
    }
    /// Drain the original nonblocking endpoint while guest executors continue.
    /// Returning a guest signal does not request a stopped scheduler callback.
    pub fn control(&mut self, stopping: bool) -> Result<Option<u32>> {
        while self.socket.poll(1) != 0 {
            let message = self.socket.recv(65536, 0x40)?;
            if message.credentials != Some([1, 0, 0]) {
                continue;
            }
            for field in message.data.split(|b| *b == b'\n') {
                if field == b"X_SYSTEMD_SIGNALS_LEVEL=2" {
                    self.signals_ready = true;
                }
                if field == b"READY=1" && !self.ready {
                    self.ready = true;
                    #[cfg(not(target_os = "none"))]
                    {
                        use std::io::IsTerminal;
                        eprintln!(
                            "trames: systemd ready{}",
                            if std::io::stdin().is_terminal() {
                                "\r"
                            } else {
                                ""
                            }
                        );
                    }
                }
            }
        }
        if stopping && self.signals_ready && !self.shutdown_sent {
            self.shutdown_sent = true;
            // Linux glibc SIGRTMIN (34) + 3 on AArch64/amd64. Never a host signal.
            return Ok(Some(37));
        }
        Ok(None)
    }
}

/// A new registry entry is a clone, even when restored from a backup. Give it
/// an independent machine identity without touching the source environment.
#[cfg(not(target_os = "none"))]
pub fn renew_identity(vfs: &mut Vfs) -> Result<()> {
    if vfs.stat_at(AT_FDCWD, b"/etc/machine-id").is_err() {
        return Ok(());
    }
    let mut random = [0u8; 16];
    crate::host_fs::random_bytes(&mut random)?;
    let identity = random
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect::<String>()
        + "\n";
    for path in [b"/etc/machine-id".as_slice(), b"/var/lib/dbus/machine-id"] {
        if vfs.stat_at(AT_FDCWD, path).is_ok() {
            let fd = vfs.open_at(AT_FDCWD, path, 0x201, 0)?;
            vfs.write(fd, identity.as_bytes())?;
            vfs.close(fd)?;
        }
    }
    vfs.sync()?;
    Ok(())
}

/// Seed older/minimal Linux images for D-Bus without replacing an existing ID.
/// Boot initialization only; no service or guest hot-path work is introduced.
pub fn ensure_machine_identity(vfs: &mut Vfs) -> Result<()> {
    match vfs.stat_at(AT_FDCWD, b"/etc/machine-id") {
        Ok(_) => return Ok(()),
        Err(trames_vfs::Errno(2)) => (),
        Err(error) => return Err(error.into()),
    }
    let mut random = [0u8; 16];
    #[cfg(target_os = "none")]
    trames_shared::entropy::fill(&mut random).map_err(|_| trames_vfs::Errno(5))?;
    #[cfg(not(target_os = "none"))]
    crate::host_fs::random_bytes(&mut random)?;
    let identity = random
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect::<String>()
        + "\n";
    // Use normal guest path traversal, including a rootfs with /etc linked to
    // another directory. The raw archive-import API does not follow aliases.
    match vfs.mkdir_at(AT_FDCWD, b"/etc", 0o755) {
        Ok(()) | Err(trames_vfs::Errno(17)) => (),
        Err(error) => return Err(error.into()),
    }
    file(vfs, b"/etc/machine-id", identity.as_bytes())?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    fn boot_vfs() -> Vfs {
        let mut vfs = Vfs::default();
        for path in [
            b"/usr".as_slice(),
            b"/usr/lib",
            b"/usr/lib/systemd",
            b"/run",
        ] {
            directory(&mut vfs, path, 0o755).unwrap();
        }
        vfs.import_executable(b"/usr/lib/systemd/systemd", vec![1])
            .unwrap();
        vfs
    }
    #[test]
    fn machine_retains_vendor_login_and_console_policy() {
        for deployment in [Deployment::Machine, Deployment::Container] {
            let mut vfs = boot_vfs();
            let _monitor = prepare_for(&mut vfs, 768 << 20, deployment).unwrap();
            for path in [
                b"/run/systemd/system/console-getty.service.d/50-trames.conf".as_slice(),
                b"/run/systemd/system/systemd-logind.service.d/50-trames.conf",
            ] {
                assert_eq!(
                    vfs.stat_at(AT_FDCWD, path).is_ok(),
                    deployment == Deployment::Container
                );
            }
            let alias = b"/run/systemd/system/dbus-org.freedesktop.login1.service";
            let target = vfs.readlink_at(AT_FDCWD, alias);
            match deployment {
                Deployment::Container => assert_eq!(target.unwrap(), b"/dev/null"),
                Deployment::Machine => assert_eq!(target.unwrap_err(), trames_vfs::Errno(2)),
            }
            assert!(vfs.stat_at(AT_FDCWD, b"/dev/console").is_ok());
        }
    }
    #[test]
    fn boot_tmpfs_keeps_guest_fuse_and_tun() {
        let mut vfs = boot_vfs();
        let memory = (768 << 20) + 4096;
        let _monitor = prepare_for(&mut vfs, memory, Deployment::Container).unwrap();
        assert!(vfs.stat_at(AT_FDCWD, b"/run/console").is_err());
        let console = vfs.open_at(AT_FDCWD, b"/dev/console", 2, 0).unwrap();
        vfs.close(console).unwrap();
        for path in [b"/run/systemd".as_slice(), b"/dev", b"/dev/shm"] {
            let data = vfs.statfs_at(path).unwrap();
            let field = |offset| u64::from_le_bytes(data[offset..offset + 8].try_into().unwrap());
            let pages = (memory / 4096 / 2) as u64;
            assert_eq!(field(16), pages);
            assert_eq!(field(40), pages);
            assert!((1..=pages).contains(&field(32)));
        }
        let fuse = vfs.open_at(AT_FDCWD, b"/dev/fuse", 2, 0).unwrap();
        assert!(vfs.fuse_device(fuse).unwrap().is_some());
        vfs.close(fuse).unwrap();
        let tun = vfs.open_at(AT_FDCWD, b"/dev/net/tun", 2, 0).unwrap();
        assert!(vfs.tun_file(tun).unwrap().is_some());
        vfs.close(tun).unwrap();
    }
    #[test]
    fn original_notify_endpoint_authenticates_init_and_latches_one_shutdown() {
        let mut vfs = Vfs::default();
        let address = b"\x01\x00\x00trames-init-monitor";
        let receiver = vfs.local_create(2 | trames_vfs::O_NONBLOCK, 0).unwrap();
        let socket = vfs.local_socket(receiver).unwrap().unwrap();
        socket.set_reuse(16, 1).unwrap();
        vfs.local_bind(&socket, address).unwrap();
        vfs.close(receiver).unwrap(); // PID 1 may close all inherited FDs.
        let sender = vfs.local_create(2, 0).unwrap();
        let sender = vfs.local_socket(sender).unwrap().unwrap();
        let mut monitor = Monitor {
            socket: Rc::try_unwrap(socket).ok().unwrap(),
            signals_ready: false,
            ready: false,
            shutdown_sent: false,
        };
        let send = |bytes: &[u8], credentials| {
            vfs.local_send_credentials(
                &sender,
                bytes,
                0,
                Some(address),
                Default::default(),
                credentials,
            )
            .unwrap();
        };
        assert_eq!(monitor.control(true).unwrap(), None);
        for credentials in [[2, 0, 0], [1, 1000, 0], [1, 0, 1000]] {
            send(b"READY=1\nX_SYSTEMD_SIGNALS_LEVEL=2", credentials);
        }
        assert_eq!(monitor.control(true).unwrap(), None);
        assert!(!monitor.ready && !monitor.signals_ready && !monitor.shutdown_sent);
        send(b"READY=1", [1, 0, 0]);
        assert_eq!(monitor.control(true).unwrap(), None);
        assert!(monitor.ready && !monitor.signals_ready);
        send(b"X_SYSTEMD_SIGNALS_LEVEL=2\nREADY=1", [1, 0, 0]);
        assert_eq!(monitor.control(true).unwrap(), Some(37));
        assert!(monitor.shutdown_sent);
        send(b"X_SYSTEMD_SIGNALS_LEVEL=2\nREADY=1", [1, 0, 0]);
        assert_eq!(monitor.control(true).unwrap(), None);
        assert_eq!(monitor.control(false).unwrap(), None);
    }

    #[test]
    fn missing_machine_identity_is_seeded_once_and_existing_identity_is_preserved() {
        let mut vfs = Vfs::default();
        ensure_machine_identity(&mut vfs).unwrap();
        let mut first = Vec::new();
        vfs.export_writer(b"/etc/machine-id", &mut first).unwrap();
        assert_eq!(first.len(), 33);
        assert!(first[..32].iter().all(u8::is_ascii_hexdigit));
        ensure_machine_identity(&mut vfs).unwrap();
        let mut next = Vec::new();
        vfs.export_writer(b"/etc/machine-id", &mut next).unwrap();
        assert_eq!(first, next);
    }
    #[test]
    fn machine_identity_follows_a_linked_etc_directory() {
        let mut vfs = Vfs::default();
        vfs.import_file(b"/config/etc/existing", b"keep".to_vec())
            .unwrap();
        vfs.symlink_at(b"/config/etc", AT_FDCWD, b"/etc").unwrap();
        ensure_machine_identity(&mut vfs).unwrap();
        assert_eq!(vfs.readlink_at(AT_FDCWD, b"/etc").unwrap(), b"/config/etc");
        let fd = vfs
            .open_at(AT_FDCWD, b"/config/etc/machine-id", 0, 0)
            .unwrap();
        assert_eq!(vfs.read(fd, 64).unwrap().len(), 33);
        vfs.close(fd).unwrap();
    }
    #[test]
    fn imported_machine_identity_is_renewed_consistently() {
        let mut vfs = Vfs::default();
        vfs.import_file(
            b"/etc/machine-id",
            b"11111111111111111111111111111111\n".to_vec(),
        )
        .unwrap();
        vfs.import_file(
            b"/var/lib/dbus/machine-id",
            b"11111111111111111111111111111111\n".to_vec(),
        )
        .unwrap();
        renew_identity(&mut vfs).unwrap();
        let mut machine = Vec::new();
        vfs.export_writer(b"/etc/machine-id", &mut machine).unwrap();
        let mut bus = Vec::new();
        vfs.export_writer(b"/var/lib/dbus/machine-id", &mut bus)
            .unwrap();
        assert_eq!(machine, bus);
        assert_eq!(machine.len(), 33);
        assert!(machine[..32].iter().all(u8::is_ascii_hexdigit));
        assert_ne!(machine, b"11111111111111111111111111111111\n");
    }
}
