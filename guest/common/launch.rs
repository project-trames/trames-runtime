// SPDX-License-Identifier: GPL-3.0-or-later
//! Immutable boot transport for an indexed filesystem, argv, envp and stdin.
//! Archive decoding stays outside the VM. Namespace policy and all file
//! creation are shared with the Hosted distributor in trames_vfs::rootfs.
#[path = "../../crates/trames-distro/src/shell_boot.rs"]
mod shell;
use super::{cpu, disk, init, systemd::Deployment};
use alloc::{boxed::Box, string::String, vec::Vec};
use trames_session::{Runtime, RuntimeOptions};
use trames_shared::io::Cursor;
use trames_vfs::{
    rootfs::{Entry, Index, Kind},
    Vfs, AT_FDCWD,
};

type Result<T> = core::result::Result<T, Box<dyn core::error::Error>>;
struct Input<'a>(&'a [u8]);
impl<'a> Input<'a> {
    fn take(&mut self, n: usize) -> Result<&'a [u8]> {
        let (part, rest) = self.0.split_at_checked(n).ok_or("short launch record")?;
        self.0 = rest;
        Ok(part)
    }
    fn word(&mut self) -> Result<u64> {
        Ok(u64::from_le_bytes(self.take(8)?.try_into()?))
    }
    fn bytes(&mut self) -> Result<&'a [u8]> {
        let len = self.word()?.try_into()?;
        self.take(len)
    }
    fn strings(&mut self) -> Result<Vec<String>> {
        let mut strings = Vec::new();
        for _ in 0..self.word()? {
            let bytes = self.bytes()?;
            if bytes.contains(&0) {
                return Err("NUL in launch string".into());
            }
            strings.push(core::str::from_utf8(bytes)?.into());
        }
        Ok(strings)
    }
    fn entry(&mut self, length: u64) -> Result<Entry> {
        let path = self.bytes()?.to_vec();
        let mode = self.word()?.try_into()?;
        let uid = self.word()?.try_into()?;
        let gid = self.word()?.try_into()?;
        let mtime = self.word()? as i64;
        let kind = match self.word()? {
            0 => Kind::Directory,
            1 => {
                let size = self.word()?;
                let offset = length - self.0.len() as u64;
                self.take(size.try_into()?)?;
                Kind::File { offset, size }
            }
            2 => Kind::Symlink(self.bytes()?.to_vec()),
            3 => Kind::Hardlink(self.bytes()?.to_vec()),
            4 => Kind::Device(self.word()?.try_into()?, self.word()?),
            _ => return Err("unknown archive entry".into()),
        };
        Ok(Entry {
            path,
            mode,
            uid,
            gid,
            mtime,
            kind,
        })
    }
}

pub(super) struct Launch {
    pub session: Runtime<cpu::User>,
    #[cfg(session_product)]
    pub process: Option<(trames_session::ProcessPolicy, bool)>,
    pub commands: Option<super::commands::Launch>,
    pub init: Option<alloc::sync::Arc<init::Driver>>,
    pub install: Option<trames_vfs::disk_provider::device::Remote>,
}

pub(super) fn load(
    transport: super::arena::BootInput<'_>,
    options: RuntimeOptions,
    output: &trames_linux::CapturedOutput,
) -> Result<Launch> {
    #[cfg(session_product)]
    if transport.bytes().starts_with(super::product::MAGIC) {
        return super::product::load(transport, options);
    }
    let image = transport.bytes();
    let existing = disk::present() && !disk::initialize();
    // V2 carries the deployment policy separately from the executable.
    // A binary name or environment variable alone cannot request a boot.
    let mut input = Input(image);
    // D3 is a foreground command on an existing, exclusively granted store.
    // Credentials are supplied by the owner of the environment, never by
    // argv or a variable inherited from the booted process.
    let mut login = None;
    let manager = existing && image.starts_with(b"TRAMESD5");
    let android = existing && image.starts_with(b"TRAMESD6");
    let resident = manager || android || (existing && image.starts_with(b"TRAMESD4"));
    if resident && !super::console::enabled() {
        return Err("resident launch requires private transport".into());
    }
    let deployment = match image.get(..8) {
        Some(magic) if magic == if existing { b"TRAMESD1" } else { b"TRAMESR1" } => {
            input.take(8)?;
            None
        }
        Some(magic) if magic == if existing { b"TRAMESD2" } else { b"TRAMESR2" } => {
            input.take(8)?;
            match input.word()? {
                0 => None,
                1 => Some(Deployment::Container),
                2 => Some(Deployment::Machine),
                _ => return Err("unknown init policy".into()),
            }
        }
        Some(b"TRAMESD3" | b"TRAMESD4" | b"TRAMESD5" | b"TRAMESD6") if existing => {
            input.take(8)?;
            let uid = u32::try_from(input.word()?)?;
            let gid = u32::try_from(input.word()?)?;
            let threads = u32::try_from(input.word()?)?;
            let cwd = input.bytes()?;
            if !cwd.starts_with(b"/") || cwd.contains(&0) {
                return Err("invalid login directory".into());
            }
            login = Some((uid, gid, threads, cwd));
            manager.then_some(Deployment::Container)
        }
        _ if !disk::present() && image.starts_with(b"\x7fELF") => None,
        _ => return Err("invalid launch or mismatched disk grant".into()),
    };
    let (mut vfs, install) = if disk::present() {
        disk::root()?
    } else {
        let mut vfs = Vfs::default();
        let (total, _) = super::arena::usage();
        vfs.set_storage_limits(trames_vfs::StorageLimits::memory_capacity(total))?;
        (vfs, None)
    };
    super::nic::configure(&mut vfs)?;
    #[cfg(session_display_probe)]
    {
        #[path = "../../tests/abi/guest/session_display.rs"]
        mod display;
        vfs.enable_display_device(
            b"/run/user/0",
            alloc::sync::Arc::new(display::Device::default()),
        )?;
    }
    if image.starts_with(b"\x7fELF") {
        super::display::attach(&mut vfs, 0, 0, &mut Vec::new())?;
        return Ok(Launch {
            #[cfg(session_product)]
            process: None,
            session: Runtime::load_with_options(image, &["init".into()], &[], vfs, options)?,
            init: None,
            commands: None,
            install: None,
        });
    }
    let argv = input.strings()?;
    let mut envp = input.strings()?;
    output.stdin.append(input.bytes()?);
    if existing {
        if !input.0.is_empty() {
            return Err("archive supplied on disk reopen".into());
        }
    } else {
        let length = image.len() as u64;
        let mut index = Index::new(&vfs, length);
        while !input.0.is_empty() {
            index.push(input.entry(length)?)?;
        }
        let install = |vfs: &mut Vfs| index.install(&mut Cursor::new(image), vfs);
        if disk::present() {
            vfs.populate_staged(install)?;
        } else {
            install(&mut vfs)?;
        }
    }
    if let Some((_, _, threads, _)) = login {
        if threads != 0 {
            vfs.task_limit_control().set(threads)?;
        }
        if android {
            super::android::prepare(&mut vfs)?;
        } else if !manager {
            shell::prepare_runtime_mounts(&mut vfs)?;
        }
        if !android {
            shell::prepare_hostname(&mut vfs)?;
        }
    }
    disk::attach_exports(&mut vfs)?;
    // The shell and system manager install /run at different stages.
    let (uid, gid) = login.map_or((0, 0), |(uid, gid, _, _)| (uid, gid));
    if android {
        if super::word(36) == trames_shared::display_wire::VERSION {
            envp.push("XDG_RUNTIME_DIR=/run/trames-wayland".into());
            super::display::attach(&mut vfs, 0, 0, &mut envp)?;
            super::android::display(&mut vfs, b"/run/trames-wayland")?;
        }
    } else if !manager {
        super::display::attach(&mut vfs, uid, gid, &mut envp)?;
        if let Some((_, _, _, cwd)) = login {
            vfs.credentials = trames_vfs::Credentials::user(uid, gid);
            vfs.chdir(cwd)?;
        }
    }
    let client = login
        .filter(|_| manager)
        .map(|(uid, gid, _, cwd)| (uid, gid, cwd.to_vec()));
    // Index::install copied the file bytes. argv, envp and stdin are
    // owned as well. Return the transport before loading the interpreter.
    drop(transport);
    let command = argv.first().ok_or("missing executable")?;
    // An exec client must not inherit PID 1's notification socket or
    // container variables. Conversely PID 1 must not run as the login user.
    let mut client_env = resident.then(|| envp.clone());
    if manager {
        envp.retain(|s| {
            !matches!(
                s.split('=').next(),
                Some("HOME" | "USER" | "LOGNAME" | "SHELL")
            )
        });
        envp.extend(["HOME=/root", "USER=root", "LOGNAME=root", "SHELL=/bin/sh"].map(String::from));
    }
    let monitor = if let Some(deployment) = deployment {
        Some(init::Driver::prepare(
            &mut vfs, &mut envp, deployment, resident,
        )?)
    } else {
        None
    };
    if manager {
        super::display::attach(&mut vfs, uid, gid, client_env.as_mut().unwrap_or(&mut envp))?;
    }
    let commands = if let Some(environment) = client_env {
        let owner = if android {
            super::commands::Owner::Android
        } else if let Some(driver) = &monitor {
            let (uid, gid, cwd) = client.expect("resident login");
            super::commands::Owner::Systemd {
                driver: driver.clone(),
                uid,
                gid,
                cwd,
            }
        } else {
            super::commands::Owner::Shell {
                _launcher: shell::launcher_pipe(&mut vfs)?,
            }
        };
        Some(super::commands::Launch { environment, owner })
    } else {
        None
    };
    let file = vfs.executable_file_at(AT_FDCWD, command.as_bytes(), 0)?;
    Ok(Launch {
        #[cfg(session_product)]
        process: None,
        session: Runtime::load_file_with_options(file, &argv, &envp, vfs, options)?,
        init: monitor,
        commands,
        install,
    })
}
