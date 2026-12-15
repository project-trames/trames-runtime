// SPDX-License-Identifier: GPL-3.0-or-later
//! File-cache hints share original descriptor metadata and one source/solo ABI.
use trames_vfs::Errno;

pub(crate) fn entry(number: u32) -> bool {
    matches!(number, 213 | 223)
}
pub(crate) fn call(
    number: u32,
    args: [u64; 6],
    file_type: Result<u32, Errno>,
) -> Result<u64, Errno> {
    trames_kernel::files::advice::call(number, args, file_type?)
}

#[cfg(test)]
#[path = "file_advice_tests.rs"]
mod tests;
