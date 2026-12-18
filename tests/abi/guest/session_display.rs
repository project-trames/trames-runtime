// SPDX-License-Identifier: GPL-3.0-or-later
//! Device fixture, linked only into the display probe. A single occupied
//! fragment blocks the writer until the reader has consumed it.
use alloc::{collections::VecDeque, sync::Arc, vec::Vec};
use core::sync::atomic::{AtomicU64, Ordering::Relaxed};
use trames_shared::{io, state::Slot, Readiness, SharedFile};
use trames_vfs::{DisplayDevice, DisplayPort, DisplayRight};

#[derive(Default)]
pub struct Device(AtomicU64);
type Port = Arc<dyn DisplayPort>;
struct Packet {
    bytes: Vec<u8>,
    rights: Vec<DisplayRight>,
}
#[derive(Default)]
struct Queue {
    state: Slot<(Option<Packet>, bool)>,
    readable: Arc<Readiness>,
    writable: Arc<Readiness>,
}
struct Endpoint(Arc<Queue>, bool);
impl Drop for Endpoint {
    fn drop(&mut self) {
        if self.1 {
            self.0.state.with(|s| s.1 = true);
            self.0.readable.notify_atomic();
        }
    }
}
impl DisplayPort for Endpoint {
    fn send_msg(&self, bytes: &[u8], rights: &[DisplayRight]) -> io::Result<usize> {
        let n = bytes.len().min(31);
        let mut packet = Some(Packet {
            bytes: bytes[..n].to_vec(),
            rights: rights.to_vec(),
        });
        self.0.state.with(|s| {
            if s.0.is_some() {
                return Err(io::Error::from_raw_os_error(11));
            }
            s.0 = packet.take();
            Ok(())
        })?;
        self.0.readable.notify_atomic();
        Ok(n)
    }
    fn rcv_msg(&self, bytes: &mut [u8], rights: &mut VecDeque<DisplayRight>) -> io::Result<usize> {
        let (packet, closed) = self.0.state.with(|s| (s.0.take(), s.1));
        let Some(packet) = packet else {
            return if closed {
                Ok(0)
            } else {
                Err(io::Error::from_raw_os_error(11))
            };
        };
        let n = packet.bytes.len();
        bytes[..n].copy_from_slice(&packet.bytes);
        rights.extend(packet.rights);
        self.0.writable.notify_atomic();
        Ok(n)
    }
    fn changes(&self, write: bool) -> &Arc<Readiness> {
        if write {
            &self.0.writable
        } else {
            &self.0.readable
        }
    }
    fn ready(&self, write: bool) -> bool {
        self.0.state.with(|s| s.1 || s.0.is_none() == write)
    }
}
impl DisplayDevice for Device {
    fn connect(&self, _: [u32; 3], _: bool) -> io::Result<(u64, Port)> {
        Ok((
            self.0.fetch_add(1, Relaxed) + 1,
            Arc::new(Endpoint(Arc::default(), false)),
        ))
    }
    fn pipe_pair(&self) -> io::Result<(Port, Port)> {
        let q = Arc::<Queue>::default();
        Ok((
            Arc::new(Endpoint(q.clone(), false)),
            Arc::new(Endpoint(q, true)),
        ))
    }
    fn surface_token(&self, _: &SharedFile) -> io::Result<u64> {
        Err(io::Error::from_raw_os_error(95))
    }
    fn dispatch(&self) {}
}
