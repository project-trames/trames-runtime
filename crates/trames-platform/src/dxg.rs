// SPDX-License-Identifier: GPL-3.0-or-later
//! Native D3DKMT discovery. No guest address or numeric host handle crosses this API.
use std::sync::Arc;

pub type Result<T> = std::result::Result<T, u32>;

pub trait Adapter: Send + Sync {
    /// Only pointer-free, explicitly admitted KMT query structures are supported.
    fn query(&self, kind: u32, data: &mut [u8]) -> Result<u32>;
}
pub struct AdapterInfo {
    pub adapter: Arc<dyn Adapter>,
    pub luid: u64,
    pub sources: u32,
    pub present_move_regions: bool,
}
pub trait Backend: Send + Sync {
    fn enumerate(&self, filter: u64) -> Result<Vec<AdapterInfo>>;
    fn open(&self, luid: u64) -> Result<AdapterInfo>;
}

#[cfg(windows)]
#[path = "dxg_windows.rs"]
mod native;

/// Native Windows only. Other hosts do not acquire a synthetic GPU device.
pub fn backend() -> Option<Arc<dyn Backend>> {
    #[cfg(windows)]
    {
        native::backend()
    }
    #[cfg(not(windows))]
    {
        None
    }
}
