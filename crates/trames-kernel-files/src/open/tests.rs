// SPDX-License-Identifier: GPL-3.0-or-later
use super::*;
#[test]
fn legacy_masks_and_strict_rejects_without_truncating_high_bits() {
    let extra = 0x80000000;
    assert_eq!(
        OpenHow::legacy(extra | O_CREAT | O_ASYNC, u32::MAX).unwrap(),
        OpenHow::strict(u64::from(O_CREAT | O_ASYNC), 0o7777, 0).unwrap()
    );
    let path = OpenHow::legacy(O_PATH | O_CLOEXEC | O_CREAT | 2, 0o600).unwrap();
    assert_eq!((path.flags(), path.mode()), (O_PATH | O_CLOEXEC, 0));
    for flags in [
        1u64 << 32,
        u64::from(extra),
        u64::from(O_PATH | 2),
        u64::from(O_TMPFILE),
        u64::from(TMPFILE_BIT | 2),
        u64::from(O_DIRECTORY | O_CREAT),
    ] {
        assert_eq!(OpenHow::strict(flags, 0, CACHED), Err(Error::Invalid));
    }
    assert_eq!(OpenHow::strict(0, 1, 0), Err(Error::Invalid));
    assert_eq!(
        OpenHow::strict(O_CREAT.into(), 1 << 32, 0),
        Err(Error::Invalid)
    );
    assert_eq!(OpenHow::legacy(SYNC, 0).unwrap().flags(), SYNC | DSYNC);
}
#[test]
fn creation_and_cached_lookup_have_distinct_validation_order() {
    for flags in [O_TRUNC, O_CREAT, O_TMPFILE | 2] {
        assert_eq!(OpenHow::strict(flags.into(), 0, CACHED), Err(Error::Again));
        assert_eq!(
            OpenHow::strict(flags.into(), 0, CACHED | SCOPED),
            Err(Error::Invalid)
        );
    }
    assert!(OpenHow::strict(0, 0, CACHED).unwrap().resolve().cached());
    for (flags, follow) in [
        (O_CREAT, true),
        (EXCL, true),
        (O_CREAT | EXCL, false),
        (O_NOFOLLOW, false),
    ] {
        assert_eq!(OpenHow::legacy(flags, 0).unwrap().follow_final(), follow);
    }
}
#[test]
fn scoped_names_and_magic_links_obey_explicit_restrictions() {
    for bits in 0..128 {
        let policy = Resolve::new(bits);
        if bits >= 64 || bits & SCOPED == SCOPED {
            assert_eq!(policy, Err(Error::Invalid));
            continue;
        }
        let p = policy.unwrap();
        assert!(p.needs_base(false));
        assert_eq!(p.needs_base(true), bits & SCOPED != 0);
        assert_eq!(p.leave_base().is_err(), bits & BENEATH != 0);
        assert_eq!(
            p.magic_error(),
            if bits & 6 != 0 {
                Some(Error::Loop)
            } else if p.scoped() {
                Some(Error::CrossDevice)
            } else {
                None
            }
        );
        assert_eq!(p.check_link(39, false).is_err(), bits & NO_SYMLINKS != 0);
        assert_eq!(p.check_link(40, false), Err(Error::Loop));
        assert_eq!(p.check_link(0, true), Err(Error::Loop));
    }
}
#[test]
fn expanding_links_preserves_unresolved_parents_and_directory_checks() {
    let mut parts = split_path(b"//suffix");
    prepend_link(&mut parts, b"dir//../link/").unwrap();
    assert_eq!(parts, split_path(b"dir/../link/./suffix"));
    let old = parts.clone();
    assert_eq!(
        prepend_link(&mut parts, &[b'a'; MAX_PATH - 1]),
        Err(Error::TooLong)
    );
    assert_eq!(parts, old);
    assert_eq!(validate_path(b""), Err(Error::NotFound));
    assert_eq!(validate_path(&[1; MAX_PATH]), Err(Error::TooLong));
}

#[test]
fn tmpfile_publication_is_consumed_only_on_success() {
    for mode in [1, 2] {
        for extra in [0, EXCL] {
            let flags = O_TMPFILE | O_CLOEXEC | extra | mode;
            let how = OpenHow::legacy(flags, 0o600).unwrap();
            assert_eq!(OpenHow::strict(flags.into(), 0o600, 0), Ok(how));
            let initial = tmpfile::initial(how.flags());
            assert_eq!(tmpfile::may_link(initial, 0), extra == 0);
            let published = initial & !tmpfile::LINKABLE;
            assert!(tmpfile::may_link(published, 1));
            assert!(!tmpfile::may_link(published, 0));
        }
    }
    assert!(!tmpfile::may_link(0, 0));
    assert!(tmpfile::may_link(0, 2));
}

#[test]
fn extensible_open_how_checks_tail_and_preserves_high_flags() {
    use crate::Errno;
    assert_eq!(OpenHow::size(23), Err(Errno(22)));
    assert_eq!(OpenHow::size(u64::MAX), Err(Errno(7)));
    let mut buf = [0u8; 4096];
    buf[0] = 1;
    assert_eq!(
        OpenHow::decode(&buf, |low| low | O_CLOEXEC)
            .unwrap()
            .flags(),
        O_CLOEXEC | 1
    );
    buf[4] = 1;
    assert_eq!(OpenHow::decode(&buf, |_| 0), Err(Errno(22)));
    buf[4095] = 1;
    assert_eq!(OpenHow::decode(&buf, |_| 0), Err(Errno(7)));
}
