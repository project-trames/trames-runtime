// SPDX-License-Identifier: GPL-3.0-or-later
//! Linux file_handle ABI. Only the filesystem can resolve the opaque bytes.
//! Nothing in a handle confers permission or names a host resource.
pub const MAX: usize = 128;
pub const UNIQUE: u32 = 1;
pub const CONNECT: u32 = 2;
pub const FID: u32 = 0x200;
pub const FOLLOW: u32 = 0x400;
pub const EMPTY: u32 = 0x1000;
const CONNECTED: u32 = 0x10000;
const DIRECTORY: u32 = 0x20000;

pub fn valid(flags: u32) -> bool {
    flags & !(UNIQUE | CONNECT | FID | FOLLOW | EMPTY) == 0
        && (flags & CONNECT == 0 || flags & (FID | EMPTY) == 0)
}

/// Header validation precedes descriptor lookup on open_by_handle_at.
pub fn length(header: u64) -> Result<usize, u32> {
    let len = header as u32 as usize;
    let kind = (header >> 32) as u32;
    if !(1..=MAX).contains(&len) || kind & !(0xffff | CONNECTED | DIRECTORY) != 0 {
        return Err(22);
    }
    Ok(len)
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Format {
    Kernfs,
    Shmem(u32),
    /// An identity-only file system has no inverse lookup.
    Identity,
}

impl Format {
    pub fn export(self, flags: u32) -> Result<Self, u32> {
        match self {
            Self::Identity if flags & FID == 0 => Err(95),
            Self::Shmem(_) if flags & CONNECT != 0 => Err(95),
            _ => Ok(self),
        }
    }

    pub fn encode(self, ino: u64, connected: bool, directory: bool) -> [u8; 20] {
        let mut bytes = [0; 20];
        let (len, mut kind): (u32, u32) = match self {
            Self::Kernfs => (8, 0xfe),
            Self::Shmem(_) => (12, 1),
            Self::Identity => (12, 0x81),
        };
        if connected {
            kind |= CONNECTED;
            if directory {
                kind |= DIRECTORY;
            }
        }
        bytes[..4].copy_from_slice(&len.to_le_bytes());
        bytes[4..8].copy_from_slice(&kind.to_le_bytes());
        if let Self::Shmem(generation) = self {
            bytes[8..12].copy_from_slice(&generation.to_le_bytes());
            bytes[12..].copy_from_slice(&ino.to_le_bytes());
        } else {
            bytes[8..16].copy_from_slice(&ino.to_le_bytes());
        }
        bytes
    }

    pub fn decode(self, kind: u32, bytes: &[u8]) -> Result<Key, u32> {
        let (offset, ty) = match self {
            Self::Kernfs => (0, 0xfe),
            Self::Shmem(generation)
                if bytes.get(..4) == Some(&generation.to_le_bytes()) && kind & CONNECTED == 0 =>
            {
                (4, 1)
            }
            _ => return Err(116),
        };
        if kind & 0xffff != ty || bytes.len() < offset + 8 {
            return Err(116);
        }
        Ok(Key {
            ino: u64::from_le_bytes(bytes[offset..offset + 8].try_into().unwrap()),
            connected: kind & CONNECTED != 0,
            directory: kind & DIRECTORY != 0,
        })
    }
}

#[derive(Debug, Eq, PartialEq)]
pub struct Key {
    pub ino: u64,
    pub connected: bool,
    pub directory: bool,
}

/// An undersized buffer gets just the header, including the required size.
pub fn output(bytes: &mut [u8; 20], capacity: u32) -> Result<usize, u32> {
    if capacity > MAX as u32 {
        return Err(22);
    }
    let len = bytes[0] as usize;
    if len > capacity as usize {
        bytes[4..8].copy_from_slice(&255u32.to_le_bytes());
        Ok(8)
    } else {
        Ok(8 + len)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn lengths_and_flag_domains() {
        assert!(valid(FOLLOW | EMPTY | UNIQUE | FID));
        assert!(!valid(CONNECT | EMPTY));
        assert!(!valid(CONNECT | FID));
        assert!(!valid(0x100));
        assert_eq!(length(0), Err(22));
        assert_eq!(length(129), Err(22));
        assert_eq!(length(128 | (0x300fe << 32)), Ok(128));
        assert_eq!(length(8 | (0x400fe << 32)), Err(22));
        let mut out = Format::Kernfs.encode(17, true, true);
        assert_eq!(output(&mut out, 129), Err(22));
        assert_eq!(output(&mut out, 7), Ok(8));
        assert_eq!(&out[..8], &[8, 0, 0, 0, 255, 0, 0, 0]);
    }

    #[test]
    fn handle_round_trip_and_wrong_filesystem() {
        let ino = 0x8172_4567_9876_1234;
        let mut bytes = Format::Kernfs.encode(ino, true, true);
        assert_eq!(output(&mut bytes, 8), Ok(16));
        assert_eq!(&bytes[4..8], &[0xfe, 0, 3, 0]);
        assert_eq!(
            Format::Kernfs.decode(0x300fe, &bytes[8..16]),
            Ok(Key {
                ino,
                connected: true,
                directory: true
            })
        );
        let fs = Format::Shmem(8);
        let mut bytes = fs.encode(ino, false, false);
        assert_eq!(output(&mut bytes, 128), Ok(20));
        assert_eq!(fs.decode(1, &bytes[8..]).unwrap().ino, ino);
        assert_eq!(fs.decode(1, &bytes[8..19]), Err(116));
        assert_eq!(Format::Shmem(9).decode(1, &bytes[8..]), Err(116));
        assert_eq!(Format::Kernfs.decode(1, &bytes[8..]), Err(116));
        assert_eq!(Format::Identity.decode(0x81, &bytes[8..]), Err(116));
        assert_eq!(Format::Identity.export(0), Err(95));
        assert_eq!(fs.export(CONNECT), Err(95));
    }
}
