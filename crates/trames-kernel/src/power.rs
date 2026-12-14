// SPDX-License-Identifier: GPL-3.0-or-later
//! Guest power controls validate Linux policy; they never call a host power API.
#[cfg(feature = "hosted")]
use trames_vfs::{capabilities, Credentials, Errno, PidNamespace};

#[cfg(feature = "hosted")]
pub fn prepare(
    credentials: &Credentials,
    namespace: &PidNamespace,
    args: [u64; 6],
) -> Result<(), Errno> {
    validate(
        credentials.has_ns_cap(namespace.user_namespace(), capabilities::SYS_BOOT),
        namespace.is_nested(),
        args,
    )
    .map_err(Errno)
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Request {
    Halt,
    PowerOff,
    Restart,
    RestartWithCommand,
    CtrlAltDel(bool),
}

/// Use authority in the PID namespace's owning user namespace. Only the
/// caller can act on an accepted request, and only on the current instance.
pub fn request(can_boot: bool, nested: bool, args: [u64; 6]) -> Result<Request, u32> {
    if !can_boot {
        return Err(1);
    }
    if args[0] as u32 != 0xfee1_dead
        || !matches!(
            args[1] as u32,
            0x2812_1969 | 0x0512_1996 | 0x1604_1998 | 0x2011_2000
        )
    {
        return Err(22);
    }
    let action = match args[2] as u32 {
        0xcdef_0123 => Request::Halt,
        0x4321_fedc => Request::PowerOff,
        0x0123_4567 => Request::Restart,
        0xa1b2_c3d4 => Request::RestartWithCommand,
        0x89ab_cdef => Request::CtrlAltDel(true),
        0 => Request::CtrlAltDel(false),
        0x4558_4543 | 0xd000_fce2 => return Err(95), // kexec and hibernation
        _ => return Err(22),
    };
    // Existing nested restart/status translation is unsupported. In particular,
    // its PID 1 may never shut down the containing userspace Linux instance.
    if nested {
        return Err(95);
    }
    Ok(action)
}

/// The Hosted session implements terminal stop only.
pub fn validate(can_boot: bool, nested: bool, args: [u64; 6]) -> Result<(), u32> {
    match request(can_boot, nested, args)? {
        Request::Halt | Request::PowerOff => Ok(()),
        _ => Err(95),
    }
}

#[test]
fn guest_power_decodes_only_authorized_instance_actions() {
    for (cmd, expected) in [
        (0xcdef_0123, Ok(Request::Halt)),
        (0x4321_fedc, Ok(Request::PowerOff)),
        (0x0123_4567, Ok(Request::Restart)),
        (0xa1b2_c3d4, Ok(Request::RestartWithCommand)),
        (0x89ab_cdef, Ok(Request::CtrlAltDel(true))),
        (0, Ok(Request::CtrlAltDel(false))),
        (0x4558_4543, Err(95)),
        (0xd000_fce2, Err(95)),
        (1, Err(22)),
    ] {
        let args = [0xfee1_dead, 0x2812_1969, cmd | (1u64 << 40), u64::MAX, 0, 0];
        assert_eq!(request(true, false, args), expected);
        assert_eq!(request(false, false, args), Err(1));
        assert_eq!(
            request(true, true, args),
            Err(if cmd == 1 { 22 } else { 95 })
        );
    }
}

#[cfg(test)]
#[test]
fn nested_power_checks_do_not_precede_authority_or_magic() {
    let valid = [0xfee1_dead, 0x2812_1969, 0xcdef_0123, 0, 0, 0];
    assert_eq!(validate(false, true, [0; 6]), Err(1));
    assert_eq!(validate(true, true, [0; 6]), Err(22));
    assert_eq!(validate(true, true, valid), Err(95));
    assert_eq!(validate(true, false, valid), Ok(()));
}

#[cfg(all(feature = "hosted", test))]
mod tests {
    use super::*;
    #[test]
    fn power_policy_preserves_authority_magic_commands_and_namespace_order() {
        let root = Credentials::default();
        let namespace = PidNamespace::default();
        assert_eq!(
            prepare(&Credentials::user(1000, 1000), &namespace, [0; 6]),
            Err(Errno(1))
        );
        assert_eq!(prepare(&root, &namespace, [0; 6]), Err(Errno(22)));
        for magic in [0x2812_1969, 0x0512_1996, 0x1604_1998, 0x2011_2000] {
            for command in [0xcdef_0123, 0x4321_fedc] {
                // High bits of the int arguments and the unused pointer retain
                // the existing ABI; no guest bytes or host API are touched.
                assert_eq!(
                    prepare(
                        &root,
                        &namespace,
                        [
                            0xaaaa_0000_fee1_dead,
                            magic | 0xbbbb_0000_0000_0000,
                            command,
                            u64::MAX,
                            0,
                            0
                        ]
                    ),
                    Ok(())
                );
            }
        }
        for command in [
            0,
            0x0123_4567,
            0xa1b2_c3d4,
            0x4558_4543,
            0xd000_fce2,
            0x89ab_cdef,
        ] {
            assert_eq!(
                prepare(
                    &root,
                    &namespace,
                    [0xfee1_dead, 0x2812_1969, command, 0, 0, 0]
                ),
                Err(Errno(95))
            );
        }
        assert_eq!(
            prepare(&root, &namespace, [0xfee1_dead, 0x2812_1969, 123, 0, 0, 0]),
            Err(Errno(22))
        );
        let mut nested = trames_vfs::Vfs::default();
        nested.unshare_pid().unwrap();
        nested.activate_child_pid(42).unwrap();
        assert_eq!(
            prepare(
                &root,
                nested.pid_namespace(),
                [0xfee1_dead, 0x2812_1969, 0x4321_fedc, 0, 0, 0]
            ),
            Err(Errno(95))
        );
    }
}
