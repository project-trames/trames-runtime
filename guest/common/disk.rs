// SPDX-License-Identifier: GPL-3.0-or-later
//! One monitor-owned transfer window per running vCPU. A physical call is
//! synchronous on this board. Neither endpoint retains the transfer buffer.
use super::{time, trames_guest_cpu, word, CPUS, DIRECT};
use alloc::{boxed::Box, sync::Arc};
use core::mem::size_of;
use trames_vfs::{
    disk_provider::device::{Channel, Packet, Payload, Remote, Request, VERSION},
    Errno, Vfs,
};

struct Board {
    start: usize,
    stride: usize,
}
impl Channel for Board {
    fn max_payload(&self) -> usize {
        self.stride - size_of::<Packet>()
    }
    fn exchange(&self, request: Request, mut payload: Payload<'_>) -> Result<[u64; 3], Errno> {
        let capacity = self.max_payload();
        let len = match &payload {
            Payload::None => 0,
            Payload::Read(b) | Payload::Exchange(b) => b.len(),
            Payload::Write(b) => b.len(),
        };
        if len > capacity {
            return Err(Errno(22));
        }
        let cpu = trames_guest_cpu();
        let header = (self.start + self.stride * cpu) as *mut Packet;
        // SAFETY: validated before publication. There is one active kernel
        // stack per CPU. No scheduler call, borrowed buffer or interrupt
        // handler can enter this device between publication and completion.
        // The monitor only accesses this CPU's window while it is stopped.
        unsafe {
            let data = header.add(1).cast::<u8>();
            if let Payload::Exchange(src) = &payload {
                core::ptr::copy_nonoverlapping(src.as_ptr(), data, len);
            } else if let Payload::Write(src) = &payload {
                core::ptr::copy_nonoverlapping(src.as_ptr(), data, len);
            }
            header.write_volatile(Packet {
                request,
                length: len as u64,
                error: 5,
                reply: [0; 3],
            });
            #[cfg(session_write_probe)]
            super::LOCAL[cpu].disk_calls.fetch_add(1, core::sync::atomic::Ordering::Relaxed);
            time::notify_disk();
            let reply = header.read_volatile();
            if reply.error != 0 {
                return Err(Errno(u32::try_from(reply.error).unwrap_or(5)));
            }
            if let Payload::Read(dst) | Payload::Exchange(dst) = &mut payload {
                let n = reply.reply[0];
                if n > len as u64 {
                    return Err(Errno(5));
                }
                core::ptr::copy_nonoverlapping(data, dst.as_mut_ptr(), n as usize);
            }
            Ok(reply.reply)
        }
    }
}
pub(super) fn present() -> bool {
    word(23) != 0
}
pub(super) fn initialize() -> bool {
    word(26) == 1
}
pub(super) fn root() -> Result<(Vfs, Option<Remote>), Box<dyn core::error::Error>> {
    let start = word(24);
    let stride = word(25);
    let limit = if word(32) != 0 {
        word(33)
    } else if word(27) != 0 {
        word(28)
    } else if word(19) != 0 {
        word(20)
    } else {
        word(5)
    };
    if word(23) != VERSION
        || word(26) > 1
        || stride < 4096
        || stride % 4096 != 0
        || start % 4096 != 0
        || word(3).checked_add(word(4)).is_none_or(|n| start < n)
        || limit > word(5)
        || limit > word(2)
        || stride
            .checked_mul(CPUS as u64)
            .and_then(|n| start.checked_add(n))
            .is_none_or(|end| end > limit)
    {
        return Err("invalid disk grant".into());
    }
    let board = Board {
        start: (DIRECT + start) as usize,
        stride: stride as usize,
    };
    let remote = Remote::attach(Arc::new(board), initialize())?;
    let publish = initialize().then(|| remote.clone());
    Ok((
        Vfs::open_store(Box::new(remote), Default::default())?,
        publish,
    ))
}
