// SPDX-License-Identifier: GPL-3.0-or-later
use super::journal::*;
use super::*;
fn record(kind: u8) -> Record {
    let mut fixed = [0; 64];
    fixed[..4].copy_from_slice(&(if kind == 0 { 0o40755u32 } else { 0o100644u32 }).to_le_bytes());
    fixed[12] = kind;
    Record {
        fixed,
        extra: Vec::new(),
        attrs: BTreeMap::new(),
        references: 0,
    }
}
fn base() -> Image {
    let mut bytes = b"TRAMESFS".to_vec();
    bytes.extend(5u32.to_le_bytes());
    let limits = StorageLimits::disk();
    bytes.extend(limits.file_bytes.to_le_bytes());
    bytes.extend((limits.nodes as u32).to_le_bytes());
    bytes.extend(2u64.to_le_bytes());
    bytes.extend(1u32.to_le_bytes());
    bytes.extend(1u32.to_le_bytes());
    bytes.extend(0u64.to_le_bytes());
    bytes.extend(1u64.to_le_bytes());
    bytes.extend(record(0).fixed);
    bytes.extend(0u32.to_le_bytes());
    bytes.extend(0u32.to_le_bytes());
    bytes.extend(1u32.to_le_bytes());
    bytes.extend(1u64.to_le_bytes());
    bytes.push(b'/');
    bytes.extend(checksum(&bytes).to_le_bytes());
    Image::decode(&bytes).unwrap()
}
fn transaction(image: &mut Image, ops: Vec<Op>) -> Vec<u8> {
    let mut out = Vec::new();
    let seq = image.sequence + 1;
    frame(seq, 100, image.limits, &ops, &mut out).unwrap();
    drop(image.apply(ops, seq, 100, image.limits).unwrap());
    assert_eq!(image.encode().unwrap().len(), image.encoded_len);
    out
}
#[test]
fn logical_tails_checksums_sequence_and_covered_rename_cycles() {
    let mut image = base();
    let mut journal = transaction(
        &mut image,
        vec![Op::Node(2, record(1)), Op::Path(b"/a".to_vec(), Some(2))],
    );
    let first = image.encode().unwrap();
    let second = transaction(
        &mut image,
        vec![Op::Rename {
            from: b"/a".to_vec(),
            to: b"/b".to_vec(),
            exchange: false,
        }],
    );
    for cut in 0..second.len() {
        let mut recovered = Image::decode(&first).unwrap();
        let mut torn = journal.clone();
        torn.extend(&second[..cut]);
        assert_eq!(replay(&mut recovered, &torn).unwrap(), journal.len());
        assert_eq!(recovered.encode().unwrap(), first);
    }
    journal.extend(second);
    journal.extend(transaction(
        &mut image,
        vec![Op::Rename {
            from: b"/b".to_vec(),
            to: b"/a".to_vec(),
            exchange: false,
        }],
    ));
    let last = image.encode().unwrap();
    for checkpoint in [base().encode().unwrap(), first, last.clone()] {
        let mut recovered = Image::decode(&checkpoint).unwrap();
        replay(&mut recovered, &journal).unwrap();
        assert_eq!(recovered.encode().unwrap(), last);
    }
    let mut corrupt = journal.clone();
    corrupt[30] ^= 1;
    assert!(replay(&mut base(), &corrupt).is_err());
    let mut gap = Vec::new();
    frame(2, 100, image.limits, &[], &mut gap).unwrap();
    assert!(replay(&mut base(), &gap).is_err());
}
#[test]
fn logical_subtree_exchange_attributes_reference_pruning_and_undo() {
    let mut image = base();
    let original = image.encode().unwrap();
    let mut file = record(1);
    file.attrs.insert(b"user.test".to_vec(), b"value".to_vec());
    let ops = vec![
        Op::Node(2, record(0)),
        Op::Node(3, file),
        Op::Node(4, record(0)),
        Op::Path(b"/a".to_vec(), Some(2)),
        Op::Path(b"/a/f".to_vec(), Some(3)),
        Op::Path(b"/b".to_vec(), Some(4)),
        Op::Path(b"/link".to_vec(), Some(3)),
    ];
    let undo = image.apply(ops.clone(), 1, 100, image.limits).unwrap();
    image.rollback(undo);
    assert_eq!(image.encode().unwrap(), original);
    transaction(&mut image, ops);
    let before = image.encode().unwrap();
    transaction(
        &mut image,
        vec![Op::Rename {
            from: b"/a".to_vec(),
            to: b"/b".to_vec(),
            exchange: true,
        }],
    );
    assert_eq!(image.paths.get(b"/b/f".as_slice()), Some(&3));
    assert_eq!(image.paths.get(b"/a".as_slice()), Some(&4));
    transaction(&mut image, vec![Op::Path(b"/b/f".to_vec(), None)]);
    assert!(image.nodes.contains_key(&3));
    transaction(&mut image, vec![Op::Path(b"/link".to_vec(), None)]);
    assert!(!image.nodes.contains_key(&3));
    let stable = image.encode().unwrap();
    assert!(image
        .apply(
            [Op::Path(b"/invalid".to_vec(), Some(999))],
            9,
            100,
            image.limits
        )
        .is_err());
    assert_eq!(image.encode().unwrap(), stable);
    assert_ne!(before, stable);
}
#[test]
fn logical_reader_fixtures() {
    let Some(path) = std::env::var_os("TRAMES_TEST_READER_FIXTURES") else {
        return;
    };
    let root = PathBuf::from(path);
    fs::create_dir_all(&root).unwrap();
    let mut image = base();
    let start = image.encode().unwrap();
    let mut wal = transaction(
        &mut image,
        vec![
            Op::Node(2, record(0)),
            Op::Node(3, record(1)),
            Op::Path(b"/a".to_vec(), Some(2)),
            Op::Path(b"/a/file".to_vec(), Some(3)),
        ],
    );
    wal.extend(transaction(
        &mut image,
        vec![Op::Rename {
            from: b"/a".to_vec(),
            to: b"/b".to_vec(),
            exchange: false,
        }],
    ));
    wal.extend(transaction(
        &mut image,
        vec![Op::Rename {
            from: b"/b".to_vec(),
            to: b"/a".to_vec(),
            exchange: false,
        }],
    ));
    for (name, manifest, journal) in [
        ("logical", start.clone(), wal.clone()),
        ("covered", image.encode().unwrap(), wal.clone()),
        (
            "torn",
            start.clone(),
            [wal.clone(), MAGIC.to_vec()].concat(),
        ),
        (
            "legacy",
            start.clone(),
            super::wal::encode(&start, &image.encode().unwrap()),
        ),
    ] {
        let dir = root.join(name);
        fs::create_dir_all(&dir).unwrap();
        fs::write(dir.join("manifest"), manifest).unwrap();
        fs::write(dir.join("manifest.wal"), journal).unwrap();
    }
    for version in [3u32, 4] {
        let mut old = start.clone();
        old[8..12].copy_from_slice(&version.to_le_bytes());
        old.drain(40..48);
        if version == 3 {
            old.drain(116..120);
        }
        old.truncate(old.len() - 8);
        old.extend(checksum(&old).to_le_bytes());
        let dir = root.join(format!("v{version}"));
        fs::create_dir_all(&dir).unwrap();
        fs::write(dir.join("manifest"), old).unwrap();
    }
    let dir = root.join("corrupt");
    fs::create_dir_all(&dir).unwrap();
    wal[30] ^= 1;
    fs::write(dir.join("manifest"), start).unwrap();
    fs::write(dir.join("manifest.wal"), wal).unwrap();
}

#[test]
fn derived_length_and_reference_overflow_rollback_before_publication() {
    let mut image = base();
    let original = image.encoded_len;
    image.encoded_len = usize::MAX - 8;
    assert!(matches!(
        image.apply([Op::Path(b"/new".to_vec(), Some(1))], 1, 2, image.limits),
        Err(Errno(75))
    ));
    assert_eq!(image.encoded_len, usize::MAX - 8);
    assert_eq!(image.nodes[&1].references, 1);
    assert!(!image.paths.contains_key(b"/new".as_slice()));
    image.encoded_len = original;
    image.nodes.get_mut(&1).unwrap().references = usize::MAX;
    assert!(matches!(
        image.apply([Op::Path(b"/new".to_vec(), Some(1))], 1, 2, image.limits),
        Err(Errno(75))
    ));
    assert_eq!(image.encoded_len, original);
    assert_eq!(image.nodes[&1].references, usize::MAX);
    assert_eq!(image.sequence, 0);
    assert!(!image.paths.contains_key(b"/new".as_slice()));
}

#[test]
fn grouped_paths_keep_manifest_byte_order_and_rename_only_descendants() {
    let mut image = base();
    let entries = [
        (b"/".as_slice(), 1u64),
        (b"/a", 2),
        (b"/a-b", 3),
        (b"/a/b", 3),
        (b"/a/\xff", 3),
        (b"/a0", 3),
    ];
    let mut ops = vec![Op::Node(2, record(0)), Op::Node(3, record(1))];
    ops.extend(
        entries[1..]
            .iter()
            .rev()
            .map(|(k, n)| Op::Path(k.to_vec(), Some(*n))),
    );
    transaction(&mut image, ops);
    let bytes = image.encode().unwrap();
    let mut names = Vec::new();
    for (key, ino) in entries {
        names.extend((key.len() as u32).to_le_bytes());
        names.extend(ino.to_le_bytes());
        names.extend(key);
    }
    assert!(bytes.windows(names.len()).any(|w| w == names));
    let mut image = Image::decode(&bytes).unwrap();
    let undo = image
        .apply(
            [Op::Rename {
                from: b"/a".to_vec(),
                to: b"/target".to_vec(),
                exchange: false,
            }],
            2,
            100,
            image.limits,
        )
        .unwrap();
    for key in [b"/a-b".as_slice(), b"/a0", b"/target/b", b"/target/\xff"] {
        assert_eq!(image.paths.get(key), Some(&3));
    }
    image.rollback(undo);
    assert_eq!(image.encode().unwrap(), bytes);
}
