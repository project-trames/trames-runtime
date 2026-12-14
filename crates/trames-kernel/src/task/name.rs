// SPDX-License-Identifier: GPL-3.0-or-later
//! A Linux comm value is local to a task. A clone copies all sixteen bytes.
pub const LEN: usize = 16;
pub type Name = [u8; LEN];

pub fn executable(path: &[u8]) -> Name {
    let base = path.rsplit(|&b| b == b'/').next().unwrap_or_default();
    let mut out = [0; LEN];
    let len = base.len().min(LEN - 1);
    out[..len].copy_from_slice(&base[..len]);
    out
}

/// Stop before the first inaccessible byte beyond a terminator or the
/// truncation boundary. Publish only after the entire import succeeds.
pub fn import(
    at: u64,
    mut read: impl FnMut(u64, &mut [u8]) -> Result<(), u32>,
) -> Result<Name, u32> {
    let mut bytes = [0; LEN];
    for (i, b) in bytes[..LEN - 1].iter_mut().enumerate() {
        read(
            at.checked_add(i as u64).ok_or(14u32)?,
            core::slice::from_mut(b),
        )?;
        if *b == 0 {
            break;
        }
    }
    Ok(bytes)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn basename_and_user_input_share_truncation() {
        let input = b"123456789012345\xff";
        let name = import(0, |i, v| {
            assert!(i < 15);
            v[0] = input[i as usize];
            Ok(())
        })
        .unwrap();
        assert_eq!(name, executable(b"/usr/bin/123456789012345\xff"));
        assert_eq!(name[15], 0);
        assert_eq!(import(u64::MAX, |_, _| Ok(())), Ok([0; 16]));
        assert_eq!(
            import(u64::MAX, |_, v| {
                v[0] = 1;
                Ok(())
            }),
            Err(14)
        );
    }
}
