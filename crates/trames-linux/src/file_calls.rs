// SPDX-License-Identifier: GPL-3.0-or-later
use crate::state::Linux;
use crate::MAX_WRITE;
#[cfg(test)]
use trames_memory::Memory;
use trames_memory::{Access, CpuMemory};
use trames_vfs::{Errno, OpenHow, Vfs};
type Result<T> = std::result::Result<T, Errno>;
/// Shared transfer prelude. It accepts the caller's actual VFS bindings and
/// imports pointers before data effects; source rejection uses the same order.
fn regular_file(vfs: &Vfs, fd: u32, copy: bool) -> Result<[u8; 128]> {
    let stat = vfs.stat_fd(fd)?;
    let kind = u32::from_le_bytes(stat[16..20].try_into().expect("mode")) & 0o170000;
    if copy && kind == 0o040000 {
        return Err(Errno(21));
    }
    if kind != 0o100000 {
        return Err(Errno(22));
    }
    Ok(stat)
}
fn copy_offset(
    vfs: &Vfs,
    fd: u32,
    pointer: u64,
    memory: &impl CpuMemory,
    range: bool,
) -> Result<u64> {
    if pointer == 0 {
        return Err(Errno(22));
    }
    Linux::check(memory, pointer, 8, Access::Read)?;
    // copy_file_range may transfer bytes before a read-only offset
    // faults on writeback. An unreadable offset still fails admission.
    if !range {
        Linux::check(memory, pointer, 8, Access::Write)?;
    }
    vfs.fd_kind(fd)?;
    let offset = memory.read_u64(pointer).map_err(|_| Errno(14))?;
    Ok(offset)
}
fn signed_offset(offset: u64, error: u32) -> Result<u64> {
    if offset > i64::MAX as u64 {
        Err(Errno(error))
    } else {
        Ok(offset)
    }
}
pub(crate) fn splice_parameters(
    vfs: &mut Vfs,
    a: [u64; 6],
    memory: &impl CpuMemory,
) -> Result<(Option<u64>, Option<u64>)> {
    if a[5] & !15 != 0 {
        return Err(Errno(22));
    }
    let input = a[0] as u32;
    let output = a[2] as u32;
    // Pipes and sockets reject an offset before pointer access.
    if a[1] != 0 {
        vfs.seek(input, 0, 1)?;
    }
    if a[3] != 0 {
        vfs.seek(output, 0, 1)?;
    }
    let from = if a[1] == 0 {
        None
    } else {
        Some(signed_offset(
            copy_offset(vfs, input, a[1], memory, false)?,
            22,
        )?)
    };
    let to = if a[3] == 0 {
        None
    } else {
        Some(signed_offset(
            copy_offset(vfs, output, a[3], memory, false)?,
            22,
        )?)
    };
    Ok((from, to))
}
pub(crate) struct CopyParameters {
    input: u32,
    output: u32,
    in_pointer: u64,
    out_pointer: u64,
    count: u64,
    from_offset: u64,
    to_offset: Option<u64>,
}
impl CopyParameters {
    pub(crate) fn prepare(
        vfs: &mut Vfs,
        number: u32,
        a: [u64; 6],
        memory: &impl CpuMemory,
    ) -> Result<Self> {
        let copy = number == 285;
        let trames_kernel::files::io::CopyArgs {
            input,
            output,
            from: in_pointer,
            to: out_pointer,
            mut count,
            flags,
        } = trames_kernel::files::io::CopyArgs::decode(number, a);
        if flags != 0 {
            return Err(Errno(22));
        }
        if !copy {
            Vfs::check_sendfile_modes(vfs.flags(input)?, vfs.flags(output)?)?;
        }
        let from = regular_file(vfs, input, copy)?;
        vfs.fd_kind(output)?;
        let from_offset = if in_pointer == 0 {
            vfs.seek(input, 0, 1)?
        } else {
            let offset = copy_offset(vfs, input, in_pointer, memory, copy)?;
            if copy {
                offset
            } else {
                signed_offset(offset, 22)?
            }
        };
        if !copy {
            Vfs::check_io_range(from_offset, count)?;
            if vfs.regular_file_fd(output)? {
                Vfs::check_io_range(vfs.seek(output, 0, 1)?, count.min(Vfs::MAX_RW_COUNT))?;
            }
        }
        let to_offset = if copy {
            let to = regular_file(vfs, output, true)?;
            Vfs::check_copy_modes(vfs.flags(input)?, vfs.flags(output)?)?;
            let offset = if out_pointer == 0 {
                vfs.seek(output, 0, 1)?
            } else {
                copy_offset(vfs, output, out_pointer, memory, true)?
            };
            count = vfs.copy_file_range_length(&from, &to, from_offset, offset, count)?;
            Some(offset)
        } else {
            None
        };
        Ok(Self {
            input,
            output,
            in_pointer,
            out_pointer,
            count,
            from_offset,
            to_offset,
        })
    }
}
pub(crate) fn vector_flags(flags: u64) -> Result<()> {
    if flags & !7 != 0 {
        Err(Errno(95))
    } else {
        Ok(())
    }
}
impl Linux {
    pub(crate) fn import_open(
        memory: &impl CpuMemory,
        a: [u64; 6],
        extended: bool,
    ) -> Result<(Vec<u8>, OpenHow)> {
        let how = if extended {
            Self::decode_open_how_with(memory, a[2], a[3], crate::uring::open_flags)?
        } else {
            // The syscall ABI adapter already translated the register flags.
            OpenHow::legacy(a[2] as u32, a[3] as u32).map_err(Errno::open)?
        };
        Ok((Self::path(memory, a[1])?, how))
    }
    pub(crate) fn decode_open_how_with(
        memory: &impl CpuMemory,
        address: u64,
        size: u64,
        normalize_flags: impl FnOnce(u32) -> u32,
    ) -> Result<OpenHow> {
        if size < 24 {
            return Err(Errno(22));
        }
        if size > 4096 {
            return Err(Errno(7));
        }
        Self::check(memory, address, size as usize, Access::Read)?;
        let flags = memory.read_u64(address).map_err(|_| Errno(14))?;
        let mode = memory.read_u64(address + 8).map_err(|_| Errno(14))?;
        let resolve = memory.read_u64(address + 16).map_err(|_| Errno(14))?;
        let mut tail = vec![0; (size - 24) as usize];
        memory
            .read(address + 24, &mut tail)
            .map_err(|_| Errno(14))?;
        if tail.iter().any(|b| *b != 0) {
            return Err(Errno(7));
        }
        let flags = (flags & !u64::from(u32::MAX)) | u64::from(normalize_flags(flags as u32));
        OpenHow::strict(flags, mode, resolve).map_err(Errno::open)
    }

    pub(super) fn file_syscall(
        &mut self,
        number: u64,
        a: [u64; 6],
        memory: &mut impl CpuMemory,
        io: &mut impl crate::execution_io::Output,
    ) -> Result<u64> {
        match number {
            213 | 223 => crate::file_advice::call(
                number as u32,
                a,
                self.vfs.cache_fd_type(a[0] as u32, number == 213),
            ),
            84 => self
                .vfs
                .sync_file_range(a[0] as u32, a[1], a[2], a[3] as u32)
                .map(|()| 0),
            267 => {
                self.vfs.sync_filesystem_fd(a[0] as u32)?;
                Ok(0)
            }
            437 => {
                let (path, how) = Self::import_open(memory, a, true)?;
                Ok(self.vfs.open_with(a[0] as i32, &path, how)? as u64)
            }
            286 | 287 => {
                vector_flags(a[5])?;
                let result = if a[3] == u64::MAX {
                    if number == 286 {
                        self.readv(a, memory, io)?
                    } else {
                        self.writev(a, memory, io)?
                    }
                } else {
                    self.positioned_vector(a, memory, number == 287)?
                };
                if number == 287 && a[5] & 6 != 0 {
                    self.vfs.sync_fd(a[0] as u32, a[5] & 4 == 0)?;
                }
                Ok(result)
            }
            77 => self.vfs.tee(a[0] as u32, a[1] as u32, a[2], a[3] as u32),
            76 => {
                let input = a[0] as u32;
                let output = a[2] as u32;
                let (from, to) = splice_parameters(&mut self.vfs, a, memory)?;
                let n =
                    self.vfs
                        .splice(input, output, a[4].min(MAX_WRITE as u64) as usize, from, to)?
                        as u64;
                if let Some(offset) = from {
                    memory
                        .write(a[1], &(offset + n).to_le_bytes())
                        .map_err(|_| Errno(14))?;
                }
                if let Some(offset) = to {
                    memory
                        .write(a[3], &(offset + n).to_le_bytes())
                        .map_err(|_| Errno(14))?;
                }
                Ok(n)
            }
            71 | 285 => {
                let CopyParameters {
                    input,
                    output,
                    in_pointer,
                    out_pointer,
                    count,
                    from_offset,
                    to_offset,
                } = CopyParameters::prepare(&mut self.vfs, number as u32, a, memory)?;
                let written = if self.vfs.regular_file_fd(output)? {
                    let transfer = trames_vfs::FileCopy::new(
                        Ok((in_pointer != 0).then_some(from_offset)),
                        Ok(to_offset.filter(|_| out_pointer != 0)),
                        count,
                        number == 285,
                    );
                    transfer.copy_prepared(&mut self.vfs, input, output, from_offset, to_offset)?
                } else {
                    let bytes =
                        self.vfs
                            .pread(input, count.min(MAX_WRITE as u64) as usize, from_offset)?;
                    let n = self.write_bytes(output, &bytes, io)?;
                    if in_pointer == 0 {
                        self.vfs.seek(input, (from_offset + n) as i64, 0)?;
                    }
                    n
                };
                if written != 0 || number == 71 {
                    let mut publish = |pointer, offset: u64| {
                        if pointer == 0 {
                            return Ok(());
                        }
                        memory
                            .write(pointer, &(offset + written).to_le_bytes())
                            .map_err(|_| Errno(14))
                    };
                    let first = publish(in_pointer, from_offset);
                    let second = to_offset.map_or(Ok(()), |to| publish(out_pointer, to));
                    first.and(second)?;
                }
                Ok(written)
            }
            _ => Err(Errno(38)),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::CapturedOutput;
    use trames_memory::Permissions;
    #[test]
    fn splice_offsets_backpressure_and_pipe_espipe_are_transactional() {
        let mut l = Linux::new(0x3000);
        let mut memory = Memory::default();
        memory.map(0x1000, 4096, Permissions::RW).unwrap();
        let mut io = CapturedOutput::default();
        l.vfs.import_file(b"/source", b"abcdef".to_vec()).unwrap();
        l.vfs.import_file(b"/dest", vec![]).unwrap();
        let input = l.vfs.open_at(-100, b"/source", 0, 0).unwrap();
        let output = l.vfs.open_at(-100, b"/dest", 2, 0).unwrap();
        let [r, w] = l.vfs.pipe(0).unwrap();
        memory.write(0x1000, &1u64.to_le_bytes()).unwrap();
        memory.write(0x1010, &0u64.to_le_bytes()).unwrap();
        assert_eq!(
            l.file_syscall(
                76,
                [input as u64, 0x1000, w as u64, 0, 3, 2],
                &mut memory,
                &mut io
            ),
            Ok(3)
        );
        assert_eq!(memory.read_u64(0x1000).unwrap(), 4);
        assert_eq!(l.vfs.seek(input, 0, 1).unwrap(), 0);
        assert_eq!(
            l.file_syscall(
                76,
                [r as u64, 1, output as u64, 0, 3, 2],
                &mut memory,
                &mut io
            ),
            Err(Errno(29))
        );
        assert_eq!(
            l.file_syscall(
                76,
                [r as u64, 0, output as u64, 0x1010, 3, 2],
                &mut memory,
                &mut io
            ),
            Ok(3)
        );
        assert_eq!(memory.read_u64(0x1010).unwrap(), 3);
        assert_eq!(l.vfs.pread(output, 3, 0).unwrap(), b"bcd");
        assert_eq!(
            l.file_syscall(
                76,
                [input as u64, 0, output as u64, 0, 3, 0],
                &mut memory,
                &mut io
            ),
            Err(Errno(22))
        );
    }
    #[test]
    fn invalid_copy_offset_does_not_write_or_advance_descriptors() {
        let mut l = Linux::new(0x3000);
        let mut memory = Memory::default();
        memory.map(0x1000, 4096, Permissions::RW).unwrap();
        l.vfs.import_file(b"/src", b"abcdef".to_vec()).unwrap();
        let from = l.vfs.open_at(-100, b"/src", 0, 0).unwrap();
        let to = l.vfs.open_at(-100, b"/dst", 0x42, 0o600).unwrap();
        let mut io = CapturedOutput::default();
        let a = [from as u64, 0, to as u64, 0x9000, 3, 0];
        assert_eq!(l.file_syscall(285, a, &mut memory, &mut io), Err(Errno(14)));
        assert_eq!(l.vfs.seek(from, 0, 1).unwrap(), 0);
        assert_eq!(l.vfs.pread(to, 3, 0).unwrap(), b"");
        let a = [from as u64, 0, to as u64, 0, 3, 0];
        assert_eq!(l.file_syscall(285, a, &mut memory, &mut io), Ok(3));
        assert_eq!(l.vfs.seek(from, 0, 1).unwrap(), 3);
        assert_eq!(l.vfs.pread(to, 3, 0).unwrap(), b"abc");
    }
    #[test]
    fn copy_checks_access_even_at_eof_and_signals_only_at_the_size_limit() {
        let mut l = Linux::new(0x3000);
        let mut memory = Memory::default();
        memory.map(0x1000, 4096, Permissions::RW).unwrap();
        l.vfs.import_file(b"/src", b"abcdefgh".to_vec()).unwrap();
        let from = l.vfs.open_at(-100, b"/src", 0, 0).unwrap();
        let to = l.vfs.open_at(-100, b"/dst", 0x42, 0o600).unwrap();
        let mut io = CapturedOutput::default();
        l.vfs.set_file_size_limit(3);
        let args = [from as u64, 0x1000, to as u64, 0x1008, 8, 0];
        assert_eq!(l.file_syscall(285, args, &mut memory, &mut io), Ok(3));
        assert!(!l.take_file_size_signal());
        assert_eq!(memory.read_u64(0x1000).unwrap(), 3);
        assert_eq!(memory.read_u64(0x1008).unwrap(), 3);
        memory.write_array(0x1000, 8u64.to_le_bytes()).unwrap();
        assert_eq!(
            l.file_syscall(285, args, &mut memory, &mut io),
            Err(Errno(27))
        );
        assert!(l.take_file_size_signal());
        assert_eq!(memory.read_u64(0x1000).unwrap(), 8);
        assert_eq!(memory.read_u64(0x1008).unwrap(), 3);
        assert_eq!(l.vfs.seek(from, 0, 1), Ok(0));
        assert_eq!(l.vfs.seek(to, 0, 1), Ok(0));
        assert_eq!(l.vfs.pread(to, 8, 0).unwrap(), b"abc");
        let mut bad = args;
        bad[2] = from as u64;
        bad[4] = 0;
        assert_eq!(
            l.file_syscall(285, bad, &mut memory, &mut io),
            Err(Errno(9))
        );
        assert!(!l.take_file_size_signal());
    }
    #[test]
    fn copy_checks_the_full_range_before_eof_and_has_no_effect_on_error() {
        let mut l = Linux::new(0x3000);
        let mut memory = Memory::default();
        memory.map(0x1000, 4096, Permissions::RW).unwrap();
        l.vfs.import_file(b"/src", b"abcdef".to_vec()).unwrap();
        let from = l.vfs.open_at(-100, b"/src", 0, 0).unwrap();
        let to = l.vfs.open_at(-100, b"/dst", 0x42, 0o600).unwrap();
        let dir = l.vfs.open_at(-100, b"/", 0, 0).unwrap();
        let mut io = CapturedOutput::default();
        for (input, output, count, offset, expected) in [
            (dir, to, 1, 0, 21),
            (from, dir, 1, 0, 21),
            (from, to, u64::MAX, 1, 75),
            (from, to, 1, u64::MAX, 75),
        ] {
            memory.write(0x1000, &offset.to_le_bytes()).unwrap();
            let a = [input as u64, 0x1000, output as u64, 0, count, 0];
            assert_eq!(
                l.file_syscall(285, a, &mut memory, &mut io),
                Err(Errno(expected))
            );
            assert_eq!(memory.read_u64(0x1000).unwrap(), offset);
            assert_eq!(l.vfs.seek(from, 0, 1).unwrap(), 0);
            assert_eq!(l.vfs.seek(to, 0, 1).unwrap(), 0);
            assert_eq!(l.vfs.pread(to, 8, 0).unwrap(), b"");
        }
    }
    #[test]
    fn open_import_legacy_masks_unknown_bits_and_keeps_async_and_sync() {
        let mut l = Linux::new(0);
        let mut m = Memory::default();
        m.map(0x1000, 4096, Permissions::RW).unwrap();
        m.write(0x1000, b"/file\0").unwrap();
        l.vfs.import_file(b"/file", vec![]).unwrap();
        for (flags, expected) in [(0x80000000, 0), (0x2000, 0x2000), (0x100000, 0x101000)] {
            let fd = l
                .syscall(
                    56,
                    [(-100i64) as u64, 0x1000, flags, 0xffff, 0, 0],
                    &mut m,
                    &mut CapturedOutput::default(),
                )
                .unwrap() as u32;
            assert_eq!(l.vfs.flags(fd), Ok(trames_vfs::O_LARGEFILE | expected));
            l.vfs.close(fd).unwrap();
        }
    }
    #[test]
    fn open_import_legacy_rejects_invalid_creation_before_path_fault() {
        let mut l = Linux::new(0);
        let mut m = Memory::default();
        for flags in [trames_vfs::O_DIRECTORY | 0x40, trames_vfs::O_TMPFILE] {
            let a = [(-100i64) as u64, 0, flags as u64, 0, 0, 0];
            assert_eq!(
                l.syscall(56, a, &mut m, &mut CapturedOutput::default()),
                Err(Errno(22))
            );
            let direct = crate::DirectSyscalls::new(l.vfs.direct_descriptors())
                .with_paths(l.vfs.path_queries());
            assert_eq!(direct.invoke_path(56, a, &mut m), Some(Err(Errno(22))));
        }
    }
    #[test]
    fn open_import_how_rejects_invalid_flags_before_path_fault() {
        let mut l = Linux::new(0);
        let mut m = Memory::default();
        m.map(0x1000, 4096, Permissions::RW).unwrap();
        for (flags, resolve, expected) in [
            (0x80000000u64, 0u64, 22),
            (0, 24, 22),
            (0x80000000, 32, 22),
            (0x40, 32, 11),
            (0x200, 32, 11),
            (0, 32, 14),
        ] {
            m.write_array(0x1100, flags.to_le_bytes()).unwrap();
            m.write_array(0x1110, resolve.to_le_bytes()).unwrap();
            let a = [(-100i64) as u64, 0, 0x1100, 24, 0, 0];
            assert_eq!(
                l.file_syscall(437, a, &mut m, &mut CapturedOutput::default()),
                Err(Errno(expected))
            );
            let direct = crate::DirectSyscalls::new(l.vfs.direct_descriptors())
                .with_paths(l.vfs.path_queries());
            assert_eq!(
                direct.invoke_path(437, a, &mut m),
                Some(Err(Errno(expected)))
            );
        }
    }
    #[test]
    fn open_import_rejects_invalid_how_before_cached_fallback() {
        let mut l = Linux::new(0);
        let mut m = Memory::default();
        m.map(0x1000, 4096, Permissions::RW).unwrap();
        m.write(0x1000, b"/file\0").unwrap();
        m.write_array(0x1100, 0x80000000u64.to_le_bytes()).unwrap();
        m.write_array(0x1110, 32u64.to_le_bytes()).unwrap();
        let a = [(-100i64) as u64, 0x1000, 0x1100, 24, 0, 0];
        assert_eq!(
            l.file_syscall(437, a, &mut m, &mut CapturedOutput::default()),
            Err(Errno(22))
        );
    }
    #[test]
    fn openat2_scoped_link_targets_and_parent_steps_stay_at_the_original_root() {
        let mut l = Linux::new(0);
        let mut m = Memory::default();
        m.map(0x1000, 4096, Permissions::RW).unwrap();
        l.vfs.mkdir_at(-100, b"/base", 0o755).unwrap();
        l.vfs.import_file(b"/leaf", b"outside".to_vec()).unwrap();
        l.vfs
            .import_file(b"/base/leaf", b"inside".to_vec())
            .unwrap();
        let root = l.vfs.open_at(-100, b"/base", 0, 0).unwrap();
        l.vfs.symlink_at(b"/leaf", root as i32, b"link").unwrap();
        for (name, policy, expected) in [
            (&b"/leaf"[..], 16u64, 0),
            (b"../leaf", 16, 0),
            (b"link", 16, 0),
            (b"/leaf", 8, 18),
            (b"../leaf", 8, 18),
            (b"link", 8, 18),
            (b"link", 8 | 4, 40),
            (b"link", 16 | 4, 40),
        ] {
            m.write(0x1000, &[name, b"\0"].concat()).unwrap();
            m.write_array(0x1110, policy.to_le_bytes()).unwrap();
            let a = [root as u64, 0x1000, 0x1100, 24, 0, 0];
            let result = l.file_syscall(437, a, &mut m, &mut CapturedOutput::default());
            if expected == 0 {
                let fd = result.unwrap() as u32;
                assert_eq!(l.vfs.pread(fd, 8, 0).unwrap(), b"inside");
                l.vfs.close(fd).unwrap();
            } else {
                assert_eq!(result, Err(Errno(expected)));
            }
        }
    }
    #[test]
    fn openat2_never_ignores_containment_flags_or_unknown_tail_fields() {
        let mut l = Linux::new(0x3000);
        let mut memory = Memory::default();
        memory.map(0x1000, 4096, Permissions::RW).unwrap();
        memory.write(0x1000, b"/file\0").unwrap();
        memory.write(0x1100, &0x42u64.to_le_bytes()).unwrap();
        memory.write(0x1108, &0o600u64.to_le_bytes()).unwrap();
        memory.write(0x1110, &8u64.to_le_bytes()).unwrap();
        let mut io = CapturedOutput::default();
        assert_eq!(
            l.file_syscall(
                437,
                [(-100i64) as u64, 0x1000, 0x1100, 24, 0, 0],
                &mut memory,
                &mut io
            ),
            Err(Errno(18))
        );
        assert_eq!(l.vfs.stat_at(-100, b"/file"), Err(Errno(2)));
        memory.write(0x1110, &0u64.to_le_bytes()).unwrap();
        memory.write(0x1118, &1u64.to_le_bytes()).unwrap();
        assert_eq!(
            l.file_syscall(
                437,
                [(-100i64) as u64, 0x1000, 0x1100, 32, 0, 0],
                &mut memory,
                &mut io
            ),
            Err(Errno(7))
        );
        assert_eq!(l.vfs.stat_at(-100, b"/file"), Err(Errno(2)));
    }
}
