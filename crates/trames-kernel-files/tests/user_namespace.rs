// SPDX-License-Identifier: GPL-3.0-or-later
use std::sync::Arc;
use trames_kernel_files::credentials::{
    capabilities::{SETFCAP, SETGID, SETUID, SYS_ADMIN},
    namespace::{
        self as ns, Hierarchy, IdMapping, Layer,
        MapKind::{self, Gid, Groups, Uid},
    },
    Identity, Namespace,
};

#[derive(Clone, Default)]
struct Handle(Option<Arc<Layer<Handle>>>);
type Task = Identity<Handle>;
impl PartialEq for Handle {
    fn eq(&self, other: &Self) -> bool {
        match (&self.0, &other.0) {
            (Some(a), Some(b)) => Arc::ptr_eq(a, b),
            (None, None) => true,
            _ => false,
        }
    }
}
impl Eq for Handle {}
impl Hierarchy for Handle {
    fn layer(&self) -> Option<&Layer<Self>> {
        self.0.as_deref()
    }
}
impl Namespace for Handle {
    fn is_initial(&self) -> bool {
        self.0.is_none()
    }
    fn global(&self, group: bool, id: u32) -> Option<u32> {
        ns::global(self, group, id)
    }
    fn local(&self, group: bool, id: u32) -> Option<u32> {
        ns::local(self, group, id)
    }
    fn visible(&self, group: bool, id: u32) -> u32 {
        self.local(group, id).unwrap_or(65534)
    }
    fn may_setgroups(&self) -> bool {
        ns::may_setgroups(self)
    }
    fn root_applies(&self, root: u32) -> bool {
        ns::root_applies(self, root)
    }
}
fn child(parent: &Task) -> Task {
    let mut c = parent.clone();
    c.enter_namespace(Handle(Some(Arc::new(Layer::child(parent).unwrap()))));
    c
}
fn write(c: &Task, actor: &Task, kind: MapKind, data: &[u8]) -> i32 {
    ns::write(&c.user_namespace, actor, actor, kind, data, 0)
        .map_or_else(|e| -(e as i32), |n| n as i32)
}
fn text(c: &Task, observer: &Task, kind: MapKind) -> String {
    String::from_utf8(ns::read(&c.user_namespace, &observer.user_namespace, kind))
        .unwrap()
        .split_ascii_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
}

// Native rows from tests/abi/linux-userns.py. Include the proc read-back
// after a rejected write so a partial publication cannot pass unnoticed.
#[test]
fn linux_proc_map_fields_and_group_policy() {
    let root = Task::default();
    let cases: &[(MapKind, &[u8], i32, &str)] = &[
        (Uid, b"0 0 1", 5, "0 0 1"),
        (Uid, b" +0 0 1", -22, ""),
        (Uid, b"0 +0 1", -22, ""),
        (Uid, b"0 0 +1", -22, ""),
        (Uid, b"  0 00 01 \n", 11, "0 0 1"),
        (Uid, b"0 0 1\n\n", -22, ""),
        (Uid, b"0 0 1\n ", -22, ""),
        (Uid, b"0 0 1\r\n", 7, "0 0 1"),
        (Uid, b"0 0 1\0ignore", 12, "0 0 1"),
        (Uid, b"0 0 1\n\0ignore", 13, "0 0 1"),
        (Uid, b"0 0 1 x", -22, ""),
        (Uid, b"0 0 1\n1 0 1", -22, ""),
        (Uid, b"0 0 4294967295", 14, "0 0 4294967295"),
        (Uid, b"0 0 4294967296", -22, ""),
        (Uid, b"4294967296 0 1", 14, "0 0 1"),
        (Uid, b"1 4294967295 1", -22, ""),
        (Uid, b"0 4294967297 1", 14, "0 1 1"),
        (Uid, b"0 0 4294967297", 14, "0 0 1"),
        (Uid, b"18446744073709551617 0 1", 24, "1 0 1"),
        (Uid, b"0 0 1\n1 1 1", 11, "0 0 1 1 1 1"),
        (Uid, b"1 8 1\n0 2 1", 11, "1 8 1 0 2 1"),
        (Groups, b"allow", 5, "allow"),
        (Groups, b"deny", 4, "deny"),
        (Groups, b"deny\n", 5, "deny"),
        (Groups, b"deny\0", 5, "deny"),
        (Groups, b" deny", -22, "allow"),
        (Groups, b"deny   ", 7, "deny"),
        (Groups, b"deny    ", -22, "allow"),
    ];
    for &(kind, bytes, result, expected) in cases {
        let c = child(&root);
        assert_eq!(write(&c, &root, kind, bytes), result, "{bytes:?}");
        assert_eq!(text(&c, &root, kind), expected, "{bytes:?}");
    }
}

#[test]
fn linux_ranges_keep_small_order_and_sort_large_maps_in_both_directions() {
    let root = Task::default();
    for (count, result) in [(5, 30), (6, 36), (340, 3180), (341, -22)] {
        let c = child(&root);
        let input: String = (0..count).rev().map(|i| format!("{i} {i} 1\n")).collect();
        assert_eq!(write(&c, &root, Uid, input.as_bytes()), result);
        let expected = match count {
            5 => input,
            341 => String::new(),
            _ => (0..count).map(|i| format!("{i} {i} 1\n")).collect(),
        };
        assert_eq!(
            text(&c, &root, Uid),
            expected
                .split_ascii_whitespace()
                .collect::<Vec<_>>()
                .join(" ")
        );
    }
    let c = child(&root);
    let input: String = (0..100)
        .rev()
        .map(|i| format!("{} {} 2\n", i * 3, 1000 - i * 4))
        .collect();
    assert_eq!(write(&c, &root, Gid, input.as_bytes()), input.len() as i32);
    let mount = IdMapping::snapshot(&c.user_namespace);
    for i in 0..100 {
        for j in 0..2 {
            assert_eq!(mount.down(true, i * 3 + j), Some(1000 - i * 4 + j));
            assert_eq!(mount.up(true, 1000 - i * 4 + j), Some(i * 3 + j));
        }
        assert_eq!(mount.down(true, i * 3 + 2), None);
        assert_eq!(mount.up(true, 1000 - i * 4 + 2), None);
    }
    assert_eq!(mount.down(true, u32::MAX), None);
    assert_eq!(mount.up(true, u32::MAX), None);
}

#[test]
fn linux_gid_map_and_setgroups_sequences() {
    let root = Task::default();
    let deny = (Groups, b"deny".as_slice());
    let allow = (Groups, b"allow".as_slice());
    let gid = (Gid, b"0 0 1".as_slice());
    let run = |inside: bool, ops: &[(MapKind, &[u8])]| {
        let c = child(&root);
        let actor = if inside { &c } else { &root };
        ops.iter()
            .map(|&(kind, data)| write(&c, actor, kind, data))
            .collect::<Vec<_>>()
    };
    assert_eq!(
        run(false, &[deny, deny, allow, gid, deny, allow]),
        [4, 4, -1, 5, -1, -1]
    );
    assert_eq!(run(false, &[gid, deny, allow]), [5, -1, 5]);
    assert_eq!(run(false, &[gid, (Gid, b"invalid"), gid]), [5, -1, -1]);
    assert_eq!(
        run(true, &[(Uid, b"0 0 1"), gid, deny, gid, allow]),
        [5, -1, 4, 5, -1]
    );
}

#[test]
fn root_mapping_checks_the_wrapped_lower_id_and_both_credential_views() {
    let mut root = Task::default();
    let original = root.clone();
    root.caps.effective &= !(1 << SETFCAP);
    let c = child(&root);
    let target = &c.user_namespace;
    for data in [b"0 0 1".as_slice(), b"0 4294967296 1"] {
        assert_eq!(write(&c, &c, Uid, data), -1);
        for (opener, writer) in [(&root, &original), (&original, &root)] {
            assert_eq!(ns::write(target, opener, writer, Uid, data, 0), Err(1));
        }
        assert_eq!(target.global(false, 0), None);
    }
    assert_eq!(write(&c, &original, Uid, b"0 0 1"), 5);
    assert_eq!(target.global(false, 0), Some(0));
    for (kind, cap) in [(Uid, SETUID), (Gid, SETGID)] {
        let c = child(&original);
        let mut limited = original.clone();
        limited.caps.effective &= !(1 << cap);
        for (opener, writer) in [(&limited, &original), (&original, &limited)] {
            assert_eq!(
                ns::write(&c.user_namespace, opener, writer, kind, b"0 2 2", 0),
                Err(1)
            );
        }
        assert_eq!(write(&c, &original, kind, b"0 2 2"), 5);
    }
}

#[test]
fn depth_limit_and_ancestor_scope_survive_frozen_mounts() {
    let root = Task::default();
    let mut parent = root.clone();
    for depth in 1..=32 {
        let c = child(&parent);
        assert_eq!(
            Layer::child(&c).err(),
            Some(if depth < 32 { 1 } else { 28 })
        );
        let before = IdMapping::snapshot(&c.user_namespace);
        for kind in [Uid, Gid] {
            assert_eq!(write(&c, &parent, kind, b"0 0 1"), 5);
        }
        assert_eq!(before.down(false, 0), None);
        assert!(ns::contains(&root.user_namespace, &c.user_namespace));
        assert!(ns::capable(&c.user_namespace, &root, SYS_ADMIN));
        assert!(!ns::capable(&root.user_namespace, &c, SYS_ADMIN));
        assert_eq!(c.user_namespace.local(true, 0), Some(0));
        parent = c;
    }
    assert_eq!(Layer::child(&parent).err(), Some(28));
}

#[test]
fn inspection_modes_distinguish_filesystem_and_real_ids_and_masks() {
    use trames_kernel_files::credentials::inspection::{Inspection, Mode};
    let mut target = Task::user(Handle::default(), 1000, 1001);
    target.caps.permitted = 1;
    let mut caller = target.clone();
    let allowed = |c: &Task, t: &Task, mode| {
        c.may_inspect(
            t,
            Inspection {
                mode,
                same_group: false,
                require_cap: false,
                dumpable: true,
                mm_namespace: None,
            },
            || true,
        )
    };
    assert!(allowed(&caller, &target, Mode::Real));
    assert!(!allowed(&caller, &target, Mode::Filesystem));
    caller.caps.effective = 1;
    caller.uid = 2000;
    assert!(!allowed(&caller, &target, Mode::Real));
    assert!(allowed(&caller, &target, Mode::Filesystem));
    caller.uid = 1000;
    caller.fsgid = 2001;
    assert!(allowed(&caller, &target, Mode::Real));
    assert!(!allowed(&caller, &target, Mode::Filesystem));
    target.suid = 0;
    assert!(!allowed(&caller, &target, Mode::Real));
    assert!(caller.may_trace_me(&target, 1, || true));
    assert!(!caller.may_trace_me(&target, 2, || true));
}

#[test]
fn inspection_privilege_is_scoped_to_the_task_and_its_original_image() {
    use trames_kernel_files::credentials::inspection::{Inspection, Mode};
    let root = Task::default();
    let nested = child(&root);
    let access = |owner| Inspection {
        mode: Mode::Real,
        same_group: false,
        require_cap: true,
        dumpable: false,
        mm_namespace: Some(owner),
    };
    assert!(!nested.may_inspect(&nested, access(&root.user_namespace), || true));
    assert!(nested.may_inspect(&nested, access(&nested.user_namespace), || true));
    assert!(root.may_inspect(&nested, access(&root.user_namespace), || true));
    assert!(!root.may_inspect(&nested, access(&root.user_namespace), || false));
    assert!(!root.may_trace_me(&nested, 3, || true));
    assert!(!root.may_trace_me(&nested, 2, || false));
    assert!(root.may_trace_me(&nested, 2, || true));
    assert!(nested.may_inspect(
        &nested,
        Inspection {
            same_group: true,
            require_cap: false,
            ..access(&root.user_namespace)
        },
        || panic!()
    ));
}
