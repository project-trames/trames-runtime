// SPDX-License-Identifier: GPL-3.0-or-later
use trames_memory::{CopiedOutput, CpuMemory, MemoryError};
use trames_shared::prelude::*;
use trames_vfs::{Credentials, Errno, KeyRegistry, SessionKeys};

pub fn keyctl(
    keys: &SessionKeys,
    registry: &KeyRegistry,
    c: &Credentials,
    a: [u64; 6],
    memory: &mut impl CpuMemory,
) -> Result<u64, Errno> {
    key_syscall(219, keys, registry, c, a, memory)
}
struct Import<'a, M>(&'a M);
impl<M: CpuMemory> trames_kernel::files::keyrings::Input for Import<'_, M> {
    fn string(&self, at: u64, limit: usize) -> Result<Vec<u8>, Errno> {
        self.0
            .read_c_string(at, limit)
            .map_err(|error| Errno(if error == MemoryError::Limit { 22 } else { 14 }))
    }
    fn bytes(&self, at: u64, size: usize) -> Result<Vec<u8>, Errno> {
        let mut bytes = vec![0; size];
        self.0.read(at, &mut bytes).map_err(|_| Errno(14))?;
        Ok(bytes)
    }
}
pub fn key_syscall(
    number: u32,
    keys: &SessionKeys,
    registry: &KeyRegistry,
    c: &Credentials,
    a: [u64; 6],
    memory: &mut impl CpuMemory,
) -> Result<u64, Errno> {
    let mut output = CopiedOutput::default();
    let (value, _key) = prepare(number, keys, registry, c, a, memory, &mut output)?;
    output.progress(memory).map_err(|_| Errno(14))?;
    Ok(value)
}
pub(crate) fn prepare(
    number: u32,
    keys: &SessionKeys,
    registry: &KeyRegistry,
    c: &Credentials,
    a: [u64; 6],
    memory: &impl CpuMemory,
    output: &mut CopiedOutput,
) -> Result<(u64, Option<trames_vfs::KeyLease>), Errno> {
    let reply = keys.syscall(registry, c, number, a, &Import(memory))?;
    if let Some((at, bytes)) = reply.output {
        output.push(at, bytes);
    }
    if let Some((at, len)) = reply.zero {
        output.push_zero(at, len);
    }
    Ok((reply.value, reply.lease))
}
