// SPDX-License-Identifier: GPL-3.0-or-later
use std::io::Cursor;
use trames_vfs::{
    rootfs::{Entry, Index, Kind},
    Vfs, AT_FDCWD,
};

fn entry(path: &[u8], kind: Kind) -> Entry {
    Entry {
        path: path.to_vec(),
        kind,
        mode: 0o754,
        uid: 0,
        gid: 0,
        mtime: 123,
    }
}

#[test]
fn index_rejects_unsafe_paths_duplicates_and_short_extents() {
    let vfs = Vfs::default();
    let mut index = Index::new(&vfs, 8);
    for path in [
        b"/abs".as_slice(),
        b"bad/../name",
        b"embedded\0nul",
        b"a//b",
        &[b'x'; 256],
    ] {
        assert!(index.push(entry(path, Kind::Directory)).is_err());
    }
    for offset in [7, u64::MAX] {
        assert!(index
            .push(entry(b"f", Kind::File { offset, size: 2 }))
            .is_err());
    }
    index.push(entry(b"./f", Kind::Directory)).unwrap();
    assert!(index.push(entry(b"f/", Kind::Directory)).is_err());
    assert!(index
        .push(entry(b"g", Kind::Hardlink(b"../f".to_vec())))
        .is_err());
    assert!(index.push(entry(b"h", Kind::Symlink(Vec::new()))).is_err());
}

#[test]
fn archive_alias_collision_is_rejected_before_publication() {
    let mut vfs = Vfs::default();
    let mut index = Index::new(&vfs, 0);
    index
        .push(entry(b"bin", Kind::Symlink(b"usr/bin".to_vec())))
        .unwrap();
    for p in [b"bin/a".as_slice(), b"usr/bin/a"] {
        index
            .push(entry(p, Kind::File { offset: 0, size: 0 }))
            .unwrap();
    }
    assert!(index.install(&mut Cursor::new([]), &mut vfs).is_err());
    assert!(vfs.stat_at_flags(AT_FDCWD, b"/bin", true).is_err());
}

#[test]
fn forward_hardlinks_and_symlink_parents_keep_inode_mode_and_contents() {
    let mut vfs = Vfs::default();
    vfs.set_umask(0o077);
    let mut index = Index::new(&vfs, 7);
    index
        .push(entry(b"a", Kind::Hardlink(b"later".to_vec())))
        .unwrap();
    index
        .push(entry(b"later", Kind::Hardlink(b"bin/job".to_vec())))
        .unwrap();
    index
        .push(entry(b"bin/job", Kind::File { offset: 2, size: 4 }))
        .unwrap();
    index
        .push(entry(b"bin", Kind::Symlink(b"usr/bin".to_vec())))
        .unwrap();
    index
        .install(&mut Cursor::new(b"__body_"), &mut vfs)
        .unwrap();
    assert_eq!(vfs.set_umask(0), 0o077);
    let s = vfs.stat_at(AT_FDCWD, b"/a").unwrap();
    assert_eq!(
        u32::from_le_bytes(s[16..20].try_into().unwrap()) & 0o777,
        0o754
    );
    assert_eq!(
        &s[8..16],
        &vfs.stat_at(AT_FDCWD, b"/usr/bin/job").unwrap()[8..16]
    );
    let fd = vfs.open_at(AT_FDCWD, b"/a", 0, 0).unwrap();
    assert_eq!(vfs.read(fd, 12).unwrap(), b"body");
    vfs.close(fd).unwrap();
}

#[test]
fn failed_install_restores_umask() {
    for kind in [
        Kind::Hardlink(b"loop".to_vec()),
        Kind::File { offset: 0, size: 8 },
    ] {
        let mut vfs = Vfs::default();
        vfs.set_umask(0o127);
        let mut index = Index::new(&vfs, 8);
        index.push(entry(b"loop", kind)).unwrap();
        assert!(index.install(&mut Cursor::new(b"short"), &mut vfs).is_err());
        assert_eq!(vfs.set_umask(0), 0o127);
    }
}
