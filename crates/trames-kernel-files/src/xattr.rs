// SPDX-License-Identifier: GPL-3.0-or-later
//! Inode-local extended attributes. Owners serialize mutations with other metadata edits.
use alloc::{collections::BTreeMap, vec::Vec};

pub type Attributes = BTreeMap<Vec<u8>, Vec<u8>>;
pub const XATTR_BUDGET: usize = 1024 * 1024;
pub const MAX: usize = 65536;
pub const COUNT: usize = 128;

pub fn trusted_attribute(name: &[u8]) -> bool {
    name.strip_prefix(b"trusted.")
        .is_some_and(|suffix| !suffix.is_empty())
}

pub fn user_attribute(name: &[u8]) -> bool {
    name.starts_with(b"user.") && name.len() > 5
}

pub fn xattr_size(attrs: &Attributes) -> usize {
    attrs.iter().map(|(k, v)| k.len() + 1 + v.len()).sum()
}

pub fn check_update(exists: bool, flags: u32, require_existing: bool) -> Result<(), u32> {
    if flags & !3 != 0 {
        Err(22)
    } else if exists && flags & 1 != 0 {
        Err(17)
    } else if !exists && (flags & 2 != 0 || require_existing) {
        Err(61)
    } else {
        Ok(())
    }
}

/// Check both creation and replacement before changing any live metadata.
pub fn update(
    attrs: &mut Attributes,
    name: Vec<u8>,
    value: Option<Vec<u8>>,
    flags: u32,
) -> Result<(), u32> {
    let old = attrs.get(&name);
    check_update(old.is_some(), flags, value.is_none())?;
    if let Some(value) = value {
        let base = xattr_size(attrs) - old.map_or(0, |v| name.len() + 1 + v.len());
        if old.is_none() && attrs.len() >= COUNT || base + name.len() + 1 + value.len() > MAX {
            return Err(28);
        }
        attrs.insert(name, value);
    } else {
        attrs.remove(&name);
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use alloc::vec;
    #[test]
    fn failed_replacement_preserves_binary_value() {
        let mut attrs = Attributes::new();
        let key = b"user.v".to_vec();
        let set = |attrs: &mut Attributes, len, flags| {
            update(attrs, key.clone(), Some(vec![0; len]), flags)
        };
        assert_eq!(set(&mut attrs, 0, 2), Err(61));
        assert_eq!(set(&mut attrs, 3, 1), Ok(()));
        assert_eq!(set(&mut attrs, 0, 1), Err(17));
        assert_eq!(set(&mut attrs, MAX, 2), Err(28));
        assert_eq!(attrs[&key], [0; 3]);
        assert_eq!(set(&mut attrs, MAX - key.len() - 1, 2), Ok(()));
        assert_eq!(xattr_size(&attrs), MAX);
        assert_eq!(update(&mut attrs, key, None, 0), Ok(()));
        assert!(attrs.is_empty());
    }
}
