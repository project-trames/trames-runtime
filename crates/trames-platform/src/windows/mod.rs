// SPDX-License-Identifier: GPL-3.0-or-later
pub mod datagram;
pub use datagram::DatagramIo;
pub mod dns;
pub mod fd;
pub mod fs;
mod private_directory;
pub use private_directory::{private_directory, private_temporary_file};
pub mod icmp;
pub mod local_net;
pub mod local_record;
mod memory;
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
