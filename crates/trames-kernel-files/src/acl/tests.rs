// SPDX-License-Identifier: GPL-3.0-or-later
use super::*;
use crate::permission::{self, DAC_OVERRIDE, DAC_READ_SEARCH, FSETID};

struct User(u32, &'static [u32], u32);
impl Subject for User {
    fn fsuid(&self) -> u32 {
        self.0
    }
    fn in_group(&self, id: u32) -> bool {
        self.1.contains(&id)
    }
    fn inode_cap(&self, cap: u32, uid: u32, gid: u32) -> bool {
        assert_ne!(uid, u32::MAX);
        assert_ne!(gid, u32::MAX);
        cap == self.2
    }
}
fn inode(mode: u32) -> Inode {
    Inode {
        uid: 1,
        gid: 2,
        directory: false,
        mode,
    }
}
fn acl(entries: &[(u16, u16, u32)]) -> Vec<u8> {
    let mut bytes = 2u32.to_le_bytes().to_vec();
    for (tag, p, id) in entries {
        bytes.extend(tag.to_le_bytes());
        bytes.extend(p.to_le_bytes());
        bytes.extend(id.to_le_bytes());
    }
    bytes
}

#[test]
fn class_selection_and_capabilities_cover_all_mode_bits() {
    for mode in 0..=0o777 {
        for want in 0..=7 {
            for (user, shift) in [
                (User(1, &[2], 0), 6),
                (User(3, &[4, 2], 0), 3),
                (User(5, &[], 0), 0),
            ] {
                let got = inode(mode).allows(&user, want, || None, |_, _| unreachable!());
                assert_eq!(got, Ok((mode >> shift) & want == want));
            }
            let other = mode & want == want;
            for directory in [false, true] {
                let node = Inode {
                    directory,
                    ..inode(mode)
                };
                let check =
                    |cap| node.allows(&User(3, &[], cap), want, || None, |_, _| unreachable!());
                assert_eq!(
                    check(DAC_OVERRIDE),
                    Ok(other || directory || mode & 0o111 != 0 || want & 1 == 0)
                );
                assert_eq!(
                    check(DAC_READ_SEARCH),
                    Ok(other || (want & 2 == 0 && (directory || want & 1 == 0)))
                );
            }
        }
    }
}

#[test]
fn owner_and_unmapped_write_checks_skip_acl_and_capability_lookups() {
    let user = User(1, &[], DAC_OVERRIDE);
    assert_eq!(
        inode(0o400).allows(&user, 4, || panic!(), |_, _| panic!()),
        Ok(true)
    );
    let missing = Inode {
        gid: u32::MAX,
        ..inode(0o777)
    };
    assert_eq!(
        missing.allows(&user, 2, || panic!(), |_, _| panic!()),
        Ok(false)
    );
}

#[test]
fn mapped_named_subjects_and_groups_obey_mask_without_combining_grants() {
    let bytes = acl(&[
        (1, 7, 0),
        (2, 7, 41),
        (4, 4, 0),
        (8, 2, 42),
        (16, 6, 0),
        (32, 7, 0),
    ]);
    validate(&bytes).unwrap();
    let allows = |caller: &User, want| {
        inode(0o767).allows(
            caller,
            want,
            || Some(&bytes),
            |group, id| id + if group { 200 } else { 100 },
        )
    };
    let named = User(141, &[2], 0);
    assert_eq!(allows(&named, 6), Ok(true));
    assert_eq!(allows(&named, 1), Ok(false));
    let groups = User(3, &[2, 242], 0);
    assert_eq!(allows(&groups, 4), Ok(true));
    assert_eq!(allows(&groups, 2), Ok(true));
    assert_eq!(allows(&groups, 6), Ok(false));
    assert_eq!(allows(&groups, 1), Ok(false));
    assert_eq!(allows(&User(3, &[], 0), 7), Ok(true));
}

#[test]
fn daemon_replies_use_forward_mask_and_incomplete_entries_are_errors() {
    let bytes = acl(&[(16, 0, 0), (2, 6, 5), (16, 4, 0)]);
    decode(&bytes).unwrap();
    assert_eq!(validate(&bytes), Err(Error::Invalid));
    let check =
        |uid, want| inode(0o640).allows(&User(uid, &[], 0), want, || Some(&bytes), |_, id| id);
    assert_eq!(check(5, 4), Ok(true));
    assert_eq!(check(5, 2), Ok(false));
    assert_eq!(check(6, 4), Err(Error::Incomplete));
    assert_eq!(decode(&[2]), Err(Error::Invalid));
    assert_eq!(decode(&1u32.to_le_bytes()), Err(Error::Unsupported));
    assert_eq!(decode(&acl(&[(2, 7, u32::MAX)])), Err(Error::Invalid));
}

#[test]
fn inheritance_clips_mask_but_preserves_named_order_and_directory_defaults() {
    let create = |u, m, o| {
        acl(&[
            (1, u, 0),
            (2, 7, 151),
            (2, 5, 150),
            (4, 7, 0),
            (16, m, 0),
            (32, o, 0),
        ])
    };
    let original = create(7, 5, 2);
    validate(&original).unwrap();
    let mut mode = 0o102666;
    let child = inherit(Some(&original), true, &mut mode, 0o077);
    assert_eq!(mode, 0o102642);
    assert_eq!(child.default, Some(original.as_slice()));
    let mut bytes = child.access.unwrap();
    assert_eq!(bytes, create(6, 4, 2));
    chmod(&mut bytes, 0o601);
    assert_eq!(bytes, create(6, 0, 1));
    let simple = acl(&[(1, 7, 0), (4, 5, 0), (32, 2, 0)]);
    for bits in 0..=0o777 {
        let mut request = bits;
        let result = inherit(Some(&simple), false, &mut request, 0o077);
        assert!(result.access.is_none() && result.default.is_none());
        assert_eq!(request, bits & 0o752);
        let mut request = bits;
        assert!(inherit(None, false, &mut request, 0o077).access.is_none());
        assert_eq!(request, bits & 0o700);
    }
}

#[test]
fn setgid_inheritance_and_sticky_directory_checks_use_visible_owners() {
    for (caller, expected) in [
        (User(3, &[], 0), 0o750),
        (User(3, &[2], 0), 0o2750),
        (User(3, &[], FSETID), 0o2750),
    ] {
        let mut mode = 0o2750;
        assert!(permission::inherit_group(
            &caller,
            0o2777,
            false,
            &mut mode,
            || (1, 2)
        ));
        assert_eq!(mode, expected);
        let mut dir = 0o750;
        assert!(permission::inherit_group(
            &caller,
            0o2777,
            true,
            &mut dir,
            || panic!()
        ));
        assert_eq!(dir, 0o2750);
        assert!(!permission::sticky_remove(&caller, 1, 2, 2));
        assert!(permission::sticky_remove(&caller, 3, 2, 2));
    }
    assert!(permission::sticky_create(1, 1, 2, 0o1770, 3));
    assert!(!permission::sticky_create(1, 2, 2, 0o1770, 3));
    assert!(!permission::safe_hardlink_mode(0o102750));
    assert!(permission::safe_hardlink_mode(0o100640));
}
