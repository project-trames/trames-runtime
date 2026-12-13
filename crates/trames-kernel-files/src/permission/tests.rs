// SPDX-License-Identifier: GPL-3.0-or-later
use super::*;

struct Caller(u32, u32, u32);

impl Subject for Caller {
    fn fsuid(&self) -> u32 {
        self.0
    }
    fn in_group(&self, gid: u32) -> bool {
        self.1 == gid
    }
    fn inode_cap(&self, cap: u32, uid: u32, gid: u32) -> bool {
        uid != u32::MAX && gid != u32::MAX && self.2 & (1 << cap) != 0
    }
}

const FILE: Inode = Inode {
    uid: 1,
    gid: 2,
    mode: 0o100644,
    directory: false,
};
const OMIT: u32 = u32::MAX;

#[test]
fn write_and_chown_cover_all_mode_bits_and_original_groups() {
    for mode in 0..=0o7777 {
        for member in [false, true] {
            for fsetid in [false, true] {
                let caller = Caller(1, if member { 2 } else { 3 }, u32::from(fsetid) << FSETID);
                let inode = Inode {
                    mode: mode | 0o100000,
                    ..FILE
                };
                let group = if mode & 0o10 != 0 || !(member || fsetid) {
                    0o2000
                } else {
                    0
                };
                let kill = mode & (0o4000 | group);
                assert_eq!(
                    inode.chown(&caller, OMIT, caller.1, || unreachable!()),
                    Ok(kill)
                );
                assert_eq!(
                    write_mask(inode.mode, fsetid, || member),
                    if fsetid { 0 } else { kill }
                );
                assert_eq!(
                    Inode {
                        directory: true,
                        ..inode
                    }
                    .chown_mask(&caller),
                    0
                );
            }
        }
    }
}

#[test]
fn omitted_ids_check_authority_only_if_mode_would_change() {
    let other = Caller(9, 2, 0);
    let denied = Err(ChownError::Denied);
    let run = |mode, who: &Caller| Inode { mode, ..FILE }.chown(who, OMIT, OMIT, || unreachable!());
    assert_eq!(run(0o755, &other), Ok(0));
    assert_eq!(run(0o2745, &other), Ok(0));
    assert_eq!(run(0o2745, &Caller(9, 3, 0)), denied);
    assert_eq!(run(0o6755, &other), denied);
    assert_eq!(run(0o6755, &Caller(9, 3, 1 << FOWNER)), Ok(0o6000));
    assert_eq!(FILE.chown(&other, 1, OMIT, || unreachable!()), denied);
    assert_eq!(
        FILE.chown(&Caller(1, 4, 0), 1, 3, || unreachable!()),
        denied
    );
    assert_eq!(FILE.chown(&Caller(1, 4, 0), 1, 2, || unreachable!()), Ok(0));
    assert_eq!(
        FILE.chown(&Caller(5, 4, 1 << CHOWN), 7, 3, || unreachable!()),
        Ok(0)
    );
}

#[test]
fn filesystem_authority_repairs_only_unmapped_ids() {
    let c = Caller(5, 4, 0);
    let unmapped = Inode { uid: OMIT, ..FILE };
    assert_eq!(
        unmapped.chown(&c, OMIT, 4, || unreachable!()),
        Err(ChownError::Overflow)
    );
    assert_eq!(
        unmapped.chown(&c, 5, OMIT, || false),
        Err(ChownError::Denied)
    );
    assert_eq!(unmapped.chown(&c, 5, OMIT, || true), Ok(0));
    assert_eq!(unmapped.chown(&c, 5, 4, || true), Err(ChownError::Denied));
    let both = Inode {
        gid: OMIT,
        ..unmapped
    };
    assert_eq!(both.chown(&c, 5, 4, || true), Ok(0));
}

#[test]
fn common_writes_skip_group_projection() {
    for mode in [0o644, 0o4755, 0o2755, 0o6755] {
        assert_eq!(write_mask(mode, false, || unreachable!()), mode & 0o6000);
    }
    assert_eq!(write_mask(0o6745, true, || unreachable!()), 0);
}
