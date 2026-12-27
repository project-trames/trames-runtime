// SPDX-License-Identifier: GPL-3.0-or-later
//! The monitor advertises DXG independently of display and Vulkan grants.
use alloc::{sync::Arc, vec::Vec};
use trames_memory::SharedMapping;
use trames_vfs::dxg::{wire, Backend};
use trames_vulkan::transport::Connector;

struct Board(Arc<Connector>);

pub(super) fn attach(link: &Arc<Connector>) -> Option<Arc<dyn Backend>> {
    wire::connect(Arc::new(Board(link.clone())))
}

// SAFETY: the GPU channel allocates fresh aligned frames, retains them by
// token, and releases them only on confirmed failure or a monitor retirement.
unsafe impl wire::Link for Board {
    fn call(
        &self,
        op: u64,
        id: u64,
        args: &mut [u64; 16],
        input: &[u8],
        expected: usize,
    ) -> Result<(u32, Vec<u8>), u32> {
        self.0.dxg(op, id, args, input, expected)
    }
    fn offer(&self, len: usize) -> Option<(u64, u64, SharedMapping)> {
        self.0.offer_dxg(len)
    }
    fn retain_pin(&self, token: u64, pin: trames_memory::PinnedBuffer) -> bool {
        self.0.retain_dxg_pin(token, pin)
    }
    fn retire(&self, token: u64) {
        self.0.retire_ram(token)
    }
}
