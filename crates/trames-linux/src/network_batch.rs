// SPDX-License-Identifier: GPL-3.0-or-later
//! LP64 message batches use the existing sendmsg/recvmsg memory and socket paths.
use super::Linux;
use trames_memory::CpuMemory;
#[cfg(test)]
use trames_memory::Memory;
use trames_net::batch::{self, BatchProgress, Direction};
use trames_vfs::{Errno, FdKind};
#[cfg(all(test, feature = "guest-amd64"))]
mod amd64_tests;

type Result<T> = core::result::Result<T, Errno>;
pub(crate) fn requested(memory: &impl CpuMemory, header: u64) -> Result<u64> {
    batch::requested(header, |address| {
        memory
            .read_array::<8>(address)
            .map(u64::from_le_bytes)
            .map_err(|_| trames_net::NetError(14))
    })
    .map_err(|e| Errno(e.0))
}
/// Timeout is checked between received messages, matching Linux (it does not
/// wake an empty receive queue). Socket SO_RCVTIMEO keeps its existing wait.
/// The accepted call owns this clock and output pointer across worker parking.
pub(crate) struct Receive {
    timeout: Option<(u64, trames_shared::time::Instant)>,
}
impl Receive {
    pub fn new(a: [u64; 6], memory: &impl CpuMemory) -> Result<Self> {
        batch::check_flags(a[3] as u32).map_err(|e| Errno(e.0))?;
        let timeout = if a[4] == 0 {
            None
        } else {
            let duration = crate::timer::duration(memory, a[4])?;
            Some((
                a[4],
                trames_shared::time::Instant::now()
                    .checked_add(duration)
                    .ok_or(Errno(22))?,
            ))
        };
        Ok(Self { timeout })
    }
    pub fn expired(&self) -> bool {
        self.timeout
            .is_some_and(|(_, end)| trames_shared::time::Instant::now() >= end)
    }
    pub fn finish(&self, result: Result<u64>, memory: &mut impl CpuMemory) -> Result<u64> {
        if result.is_ok_and(|n| n != 0) {
            if let Some((address, end)) = self.timeout {
                let left = end.saturating_duration_since(trames_shared::time::Instant::now());
                let mut bytes = [0; 16];
                bytes[..8].copy_from_slice(&left.as_secs().to_le_bytes());
                bytes[8..].copy_from_slice(&(left.subsec_nanos() as u64).to_le_bytes());
                memory.write(address, &bytes).map_err(|_| Errno(14))?;
            }
        }
        result
    }
}
impl Linux {
    pub(super) fn receive_messages(
        &mut self,
        a: [u64; 6],
        memory: &mut impl CpuMemory,
    ) -> Result<u64> {
        let receive = Receive::new(a, memory)?;
        if self.vfs.fd_kind(a[0] as u32)? != FdKind::Socket {
            return Err(Errno(88));
        }
        let mut progress = BatchProgress::default();
        while progress.completed() < Direction::Receive.count(a[2]) {
            let item = (|| {
                let header = progress.header(a[1]).ok_or(Errno(14))?;
                let received = self.network_syscall(
                    212,
                    [
                        a[0],
                        header,
                        Direction::Receive.flags(a[3] as u32, progress.completed()) as u64,
                        0,
                        0,
                        0,
                    ],
                    memory,
                )?;
                progress.transferred(received);
                memory
                    .write(
                        header.checked_add(56).ok_or(Errno(14))?,
                        &(received as u32).to_le_bytes(),
                    )
                    .map_err(|_| Errno(14))?;
                Ok(())
            })();
            if let Err(error) = item {
                return receive.finish(progress.fail(error), memory);
            }
            if progress.published(Direction::Receive, || receive.expired()) {
                break;
            }
        }
        receive.finish(Ok(progress.completed()), memory)
    }
    /// Batch sends can deliver SIGPIPE after earlier messages succeeded, even
    /// though the syscall returns a positive count instead of the final EPIPE.
    pub fn take_batch_pipe_signal(&mut self) -> bool {
        core::mem::take(&mut self.batch_pipe_signal)
    }
    pub(super) fn send_messages(
        &mut self,
        a: [u64; 6],
        memory: &mut impl CpuMemory,
    ) -> Result<u64> {
        // Linux rejects compat flags, validates fd even for vlen=0, caps vlen,
        // reports completed messages after later errors, and stops on a short
        // stream send. It writes msg_len after sending (an EFAULT cannot undo I/O).
        let flags = a[3] as u32;
        batch::check_flags(flags).map_err(|e| Errno(e.0))?;
        if self.vfs.fd_kind(a[0] as u32)? != FdKind::Socket {
            return Err(Errno(88));
        }
        let packet_unix = self
            .vfs
            .direct_descriptors()
            .get(a[0] as u32)
            .is_some_and(|fd| matches!(fd.local_kind(), 2 | 5));
        let count = Direction::Send.count(a[2]);
        let mut progress = BatchProgress::default();
        while progress.completed() < count {
            let send: Result<()> = (|| {
                let header = progress.header(a[1]).ok_or(Errno(14))?;
                progress.set_requested(requested(memory, header)?);
                let sent =
                    self.network_syscall(211, [a[0], header, flags as u64, 0, 0, 0], memory)?;
                progress.transferred(sent);
                memory
                    .write(
                        header.checked_add(56).ok_or(Errno(14))?,
                        &(sent as u32).to_le_bytes(),
                    )
                    .map_err(|_| Errno(14))?;
                Ok(())
            })();
            match send {
                Ok(()) => {
                    if progress.published(Direction::Send, || false) {
                        break;
                    }
                }
                Err(error) => {
                    if error.0 == 32
                        && trames_net::SocketCall::new(269, &a).signals_pipe_for(packet_unix)
                    {
                        self.batch_pipe_signal = true;
                    }
                    return progress.fail(error);
                }
            }
        }
        Ok(progress.completed())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use trames_memory::{Permissions, PAGE_SIZE};
    fn setup() -> (Linux, Memory, [u32; 2]) {
        let mut linux = Linux::new(0);
        let fds = linux
            .vfs
            .socketpair(1, 2 | trames_vfs::O_NONBLOCK, 0)
            .unwrap();
        let mut memory = Memory::default();
        memory.map(0x1000, PAGE_SIZE, Permissions::RW).unwrap();
        memory.write(0x1000, &[0; 128]).unwrap();
        memory.write(0x1400, b"abcxyz").unwrap();
        for i in 0..2 {
            for (address, value) in [
                (0x1010 + i * 64, 0x1300 + i * 16),
                (0x1018 + i * 64, 1),
                (0x1300 + i * 16, 0x1400 + i * 3),
                (0x1308 + i * 16, 3),
            ] {
                memory.write(address, &value.to_le_bytes()).unwrap();
            }
        }
        (linux, memory, fds)
    }
    #[test]
    fn first_epipe_has_one_consumable_batch_signal_only_for_streams() {
        for kind in [1, 2, 5] {
            for flags in [0, 0x4000] {
                let (mut linux, mut memory, _) = setup();
                let [tx, rx] = linux.vfs.socketpair(1, kind, 0).unwrap();
                linux
                    .vfs
                    .local_socket(rx)
                    .unwrap()
                    .unwrap()
                    .shutdown(0)
                    .unwrap();
                assert_eq!(
                    linux.send_messages([tx as u64, 0x1000, 1, flags, 0, 0], &mut memory),
                    Err(Errno(32)),
                    "kind={kind} flags={flags}",
                );
                assert_eq!(linux.take_batch_pipe_signal(), kind == 1 && flags == 0);
                assert!(!linux.take_batch_pipe_signal());
            }
        }
    }

    #[test]
    fn batches_preserve_datagrams_lengths_and_partial_progress() {
        let (mut linux, mut memory, fds) = setup();
        assert_eq!(
            linux.send_messages([fds[0] as u64, 0x1000, 2, 0x4000, 0, 0], &mut memory),
            Ok(2)
        );
        assert_eq!(memory.read_array::<4>(0x1038).unwrap(), 3u32.to_le_bytes());
        assert_eq!(memory.read_array::<4>(0x1078).unwrap(), 3u32.to_le_bytes());
        assert_eq!(linux.vfs.read(fds[1], 10).unwrap(), b"abc");
        assert_eq!(linux.vfs.read(fds[1], 10).unwrap(), b"xyz");
        memory.write(0x1310, &0x9000u64.to_le_bytes()).unwrap();
        assert_eq!(
            linux.send_messages([fds[0] as u64, 0x1000, 2, 0, 0, 0], &mut memory),
            Ok(1)
        );
        assert_eq!(linux.vfs.read(fds[1], 10).unwrap(), b"abc");
        assert_eq!(linux.vfs.read(fds[1], 10), Err(Errno(11)));
    }
    #[test]
    fn zero_length_fd_validation_and_post_send_length_fault_match_linux() {
        let (mut linux, mut memory, fds) = setup();
        assert_eq!(
            linux.send_messages([999, 0, 0, 0, 0, 0], &mut memory),
            Err(Errno(9))
        );
        assert_eq!(
            linux.send_messages([1, 0, 0, 0, 0, 0], &mut memory),
            Err(Errno(88))
        );
        assert_eq!(
            linux.send_messages([fds[0] as u64, 0, 0, 0, 0, 0], &mut memory),
            Ok(0)
        );
        memory.protect(0x1000, PAGE_SIZE, Permissions::R).unwrap();
        assert_eq!(
            linux.send_messages([fds[0] as u64, 0x1000, 1, 0, 0, 0], &mut memory),
            Err(Errno(14))
        );
        assert_eq!(linux.vfs.read(fds[1], 10).unwrap(), b"abc");
    }
}
