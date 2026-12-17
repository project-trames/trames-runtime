// SPDX-License-Identifier: GPL-3.0-or-later
//! Immutable boot transport for an indexed filesystem, argv, envp and stdin.
//! Archive decoding stays outside the VM. Namespace policy and all file
//! creation are shared with the Hosted distributor in trames_vfs::rootfs.
use super::{cpu, disk};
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

pub(super) fn load(
    transport: super::arena::BootInput<'_>,
    options: RuntimeOptions,
    output: &trames_linux::CapturedOutput,
) -> Result<Runtime<cpu::User>> {
    let image = transport.bytes();
    let existing = disk::present() && !disk::initialize();
    let mut vfs = if disk::present() {
        if !image.starts_with(if existing { b"TRAMESD1" } else { b"TRAMESR1" }) {
            return Err("disk grant does not match launch".into());
        }
        disk::root()?
    } else {
        let mut vfs = Vfs::default();
        let (total, _) = super::arena::usage();
        vfs.set_storage_limits(trames_vfs::StorageLimits::memory_capacity(total))?;
        vfs
    };
    super::nic::configure(&mut vfs)?;
    if image.starts_with(b"\x7fELF") {
        return Ok(Runtime::load_with_options(
            image,
            &["init".into()],
            &[],
            vfs,
            options,
        )?);
    }
    let mut input = Input(
        image
            .strip_prefix(if existing { b"TRAMESD1" } else { b"TRAMESR1" })
            .ok_or("unknown launch format")?,
    );
    let argv = input.strings()?;
    let envp = input.strings()?;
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
    // Index::install copied the file bytes. argv, envp and stdin are
    // owned as well. Return the transport before loading the interpreter.
    drop(transport);
    let command = argv.first().ok_or("missing executable")?;
    let file = vfs.executable_file_at(AT_FDCWD, command.as_bytes(), 0)?;
    Ok(Runtime::load_file_with_options(
        file, &argv, &envp, vfs, options,
    )?)
}
