// SPDX-License-Identifier: GPL-3.0-or-later
//! Bind a persistent capability grant to its exact object bytes. Deferred
//! revocation may lose an unlink on power loss; an old grant must never then
//! authorize modified bytes. Digest work is cold set/recovery, not each write.
use super::*;
use sha2::{Digest, Sha256};
const MAGIC: &[u8; 8] = b"TRMCAP01";
pub(super) fn digest(store: &dyn StoreIo, inode: u64) -> Result<[u8; 32]> {
    let mut file = store.read(Key::Data(inode))?;
    let mut hash = Sha256::new();
    let mut buffer = [0u8; 16384];
    loop {
        let n = file.read(&mut buffer).map_err(host_errno)?;
        if n == 0 {
            break;
        }
        hash.update(&buffer[..n]);
    }
    Ok(hash.finalize().into())
}
pub(super) fn encode(backing: &DiskBacking, caps: file_caps::FileCaps) -> Result<Vec<u8>> {
    encode_digest(caps, digest(backing.store()?, backing.inode)?)
}
pub(super) fn encode_digest(caps: file_caps::FileCaps, digest: [u8; 32]) -> Result<Vec<u8>> {
    let record = caps.encode(&UserNamespace::default())?;
    let mut out = MAGIC.to_vec();
    out.extend((record.len() as u32).to_le_bytes());
    out.extend(record);
    out.extend(digest);
    Ok(out)
}
pub(super) fn decode(
    store: &dyn StoreIo,
    inode: u64,
    bytes: &[u8],
) -> Result<(Option<file_caps::FileCaps>, bool)> {
    if matches!(bytes.len(), 20 | 24) {
        return file_caps::FileCaps::parse(bytes, &UserNamespace::default())
            .map(|c| (Some(c), true));
    }
    if !matches!(bytes.len(), 64 | 68) || bytes.get(..8) != Some(MAGIC) {
        return Err(Errno(22));
    }
    let n = u32::from_le_bytes(bytes[8..12].try_into().unwrap()) as usize;
    if !matches!(n, 20 | 24) || bytes.len() != 12 + n + 32 {
        return Err(Errno(22));
    }
    let caps = file_caps::FileCaps::parse(&bytes[12..12 + n], &UserNamespace::default())?;
    Ok((
        (digest(store, inode)?.as_slice() == &bytes[12 + n..]).then_some(caps),
        false,
    ))
}
