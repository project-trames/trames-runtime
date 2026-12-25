// SPDX-License-Identifier: GPL-3.0-or-later
//! Monitor-side PCM endpoints. No user address, descriptor or guest lock
//! survives a call. Device callbacks only signal the original wake token.
use super::{native, Notify};
use alloc::{collections::BTreeMap, sync::Arc, vec::Vec};
use std::sync::Mutex;

struct Endpoint {
    stream: native::Stream,
    frame: usize,
}
#[derive(Default)]
pub struct Bridge {
    caps: u64,
    streams: Mutex<BTreeMap<u64, Arc<Mutex<Endpoint>>>>,
}
impl Bridge {
    pub fn new(caps: u64) -> Self {
        Self {
            caps: if cfg!(any(target_vendor = "apple", windows)) {
                caps & 3
            } else {
                0
            },
            ..Self::default()
        }
    }
    pub fn request(
        &self,
        op: u64,
        id: u64,
        a: &[u64; 16],
        input: &[u8],
        out: &mut Vec<u8>,
        notify: impl FnOnce() -> Notify,
    ) -> Result<u64, i64> {
        if op == 0 {
            return Ok(self.caps);
        }
        if id == 0 {
            return Err(-22);
        }
        if op == 1 {
            super::validate(self.caps, a)?;
            let stream = native::Stream::new(a, notify())?;
            let frame = a[3] as usize * if a[4] == 0 { 2 } else { 4 };
            let mut streams = self.streams.lock().unwrap();
            if streams.contains_key(&id) {
                return Err(-17);
            }
            streams.insert(id, Arc::new(Mutex::new(Endpoint { stream, frame })));
            return Ok(0);
        }
        if op == 2 {
            let removed = self.streams.lock().unwrap().remove(&id);
            return removed.map(|_| 0).ok_or(-2);
        }
        let entry = self
            .streams
            .lock()
            .unwrap()
            .get(&id)
            .cloned()
            .ok_or(-2i64)?;
        let mut ep = entry.lock().unwrap();
        let result = match op {
            3..=5 | 8 => ep.stream.control(op),
            6 => {
                let capture = ep.stream.capture();
                if (capture && !input.is_empty()) || (!capture && a[1] != 0) {
                    return Err(-22);
                }
                let n = if capture { a[1] as usize } else { input.len() };
                if n > 65536 || !n.is_multiple_of(ep.frame) {
                    return Err(-22);
                }
                if capture {
                    out.resize(n, 0)
                } else {
                    out.extend_from_slice(input)
                }
                let done = ep.stream.transfer(out);
                out.truncate(if capture && done > 0 {
                    done as usize
                } else {
                    0
                });
                done
            }
            7 => {
                for x in ep.stream.status()? {
                    out.extend_from_slice(&x.to_le_bytes())
                }
                0
            }
            _ => return Err(-38),
        };
        if result < 0 {
            Err(result)
        } else {
            Ok(result as u64)
        }
    }
}
