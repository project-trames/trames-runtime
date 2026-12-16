// SPDX-License-Identifier: GPL-3.0-or-later
//! Only validated PCM geometry and the retained notification cross the device
//! boundary. The provider never receives the record, its FD or a user pointer.
use super::Notify;
use alloc::boxed::Box;

#[derive(Clone, Copy, Debug)]
pub struct Parameters {
    pub capture: bool,
    pub rate: u32,
    pub channels: u8,
    pub float32: bool,
    pub period_frames: u32,
    pub buffer_frames: u32,
}
pub trait Device: Send + Sync {
    fn capabilities(&self) -> u64;
    fn open(&self, params: Parameters, notify: Notify) -> Result<Box<dyn Pcm>, i64>;
}
pub enum Samples<'a> {
    Playback(&'a [u8]),
    Capture(&'a mut [u8]),
}
/// Calls must return without waiting for device progress. Retain the notification
/// for readiness, and release the original endpoint on stream destruction.
pub trait Pcm: Send {
    fn control(&mut self, operation: u64) -> i64;
    /// Return the complete bytes transferred or a negative errno.
    fn transfer(&mut self, samples: Samples<'_>) -> i64;
    fn status(&self) -> Result<[u64; 8], i64>;
}
pub(super) struct Stream {
    pcm: Box<dyn Pcm>,
    capture: bool,
}
impl Stream {
    pub(super) fn open(device: &dyn Device, a: &[u64; 16], notify: Notify) -> Result<Self, i64> {
        let params = Parameters {
            capture: a[1] != 0,
            rate: a[2] as u32,
            channels: a[3] as u8,
            float32: a[4] != 0,
            period_frames: a[5] as u32,
            buffer_frames: a[6] as u32,
        };
        Ok(Self {
            pcm: device.open(params, notify)?,
            capture: params.capture,
        })
    }
    pub(super) fn capture(&self) -> bool {
        self.capture
    }
    pub(super) fn control(&mut self, op: u64) -> i64 {
        self.pcm.control(op)
    }
    pub(super) fn transfer(&mut self, bytes: &mut [u8]) -> i64 {
        self.pcm.transfer(if self.capture {
            Samples::Capture(bytes)
        } else {
            Samples::Playback(bytes)
        })
    }
    pub(super) fn status(&self) -> Result<[u64; 8], i64> {
        self.pcm.status()
    }
}
