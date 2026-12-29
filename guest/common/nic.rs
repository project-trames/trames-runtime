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
const SPLIT_V2: u64 = 0x54524d534e455432;
static READY: trames_shared::Published<alloc::sync::Weak<trames_net::virtio::Completions>> =
    trames_shared::Published::new();

pub(crate) fn enabled() -> bool {
    matches!(word(19), SPLIT_V1 | SPLIT_V2)
}
pub(crate) fn interrupt() {
    if let Some(events) = READY.get().and_then(alloc::sync::Weak::upgrade) {
        // SAFETY: the NIC's reserved window outlives all CPU interrupts.
        unsafe { events.interrupt() };
    }
}
pub(super) fn configure(vfs: &mut Vfs) -> Result<(), Box<dyn core::error::Error>> {
    configure_node(vfs, 2)
}
pub(super) fn configure_node(vfs: &mut Vfs, id: u8) -> Result<(), Box<dyn core::error::Error>> {
    if word(19) == 0 {
        vfs.configure_local_fabric(NetworkMode::Loopback)?;
        return Ok(());
    }
    let layout =
        Layout::new(word(21) as usize, word(22) as usize).ok_or("invalid virtqueue size")?;
    let offset = word(20);
    let end = word(5);
    let bytes = end.checked_sub(offset).ok_or("invalid network grant")?;
    let pairs = bytes / layout.bytes() as u64;
    if !enabled()
        || !bytes.is_multiple_of(layout.bytes() as u64)
        || if word(19) == SPLIT_V1 {
            pairs != 1
        } else {
            !(2..=word(16).min(u64::from(trames_net::virtio::MAX_PAIRS))).contains(&pairs)
        }
        || end > word(2)
        || (offset < LOW && end > LOW)
        || word(3)
            .checked_add(word(4))
            .is_none_or(|input| offset < input)
    {
        return Err("invalid network grant".into());
    }
    let base = (DIRECT + offset) as usize;
    // SAFETY: the monitor allocated the aligned window between the
    // immutable launch prefix and the arena, exclusively for this NIC.
    // The board detaches its DMA backend before releasing the mapping.
    let nic = unsafe {
        Nic::new_pairs(
            base,
            physical(base as *mut u8),
            layout,
            pairs as u16,
            Arc::new(LinkSignal::default()),
            time::notify_net,
        )
    }
    .ok_or("invalid NIC alignment")?;
    let events = nic.completions();
    READY.set(events).map_err(|_| "duplicate network device")?;
    // Cover a completion between publishing RX descriptors and registering.
    interrupt();
    let fabric = Fabric::new().map_err(|e| trames_vfs::Errno(e.0))?;
    // The caller grants a two-way Ethernet segment. Ingress and egress
    // policies belong to the supplied attachment, not an outbound NAT.
    vfs.configure_virtual_network(&fabric, id, NetworkMode::Full)?;
    fabric
        .attach_nic(nic.with_id(id))
        .map_err(|e| trames_vfs::Errno(e.0))?;
    Ok(())
}
