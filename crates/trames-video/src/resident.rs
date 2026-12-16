// SPDX-License-Identifier: GPL-3.0-or-later
//! Decoder transport owns compressed bytes and a single completion token.
//! No user-memory borrow, descriptor number or task follows an accepted job.
use super::{Job, INVALID, IO_ERROR};
use alloc::{sync::Arc, vec::Vec};
use trames_graphics::{Format, Image};
use trames_memory::PAGE_SIZE;

pub trait Device: Send + Sync {
    fn capabilities(&self) -> u64;
    fn open(&self, width: u32, height: u32, codec: u32) -> Result<Arc<dyn Decoder>, i64>;
}
pub trait Decoder: Send + Sync {
    /// Accept without waiting. Complete even if the surface has since closed.
    fn submit(&self, packet: Submission, completion: Completion);
}
pub struct Submission {
    pub configuration: Vec<u8>,
    /// H.264 picture parameters, empty for complete bitstreams.
    pub pps: Vec<u8>,
    pub data: Vec<u8>,
}
pub struct Completion(pub(super) Option<Arc<Job>>);
impl Completion {
    /// NV12 ownership passes to the original job, independent of surface reuse.
    pub fn finish(mut self, result: Result<[Arc<dyn Image>; 2], i64>) {
        let result = result
            .map_err(|e| if e < 0 { e } else { IO_ERROR })
            .and_then(Frame::new)
            .map(|native| Arc::new(super::Frame { native }));
        self.0.take().unwrap().finish(result);
    }
}
impl Drop for Completion {
    fn drop(&mut self) {
        if let Some(job) = self.0.take() {
            job.finish(Err(IO_ERROR));
        }
    }
}
pub(super) struct Frame {
    pub(super) planes: [Arc<dyn Image>; 2],
}
impl Frame {
    fn new(planes: [Arc<dyn Image>; 2]) -> Result<Self, i64> {
        let [y, uv] = planes.each_ref().map(|p| p.info());
        if y.width == 0
            || y.height == 0
            || y.format != Format::R8
            || uv.format != Format::Rg8
            || uv.width != y.width.div_ceil(2)
            || uv.height != y.height.div_ceil(2)
        {
            return Err(INVALID);
        }
        for info in [y, uv] {
            let row = u64::from(info.width) * u64::from(info.format.bytes());
            if info.pitch < row
                || info
                    .pitch
                    .checked_mul(info.height.into())
                    .is_none_or(|n| n > info.size)
            {
                return Err(INVALID);
            }
        }
        Ok(Self { planes })
    }
    pub(super) fn dimensions(&self) -> (u32, u32) {
        let info = self.planes[0].info();
        (info.width, info.height)
    }
    pub(super) fn readback(&self) -> Result<Vec<u8>, i64> {
        let mut bytes = Vec::new();
        for plane in &self.planes {
            let info = plane.info();
            let row = info.width as usize * info.format.bytes() as usize;
            let len = row.checked_mul(info.height as usize).ok_or(INVALID)?;
            let start = bytes.len();
            bytes.try_reserve_exact(len).map_err(|_| -12i64)?;
            bytes.resize(start + len, 0);
            let length = info
                .size
                .checked_next_multiple_of(PAGE_SIZE)
                .ok_or(INVALID)?;
            let pages = plane
                .cpu_pages(0, length)
                .map_err(|e| -i64::from(e.raw_os_error().unwrap_or(5)))?;
            for (y, mut dst) in bytes[start..].chunks_exact_mut(row).enumerate() {
                let mut pos = y as u64 * info.pitch;
                while !dst.is_empty() {
                    let at = (pos % PAGE_SIZE) as usize;
                    let count = dst.len().min(PAGE_SIZE as usize - at);
                    pages
                        .get((pos / PAGE_SIZE) as usize)
                        .ok_or(IO_ERROR)?
                        .read(at, &mut dst[..count])
                        .map_err(|_| IO_ERROR)?;
                    dst = &mut dst[count..];
                    pos += count as u64;
                }
            }
        }
        Ok(bytes)
    }
}
