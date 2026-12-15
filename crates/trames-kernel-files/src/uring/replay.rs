// SPDX-License-Identifier: GPL-3.0-or-later
//! Resumable ring resource imports. The structural decoder is deterministic
//! for a fixed argument tuple and a fixed prefix of successful observations.
//! Replay that prefix in order. Repeated reads at the same user address
//! are distinct observations, including when arrays overlap.
use super::{
    buffers::Allocation,
    registration::{Authority, Registry, Retired},
    resources::{Import, Source},
    Errno,
};
use alloc::vec::Vec;

struct Output {
    address: u64,
    bytes: Vec<u8>,
    done: usize,
}
pub struct Journal<F, B> {
    bytes: Vec<u8>,
    files: Vec<(u32, F)>,
    buffers: Vec<(u64, u64, B)>,
    output: Option<Output>,
}
impl<F, B> Default for Journal<F, B> {
    fn default() -> Self {
        Self {
            bytes: Vec::new(),
            files: Vec::new(),
            buffers: Vec::new(),
            output: None,
        }
    }
}
impl<F: Clone, B: Clone> Journal<F, B> {
    pub fn register<D>(
        &mut self,
        mut registry: Registry<'_, F, B, D>,
        args: [u64; 6],
        nofile: u32,
        owner: u64,
        source: &mut impl Authority<File = F, Buffer = B, Descriptors = D>,
    ) -> (Import<u64>, Retired<F, B, D>) {
        registry.register(
            args,
            nofile,
            owner,
            &mut Replay {
                source,
                log: self,
                cursor: 0,
                file: 0,
                pin: 0,
            },
        )
    }
    /// After a successful import no more table access is required, even
    /// if the output page has to be fetched or the group is unregistered.
    pub fn copy_out(&mut self, mut write: impl FnMut(u64, &[u8]) -> Import<()>) -> Import<()> {
        if let Some(out) = &mut self.output {
            while out.done < out.bytes.len() {
                let (at, n) = fragment(out.address, out.done, out.bytes.len())?;
                write(at, &out.bytes[out.done..out.done + n])?;
                out.done += n;
            }
        }
        Ok(())
    }
}
fn fragment(base: u64, start: usize, len: usize) -> Import<(u64, usize)> {
    let at = base.checked_add(start as u64).ok_or(Errno(14))?;
    Ok((at, (len - start).min(4096 - (at as usize & 4095))))
}

struct Replay<'a, S: Source> {
    source: &'a mut S,
    log: &'a mut Journal<S::File, S::Buffer>,
    cursor: usize,
    file: usize,
    pin: usize,
}
impl<S: Authority> Source for Replay<'_, S>
where
    S::File: Clone,
    S::Buffer: Clone,
{
    type File = S::File;
    type Buffer = S::Buffer;
    fn read<const N: usize>(&mut self, at: u64) -> Import<[u8; N]> {
        let mut bytes = [0; N];
        self.read_bytes(at, &mut bytes)?;
        Ok(bytes)
    }
    fn file(&mut self, fd: u32) -> Import<Self::File> {
        let i = self.file;
        self.file += 1;
        if let Some((original, file)) = self.log.files.get(i) {
            debug_assert_eq!(*original, fd);
            return Ok(file.clone());
        }
        self.log.files.try_reserve(1).map_err(|_| Errno(12))?;
        let file = self.source.file(fd)?;
        self.log.files.push((fd, file.clone()));
        Ok(file)
    }
    fn pin(&mut self, base: u64, len: u64) -> Import<Self::Buffer> {
        let i = self.pin;
        self.pin += 1;
        if let Some((address, size, buffer)) = self.log.buffers.get(i) {
            debug_assert_eq!((*address, *size), (base, len));
            return Ok(buffer.clone());
        }
        self.log.buffers.try_reserve(1).map_err(|_| Errno(12))?;
        let buffer = self.source.pin(base, len)?;
        self.log.buffers.push((base, len, buffer.clone()));
        Ok(buffer)
    }
}
impl<S: Authority> Authority for Replay<'_, S>
where
    S::File: Clone,
    S::Buffer: Clone,
{
    type Descriptors = S::Descriptors;
    fn read_bytes(&mut self, address: u64, bytes: &mut [u8]) -> Import<()> {
        let cached = bytes.len().min(self.log.bytes.len() - self.cursor);
        bytes[..cached].copy_from_slice(&self.log.bytes[self.cursor..self.cursor + cached]);
        self.cursor += cached;
        let mut done = cached;
        while done < bytes.len() {
            let (at, n) = fragment(address, done, bytes.len())?;
            self.log.bytes.try_reserve(n).map_err(|_| Errno(12))?;
            self.source.read_bytes(at, &mut bytes[done..done + n])?;
            self.log.bytes.extend_from_slice(&bytes[done..done + n]);
            self.cursor += n;
            done += n;
        }
        Ok(())
    }
    fn write_bytes(&mut self, address: u64, bytes: &[u8]) -> Import<()> {
        // Only PROBE and PBUF_STATUS produce output here, one record each.
        debug_assert!(self.log.output.is_none());
        self.log.output = Some(Output {
            address,
            bytes: bytes.to_vec(),
            done: 0,
        });
        Ok(())
    }
    fn is_event_file(&self, file: &Self::File) -> bool {
        self.source.is_event_file(file)
    }
    fn descriptors(&mut self, a: Allocation) -> Import<Self::Descriptors> {
        self.source.descriptors(a)
    }
}
