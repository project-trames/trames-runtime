// SPDX-License-Identifier: GPL-3.0-or-later
//! The eventfd and its lifetime stay in the guest. The monitor sees only a
//! unique wake token, PCM geometry and frame-aligned transfers.
use alloc::{boxed::Box, collections::BTreeMap, sync::Arc};
use trames_audio::{Device, Notify, Parameters, Pcm, Samples};
use trames_shared::{state::Slot, Published};
use trames_vulkan::transport::Connector;

static LIVE: Published<Slot<BTreeMap<u64, Notify>>> = Published::new();

pub(super) fn wake(token: u64) -> bool {
    let Some(notify) = LIVE
        .get()
        .and_then(|live| live.with(|all| all.get(&token).cloned()))
    else {
        return false;
    };
    notify.notify();
    true
}
struct Board {
    link: Arc<Connector>,
    caps: u64,
}
pub(super) fn attach(link: &Arc<Connector>) -> Option<Arc<dyn Device>> {
    let caps = link.audio(0, 0, [0; 16], &[], 0).ok()?.0 & 3;
    (caps != 0).then(|| {
        Arc::new(Board {
            link: link.clone(),
            caps,
        }) as Arc<dyn Device>
    })
}
struct Stream {
    link: Arc<Connector>,
    token: u64,
}
impl Device for Board {
    fn capabilities(&self) -> u64 {
        self.caps
    }
    fn open(&self, p: Parameters, notify: Notify) -> Result<Box<dyn Pcm>, i64> {
        let token = self.link.events().grant().map_err(|_| -75i64)?;
        let mut a = [0; 16];
        a[1..7].copy_from_slice(&[
            p.capture as u64,
            p.rate.into(),
            p.channels.into(),
            p.float32 as u64,
            p.period_frames.into(),
            p.buffer_frames.into(),
        ]);
        let live = LIVE.get_or_publish(Default::default);
        live.with(|all| all.insert(token, notify));
        if let Err(e) = self.link.audio(1, token, a, &[], 0) {
            live.with(|all| all.remove(&token));
            return Err(e);
        }
        Ok(Box::new(Stream {
            link: self.link.clone(),
            token,
        }))
    }
}
impl Drop for Stream {
    fn drop(&mut self) {
        LIVE.get().unwrap().with(|all| all.remove(&self.token));
        let _ = self.link.audio(2, self.token, [0; 16], &[], 0);
    }
}
impl Pcm for Stream {
    fn control(&mut self, op: u64) -> i64 {
        self.link
            .audio(op, self.token, [0; 16], &[], 0)
            .map_or_else(|e| e, |(n, _)| n as i64)
    }
    fn transfer(&mut self, samples: Samples<'_>) -> i64 {
        let mut a = [0; 16];
        let (input, n) = match &samples {
            Samples::Capture(dst) => (&[][..], dst.len()),
            Samples::Playback(src) => (*src, 0),
        };
        a[1] = n as u64;
        match self.link.audio(6, self.token, a, input, n) {
            Err(e) => e,
            Ok((done, data)) => {
                if let Samples::Capture(dst) = samples {
                    if data.len() != done as usize || data.len() > dst.len() {
                        return -5;
                    }
                    dst[..data.len()].copy_from_slice(&data);
                }
                done as i64
            }
        }
    }
    fn status(&self) -> Result<[u64; 8], i64> {
        let (_, data) = self.link.audio(7, self.token, [0; 16], &[], 64)?;
        if data.len() != 64 {
            return Err(-5);
        }
        Ok(core::array::from_fn(|i| {
            u64::from_le_bytes(data[i * 8..i * 8 + 8].try_into().unwrap())
        }))
    }
}
