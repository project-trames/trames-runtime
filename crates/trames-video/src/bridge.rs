// SPDX-License-Identifier: GPL-3.0-or-later
//! Per-board native objects. Only immutable packets and scalar IDs cross the
//! monitor boundary. A decode job owns its callback even after decoder close.
use super::*;
use std::sync::Mutex as Lock;

type Decoder = Arc<Lock<native::Decoder>>;
pub type CompletionSink = Arc<dyn Fn(u64, i64) + Send + Sync>;

#[derive(Default)]
pub struct Bridge {
    next: AtomicU64,
    decoders: Lock<BTreeMap<u64, Decoder>>,
    frames: Lock<BTreeMap<u64, Arc<Job>>>,
}
impl Bridge {
    pub fn request(
        &self,
        op: u64,
        id: u64,
        a: &[u64; 16],
        input: &[u8],
        out: &mut Vec<u8>,
        done: CompletionSink,
    ) -> Result<u64, i64> {
        match op {
            0 => Ok(native::capabilities()),
            1 => {
                let width = u32::try_from(a[0]).map_err(|_| INVALID)?;
                let height = u32::try_from(a[1]).map_err(|_| INVALID)?;
                if width == 0 || height == 0 || a[2] > 2 {
                    return Err(INVALID);
                }
                let decoder = native::Decoder::with_codec(width, height, a[2] as u32)?;
                let key = self
                    .next
                    .try_update(Ordering::Relaxed, Ordering::Relaxed, |n| {
                        n.checked_add(1).filter(|v| *v <= i64::MAX as u64)
                    })
                    .map_err(|_| -75i64)?
                    + 1;
                self.decoders
                    .lock()
                    .unwrap()
                    .insert(key, Arc::new(Lock::new(decoder)));
                Ok(key)
            }
            2 => {
                let old = self.decoders.lock().unwrap().remove(&id);
                old.ok_or(MISSING)?;
                Ok(0)
            }
            3 => {
                let token = a[0];
                if token == 0 || a[1] == 0 || a[1] > 65536 || a[2] > 65536 {
                    return Err(INVALID);
                }
                let (config, rest) = input.split_at_checked(a[1] as usize).ok_or(INVALID)?;
                let (pps, bytes) = rest.split_at_checked(a[2] as usize).ok_or(INVALID)?;
                if bytes.is_empty() {
                    return Err(INVALID);
                }
                let decoder = self
                    .decoders
                    .lock()
                    .unwrap()
                    .get(&id)
                    .cloned()
                    .ok_or(MISSING)?;
                let job = Arc::new(Job {
                    result: Lock::new(None),
                    notify: Arc::new(|| {}),
                    graphics: Default::default(),
                    remote: Some(Arc::new(move |value| done(token, value))),
                });
                {
                    let mut frames = self.frames.lock().unwrap();
                    if frames.contains_key(&token) {
                        return Err(INVALID);
                    }
                    frames.insert(token, job.clone());
                }
                let mut decoder = decoder.lock().unwrap();
                if pps.is_empty() {
                    decoder.submit_bitstream(config, bytes.to_vec(), job)
                } else {
                    decoder.submit(config, pps, bytes.to_vec(), job)
                }
                Ok(0)
            }
            4 => {
                let frame = self.frame(id)?;
                *out = frame.native.readback()?;
                Ok(0)
            }
            5 => {
                let old = self.frames.lock().unwrap().remove(&id);
                old.ok_or(MISSING)?;
                Ok(0)
            }
            _ => Err(-38),
        }
    }
    pub fn frame(&self, id: u64) -> Result<Arc<Frame>, i64> {
        let job = self
            .frames
            .lock()
            .unwrap()
            .get(&id)
            .cloned()
            .ok_or(MISSING)?;
        job.completed().ok_or(PENDING)?
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn rejected_packets_never_retain_frames_or_post_completion() {
        let board = Bridge::default();
        let request = |op, token, config, pps, input: &[u8]| {
            let mut args = [0; 16];
            args[..3].copy_from_slice(&[token, config, pps]);
            board.request(
                op,
                4,
                &args,
                input,
                &mut Vec::new(),
                Arc::new(|_, _| panic!()),
            )
        };
        assert_eq!(request(1, 0, 16, 0, &[]), Err(INVALID));
        assert_eq!(request(3, 1, 2, 3, &[0; 4]), Err(INVALID));
        assert_eq!(request(3, 1, 2, 3, &[0; 5]), Err(INVALID));
        assert_eq!(request(3, 0, 2, 3, &[0; 6]), Err(INVALID));
        assert_eq!(request(3, 1, 2, 3, &[0; 6]), Err(MISSING));
        for op in [2, 4, 5] {
            assert_eq!(request(op, 0, 0, 0, &[]), Err(MISSING));
        }
        assert!(board.frames.lock().unwrap().is_empty());
    }
}
