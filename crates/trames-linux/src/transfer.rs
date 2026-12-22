// SPDX-License-Identifier: GPL-3.0-or-later
//! One LP64 offset import for the scheduled and synchronous paths. No data
//! operation is issued until both input copies and the ABI prelude finish.
use crate::FileOutput;
use alloc::boxed::Box;
use trames_kernel::{
    files::io::CopyArgs,
    user_access::{Cursor, Failure},
};
use trames_memory::{CpuMemory, PageFault};
use trames_vfs::{
    DescriptorControl, Errno, FileCommand, FileCopy, FileTarget, SharedFiles, StreamTransfer, Vfs,
};

type Pair = (DescriptorControl, DescriptorControl);

#[derive(Default)]
pub(crate) struct Import {
    files: Option<Pair>,
    bytes: [[u8; 8]; 2],
    cursor: Cursor,
    next: usize,
}

pub struct Transfer {
    pub args: CopyArgs,
    pub input: DescriptorControl,
    pub output: DescriptorControl,
    pub from: Option<u64>,
    pub to: Option<u64>,
}

impl Transfer {
    /// Both execution paths hand the same original descriptions to FileWork.
    /// Only endpoints without a retained data provider need the VFS prelude.
    pub fn command(&self, n: u32) -> Option<(FileTarget, FileCommand)> {
        let input = self.input.shared_file();
        let output = self.output.shared_file();
        let files = input.file_target().is_some() && output.file_target().is_some();
        if (n == 76 || n == 71 && !files) && StreamTransfer::admitted(&input, &output) {
            let target = output.filesystem_target();
            let op = StreamTransfer::new(
                input,
                output,
                self.from,
                self.to,
                self.args.count,
                n == 76,
                self.args.flags,
            );
            return Some((target, FileCommand::Transfer(Box::new(op))));
        }
        (n != 76 && files).then(|| self.file_command(n))
    }
    pub fn file_command(&self, n: u32) -> (FileTarget, FileCommand) {
        let command = FileCommand::Copy {
            input: self.input.filesystem_target(),
            transfer: Box::new(FileCopy::new(self.from, self.to, self.args.count, n == 285)),
        };
        (self.output.filesystem_target(), command)
    }
    pub fn check_endpoint(
        &self,
        vfs: &mut Vfs,
        n: u32,
        [input, output]: [u32; 2],
    ) -> Result<(), Errno> {
        if n == 76 {
            vfs.check_splice(input, output, self.from, self.to)?;
            if self.from.is_some() {
                vfs.seek(input, 0, 1)?;
            }
            if self.to.is_some() {
                vfs.seek(output, 0, 1)?;
            }
            if self.from.or(self.to).is_some_and(|p| p > i64::MAX as u64) {
                return Err(Errno(22));
            }
            return Ok(());
        }
        if n == 71 {
            Vfs::check_sendfile_modes(vfs.flags(input)?, vfs.flags(output)?)?;
            if self.from.is_some() && self.input.shared_file().is_pipe() {
                return Err(Errno(29));
            }
        }
        for fd in [input, output] {
            let stat = vfs.stat_fd(fd)?;
            let mode = u32::from_le_bytes(stat[16..20].try_into().unwrap()) & 0o170000;
            if n == 285 && mode == 0o040000 {
                return Err(Errno(21));
            }
            if mode != 0o100000 {
                return Err(Errno(22));
            }
            if n == 71 {
                break;
            }
        }
        if n == 285 {
            Vfs::check_copy_modes(vfs.flags(input)?, vfs.flags(output)?)?;
        }
        Ok(())
    }
}

impl Import {
    fn pair(files: &SharedFiles, a: CopyArgs) -> Result<Pair, Errno> {
        Ok((
            files.transfer_file(a.input)?,
            files.transfer_file(a.output)?,
        ))
    }

    // sendfile copies the offset before fdget, then writes it back even on
    // failure. An unreadable input has no writeback at all.
    pub fn output(&self, n: u32, a: CopyArgs) -> FileOutput {
        if n == 71 && a.from != 0 && self.next == 2 {
            FileOutput::Sendfile {
                address: a.from,
                original: u64::from_le_bytes(self.bytes[0]),
            }
        } else {
            FileOutput::CopyOffsets {
                from: a.from,
                to: a.to,
                range: n == 285,
            }
        }
    }

    pub fn progress(
        &mut self,
        files: &SharedFiles,
        n: u32,
        a: CopyArgs,
        memory: &mut impl CpuMemory,
    ) -> Result<Option<Transfer>, Failure<PageFault>> {
        let error = |e: Errno| Failure::Error(e.0);
        if n == 76 {
            if a.count == 0 {
                return Ok(None);
            }
            if a.flags & !15 != 0 {
                return Err(Failure::Error(22));
            }
        }
        if n != 71 && self.files.is_none() {
            let (input, output) = Self::pair(files, a).map_err(error)?;
            if n == 76
                && (a.from != 0 && input.shared_file().is_pipe()
                    || a.to != 0 && output.shared_file().is_pipe())
            {
                return Err(Failure::Error(29));
            }
            self.files = Some((input, output));
        }
        while self.next < 2 {
            // splice reads off_out first. copy_file_range reads off_in first.
            let i = if n == 76 { 1 - self.next } else { self.next };
            let pointer = [a.from, a.to][i];
            if pointer != 0 {
                self.cursor.copy_from(memory, pointer, &mut self.bytes[i])?;
            }
            self.next += 1;
        }
        if n == 285 && a.flags != 0 {
            return Err(Failure::Error(22));
        }
        let (input, output) = match self.files.take() {
            Some(pair) => pair,
            None => Self::pair(files, a).map_err(error)?,
        };
        Ok(Some(Transfer {
            args: a,
            input,
            output,
            from: (a.from != 0).then(|| u64::from_le_bytes(self.bytes[0])),
            to: (a.to != 0).then(|| u64::from_le_bytes(self.bytes[1])),
        }))
    }
}
