// SPDX-License-Identifier: GPL-3.0-or-later
//! Anonymous-resource ABI over the real shared Files domain.
use crate::Linux;
use trames_memory::{CpuMemory, MemoryError, PageFault, ADDRESS_LIMIT, PAGE_SIZE};
use trames_vfs::{DescriptorFactory, Errno};
pub(super) fn call(
    factory: &DescriptorFactory,
    number: u32,
    a: [u64; 6],
    memory: &mut impl CpuMemory,
) -> Option<Result<u64, Errno>> {
    Some(match number {
        20 => factory.epoll_create(a[0] as u32).map(u64::from),
        280 => crate::bpf::call(factory, a, memory),
        74 => {
            let mask = match Linux::signalfd_parameters(a, memory) {
                Ok(mask) => mask,
                Err(error) => return Some(Err(error)),
            };
            factory
                .signalfd(a[0] as i32, mask, a[3] as u32)?
                .map(u64::from)
        }
        198 => factory
            .socket(a[0] as u32, a[1] as u32, a[2] as u32)
            .map(u64::from),
        59 | 199 => pair(factory, number, a, memory),
        19 => factory.eventfd(a[0] as u32, a[1] as u32).map(u64::from),
        26 => factory.inotify_init(a[0] as u32).map(u64::from),
        85 => factory.timerfd(a[0] as u32, a[1] as u32).map(u64::from),
        _ => return None,
    })
}

/// Both descriptors stay reserved and invisible until the last output byte
/// is committed. Dropping a suspended or failed call rolls both back.
pub(super) struct Pair {
    prepared: Option<trames_vfs::PreparedPair>,
    address: u64,
    copied: usize,
}
impl Pair {
    pub(super) fn new(
        factory: &DescriptorFactory,
        number: u32,
        a: [u64; 6],
    ) -> Result<Self, Errno> {
        let (prepared, address) = match number {
            59 => (factory.prepare_pipe(a[1] as u32)?, a[0]),
            199 => (
                factory.prepare_local_pair(a[0] as u32, a[1] as u32, a[2] as u32)?,
                a[3],
            ),
            _ => unreachable!(),
        };
        Ok(Self::from_prepared(prepared, address))
    }
    pub(super) fn from_prepared(prepared: trames_vfs::PreparedPair, address: u64) -> Self {
        Self {
            prepared: Some(prepared),
            address,
            copied: 0,
        }
    }
    pub(super) fn progress(
        &mut self,
        memory: &mut impl CpuMemory,
    ) -> Result<Result<u64, Errno>, PageFault> {
        let numbers = self.prepared.as_ref().unwrap().numbers();
        // A COW page may need the owning address space even for an aligned
        // stack destination. Never turn that wait into a permanent EFAULT.
        while self.copied < 8 {
            let Some(at) = self
                .address
                .checked_add(self.copied as u64)
                .filter(|&at| at < ADDRESS_LIMIT)
            else {
                return Ok(Err(Errno(14)));
            };
            let offset = self.copied % 4;
            let count = (4 - offset).min((PAGE_SIZE - at % PAGE_SIZE) as usize);
            let bytes = numbers[self.copied / 4].to_le_bytes();
            match memory.write(at, &bytes[offset..offset + count]) {
                Ok(()) => self.copied += count,
                Err(MemoryError::Pending(wait)) => return Err(wait),
                Err(_) => return Ok(Err(Errno(14))),
            }
        }
        Ok(self.prepared.take().unwrap().publish().map(|_| 0))
    }
}

pub(super) fn pair(
    factory: &DescriptorFactory,
    number: u32,
    args: [u64; 6],
    memory: &mut impl CpuMemory,
) -> Result<u64, Errno> {
    Pair::new(factory, number, args)?
        .progress(memory)
        .map_err(|_| Errno(14))?
}

impl Linux {
    pub fn signalfd(&mut self, a: [u64; 6], memory: &impl CpuMemory) -> Result<u64, Errno> {
        let mask = Self::signalfd_parameters(a, memory)?;
        self.vfs
            .signalfd(a[0] as i32, mask, a[3] as u32)
            .map(u64::from)
    }
    pub fn signalfd_parameters(a: [u64; 6], memory: &impl CpuMemory) -> Result<u64, Errno> {
        if a[2] != 8 {
            return Err(Errno(22));
        }
        Ok(u64::from_le_bytes(
            memory.read_array(a[1]).map_err(|_| Errno(14))?,
        ))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use trames_memory::{Memory, Permissions};
    #[test]
    fn owner_and_worker_creation_share_abi_flags_copyout_and_error_order() {
        for (number, args) in [
            (198, [1, 1, 0, 0, 0, 0]),
            (198, [1, 2, 0, 0, 0, 0]),
            (198, [1, 5, 0, 0, 0, 0]),
            (198, [1, 4, 0, 0, 0, 0]),
            (198, [1, 1, 6, 0, 0, 0]),
            (199, [1, 1, 0, 0x1000, 0, 0]),
            (199, [1, 2, 0, 0x1000, 0, 0]),
            (199, [1, 5, 0, 0x1000, 0, 0]),
            (199, [1, 1, 0, 0x1ffc, 0, 0]),
            (199, [2, 1, 0, 0x1000, 0, 0]),
            (199, [2, 1, 0, 0x9000, 0, 0]),
            (199, [1, 4, 6, 0x1000, 0, 0]),
            (199, [1, 1, 6, 0x1000, 0, 0]),
            (198, [2, 1, 0, 0, 0, 0]),
            (198, [2, 2, 17, 0, 0, 0]),
            (198, [16, 3, 0, 0, 0, 0]),
            (198, [2, 1, 17, 0, 0, 0]),
            (198, [2, 0xffff, 0, 0, 0, 0]),
            (198, [0xffff, 1, 0, 0, 0, 0]),
            (74, [u64::MAX, 0x1000, 8, 0, 0, 0]),
            (
                74,
                [
                    u64::MAX,
                    0x1000,
                    8,
                    trames_vfs::O_NONBLOCK as u64 | trames_vfs::O_CLOEXEC as u64,
                    0,
                    0,
                ],
            ),
            (74, [u64::MAX, 0x9000, 8, 0, 0, 0]),
            (74, [u64::MAX, 0x9000, 4, 0, 0, 0]),
            (74, [u64::MAX, 0x1000, 8, 1, 0, 0]),
            (74, [999, 0x1000, 8, 0, 0, 0]),
            (19, [7, 0, 0, 0, 0, 0]),
            (19, [0, 2, 0, 0, 0, 0]),
            (26, [0, 0, 0, 0, 0, 0]),
            (26, [1, 0, 0, 0, 0, 0]),
            (59, [0x1000, 0, 0, 0, 0, 0]),
            (59, [0x1ffc, 0, 0, 0, 0, 0]),
            (59, [0x1ffc, 1, 0, 0, 0, 0]),
            (59, [0x9000, 1, 0, 0, 0, 0]),
            (59, [0x1000, 1, 0, 0, 0, 0]),
        ] {
            let mut owner = Linux::new(0x10000);
            let worker = Linux::new(0x10000);
            let mut a = Memory::new(8192);
            a.map(0x1000, 4096, Permissions::RW).unwrap();
            a.write(0x1000, &[0x55; 8]).unwrap();
            let mut b = a.clone();
            let actual = call(&worker.vfs.descriptor_factory(), number, args, &mut a).unwrap();
            let expected = owner.syscall(
                number as u64,
                args,
                &mut b,
                &mut crate::CapturedOutput::default(),
            );
            assert_eq!(actual, expected, "{number} {args:?}");
            assert_eq!(
                a.read_array::<8>(0x1000).unwrap(),
                b.read_array::<8>(0x1000).unwrap()
            );
            assert_eq!(
                owner.vfs.fd_snapshot().len(),
                worker.vfs.fd_snapshot().len()
            );
        }
    }
}
