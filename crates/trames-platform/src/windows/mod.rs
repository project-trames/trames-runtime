// SPDX-License-Identifier: GPL-3.0-or-later
pub mod datagram;
pub use datagram::DatagramIo;
pub mod dns;
pub mod fd;
pub mod fs;
mod private_directory;
pub use private_directory::{private_directory, private_temporary_file};
mod extents;
pub mod icmp;
pub mod local_net;
pub mod local_record;
mod memory;
pub use extents::materialize_range;
mod native_pipe;
pub mod network;
mod peer_close;
pub mod socket_events;
mod timer;
pub use timer::{continuous_time, SleepTimer};
mod clock_change;
pub use clock_change::ClockChange;
pub mod unix_net;
pub use native_pipe::NativePipe;
pub use peer_close::PeerClose;
pub mod poller;
pub use memory::{
    file_allocated_bytes, file_key, file_length, mark_sparse, page_size, reserve_file,
    zero_file_range, Mapping,
};
pub use poller::{nfds_t, poll, pollfd, POLLERR, POLLHUP, POLLIN, POLLNVAL, POLLOUT, POLLPRI};
pub use system_libc::*;
// Logical protection bits consumed by shared software-view metadata. Native
// Windows mappings use PAGE_* directly, without conflating the two encodings.
pub const PROT_NONE: i32 = 0;
pub const PROT_READ: i32 = 1;
pub const PROT_WRITE: i32 = 2;
pub const PROT_EXEC: i32 = 4;
#[cfg(test)]
mod tests;

/// Physical memory capacity and current availability in bytes.
pub fn physical_memory() -> std::io::Result<(usize, usize)> {
    use windows_sys::Win32::System::SystemInformation::{GlobalMemoryStatusEx, MEMORYSTATUSEX};
    let mut info = MEMORYSTATUSEX {
        dwLength: std::mem::size_of::<MEMORYSTATUSEX>() as u32,
        ..Default::default()
    };
    // SAFETY: the SDK receives one initialized, correctly sized output record.
    if unsafe { GlobalMemoryStatusEx(&mut info) } == 0 {
        return Err(std::io::Error::last_os_error());
    }
    let total = usize::try_from(info.ullTotalPhys).map_err(std::io::Error::other)?;
    if total == 0 {
        return Err(std::io::Error::other("zero physical memory size"));
    }
    Ok((
        total,
        usize::try_from(info.ullAvailPhys)
            .unwrap_or(usize::MAX)
            .min(total),
    ))
}
