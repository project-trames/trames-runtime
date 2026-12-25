// SPDX-License-Identifier: GPL-3.0-or-later
//! The device window carries compressed samples. The returned frame stays
//! on the host until the final plane (including any exported FD) is dropped.
use alloc::{collections::BTreeMap, sync::Arc};
use trames_shared::{state::Slot, Published};
use trames_video::{Completion, Decoder, Device, Submission};
use trames_vulkan::transport::Connector;

struct Board {
    link: Arc<Connector>,
    caps: u64,
}
static PENDING: Published<Slot<BTreeMap<u64, Completion>>> = Published::new();

pub(super) fn attach(link: &Arc<Connector>) -> (bool, Option<Arc<dyn Device>>) {
    // Older monitors only have a Vulkan endpoint.
    let Ok((flags, _)) = link.video(0, 0, [0; 16], &[], 0) else {
        return (true, None);
    };
    let caps = flags & 0x107;
    let device = (caps & 7 != 0).then(|| {
        PENDING.get_or_publish(Default::default);
        Arc::new(Board {
            link: link.clone(),
            caps,
        }) as Arc<dyn Device>
    });
    (flags & (1 << 32) != 0, device)
}

struct Stream {
    link: Arc<Connector>,
    id: u64,
}
impl Device for Board {
    fn capabilities(&self) -> u64 {
        self.caps
    }
    fn open(&self, width: u32, height: u32, codec: u32) -> Result<Arc<dyn Decoder>, i64> {
        let mut a = [0; 16];
        a[..3].copy_from_slice(&[width.into(), height.into(), codec.into()]);
        let (id, _) = self.link.video(1, 0, a, &[], 0)?;
        Ok(Arc::new(Stream {
            link: self.link.clone(),
            id,
        }))
    }
}
impl Drop for Stream {
    fn drop(&mut self) {
        let _ = self.link.video(2, self.id, [0; 16], &[], 0);
    }
}
impl Decoder for Stream {
    fn submit(&self, packet: Submission, completion: Completion) {
        let Ok(token) = self.link.events().grant() else {
            return completion.finish(Err(-75));
        };
        let mut a = [0; 16];
        a[..3].copy_from_slice(&[
            token,
            packet.configuration.len() as u64,
            packet.pps.len() as u64,
        ]);
        let mut data = packet.configuration;
        if data
            .try_reserve_exact(packet.pps.len() + packet.data.len())
            .is_err()
        {
            return completion.finish(Err(-12));
        }
        data.extend_from_slice(&packet.pps);
        data.extend_from_slice(&packet.data);
        let pending = PENDING.get().unwrap();
        pending.with(|jobs| jobs.insert(token, completion));
        if let Err(e) = self.link.video(3, self.id, a, &data, 0) {
            if let Some(job) = pending.with(|jobs| jobs.remove(&token)) {
                job.finish(Err(e));
            }
        }
    }
}
pub(super) fn complete(token: u64, value: i64) {
    let Some(job) = PENDING
        .get()
        .and_then(|p| p.with(|jobs| jobs.remove(&token)))
    else {
        return;
    };
    let frame = Arc::new(Frame {
        link: super::gpu::connector().unwrap(),
        token,
    });
    if value < 0 {
        return job.finish(Err(value));
    }
    let w = (value >> 32) as u32;
    let h = value as u32;
    job.finish(trames_video::lazy_nv12(
        w,
        h,
        token,
        Arc::new(move |len| {
            frame
                .link
                .video(4, frame.token, [0; 16], &[], len)
                .map(|(_, data)| data)
        }),
    ));
}
struct Frame {
    link: Arc<Connector>,
    token: u64,
}
impl Drop for Frame {
    fn drop(&mut self) {
        let _ = self.link.video(5, self.token, [0; 16], &[], 0);
    }
}
