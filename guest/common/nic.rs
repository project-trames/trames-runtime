// SPDX-License-Identifier: GPL-3.0-or-later
//! Board-discovered Ethernet device. A zero capability leaves the Session
//! isolated. No address or device permission comes from the user image.
use super::{physical, time, word, DIRECT, LOW};
use alloc::{boxed::Box, sync::Arc};
use trames_net::{
    virtio::{Layout, Nic},
    Fabric, LinkSignal,
};
use trames_vfs::{NetworkMode, Vfs};

const SPLIT_V1: u64 = 0x54524d534e455431;
static READY: trames_shared::Published<Arc<LinkSignal>> = trames_shared::Published::new();

pub(crate) fn enabled() -> bool {
    word(19) == SPLIT_V1
}
pub(crate) fn interrupt() {
    if let Some(signal) = READY.get() {
        signal.wake();
    }
}
pub(super) fn configure(vfs: &mut Vfs) -> Result<(), Box<dyn core::error::Error>> {
    if word(19) == 0 {
        vfs.configure_local_fabric(NetworkMode::Loopback)?;
        return Ok(());
    }
    let layout =
        Layout::new(word(21) as usize, word(22) as usize).ok_or("invalid virtqueue size")?;
    let offset = word(20);
    let end = offset
        .checked_add(layout.bytes() as u64)
        .ok_or("invalid network grant")?;
    if !enabled()
        || end != word(5)
        || end > word(2)
        || (offset < LOW && end > LOW)
        || word(3)
            .checked_add(word(4))
            .is_none_or(|input| offset < input)
    {
        return Err("invalid network grant".into());
    }
    let base = (DIRECT + offset) as usize;
    let signal = Arc::new(LinkSignal::default());
    READY
        .set(signal.clone())
        .map_err(|_| "duplicate network device")?;
    // SAFETY: the monitor allocated the aligned window between the
    // immutable launch prefix and the arena, exclusively for this NIC.
    // The board detaches its DMA backend before releasing the mapping.
    let nic = unsafe {
        Nic::new(
            base,
            physical(base as *mut u8),
            layout,
            signal,
            time::notify_net,
        )
    }
    .ok_or("invalid NIC alignment")?;
    let fabric = Fabric::new().map_err(|e| trames_vfs::Errno(e.0))?;
    // The caller grants a two-way Ethernet segment. Ingress and egress
    // policies belong to the supplied attachment, not an outbound NAT.
    vfs.configure_virtual_network(&fabric, 2, NetworkMode::Full)?;
    fabric
        .attach_link(Box::new(nic), false)
        .map_err(|e| trames_vfs::Errno(e.0))?;
    Ok(())
}
