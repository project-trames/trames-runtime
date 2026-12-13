// SPDX-License-Identifier: GPL-3.0-or-later
use super::*;

struct Destination {
    address: u64,
    expected: u64,
    attempts: u32,
    fail: bool,
}
impl UserMemory for Destination {
    type Fault = u64;
    fn load(&mut self, _: u64, _: &mut [u8]) -> Result<(), Failure<u64>> {
        unreachable!()
    }
    fn store(&mut self, at: u64, bytes: &[u8]) -> Result<(), Failure<u64>> {
        assert_eq!(at, self.address);
        assert_eq!(bytes, self.expected.to_le_bytes());
        self.attempts += 1;
        match self.attempts {
            1 => Err(Failure::Page(at)),
            2 if self.fail => Err(Failure::Error(14)),
            2 => Ok(()),
            _ => panic!("replayed completed TLS write"),
        }
    }
}
fn call(cmd: u64, arg: u64) -> TlsCall {
    TlsCall::new(SyscallEntry::new(158, [cmd, arg, 0, 0, 0, 0], 0, 2)).unwrap()
}
#[test]
fn get_keeps_one_original_scalar_at_every_page_split() {
    for cmd in [0x1003, 0x1004] {
        for offset in 0..=8 {
            for fail in [true, false] {
                let mut regs = X86_64UserState {
                    fs_base: 0x123456789abc,
                    gs_base: 0x76543210fedc,
                    ..Default::default()
                };
                let mut memory = Destination {
                    address: 0x2000 - offset,
                    expected: if cmd == 0x1003 {
                        regs.fs_base
                    } else {
                        regs.gs_base
                    },
                    attempts: 0,
                    fail,
                };
                let mut get = call(cmd, memory.address);
                assert_eq!(
                    get.progress(&mut regs, &mut memory),
                    Err(Failure::Page(memory.address))
                );
                regs.fs_base = 0;
                regs.gs_base = 0;
                for _ in 0..2 {
                    assert_eq!(
                        get.progress(&mut regs, &mut memory),
                        if fail { Err(Failure::Error(14)) } else { Ok(0) }
                    );
                }
                assert_eq!(memory.attempts, 2);
            }
        }
    }
}
#[test]
fn set_is_task_local_and_an_accepted_command_is_not_replayed() {
    let mut memory = Destination {
        address: 0,
        expected: 0,
        attempts: 0,
        fail: false,
    };
    for cmd in [0x1001, 0x1002] {
        let mut regs = X86_64UserState {
            fs_selector: 7,
            gs_selector: 8,
            ..Default::default()
        };
        let saved = regs.clone();
        let mut bad = call(cmd, X86_64Abi::ADDRESS_LIMIT);
        assert_eq!(bad.progress(&mut regs, &mut memory), Err(Failure::Error(1)));
        assert_eq!(regs, saved);
        let mut set = call(cmd, 0x333);
        assert_eq!(set.progress(&mut regs, &mut memory), Ok(0));
        if cmd == 0x1001 {
            assert_eq!(
                (regs.gs_base, regs.gs_selector, regs.fs_selector),
                (0x333, 0, 7)
            );
        } else {
            assert_eq!(
                (regs.fs_base, regs.fs_selector, regs.gs_selector),
                (0x333, 0, 8)
            );
        }
        regs = saved.clone();
        assert_eq!(set.progress(&mut regs, &mut memory), Ok(0));
        assert_eq!(regs, saved);
    }
    assert_eq!(memory.attempts, 0);
}
