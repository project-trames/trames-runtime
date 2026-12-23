// SPDX-License-Identifier: GPL-3.0-or-later
use trames_engine::{Aarch64Cpu as Cpu, NativeCall, NativeHandler, NativeReturn, SliceOutcome};
use trames_memory::{parallel::View, CpuMemory, Memory, Permissions, PAGE_SIZE};
struct Handler {
    calls: usize,
    review: Option<usize>,
    readonly: bool,
    defer: bool,
    expect_loan: Option<bool>,
}
// SAFETY: only observes metadata/owned state and returns registers. No guest
// mutation, mapping, guest callback or release of frozen ownership.
unsafe impl NativeHandler<View> for Handler {
    fn read_only(&self, _: NativeCall) -> bool {
        self.readonly
    }
    fn invoke(&mut self, memory: &mut View, call: NativeCall) -> Option<NativeReturn> {
        assert_eq!((call.pc, call.module, call.function), (0x110c, 0x10001, 4));
        if self.defer {
            return None;
        }
        self.calls += 1;
        // A live writable row must survive read-only effects, and retire before
        // unknown effects. This tests the actual cache, not an entry counter.
        if let Some(expected) = self.expect_loan {
            assert_eq!(memory.data_page_identity(0x2000).is_none(), expected);
        }
        Some(NativeReturn {
            value: 7,
            fallback: false,
            review: self.review == Some(self.calls),
        })
    }
}
pub fn check<C: Cpu<Access = View, Options = trames_engine::ExecutionOptions>>() {
    for review in [None, Some(33)] {
        let mut m = Memory::default();
        m.map(0x1000, PAGE_SIZE, Permissions::RW).unwrap();
        for i in 0..48u32 {
            let bl = 0x94000000u32 | (64 - i);
            m.write_array(0x1000 + u64::from(i) * 4, bl.to_le_bytes())
                .unwrap();
        }
        m.write_array(0x10c0, 0xd4000001u32.to_le_bytes()).unwrap();
        for (i, word) in [
            0xd2800030u32,
            0xf2a00030,
            0xd2800091,
            0xd44a8a40,
            0xd65f03c0,
        ]
        .into_iter()
        .enumerate()
        {
            m.write_array(0x1100 + i as u64 * 4, word.to_le_bytes())
                .unwrap();
        }
        m.protect(0x1000, PAGE_SIZE, Permissions::RX).unwrap();
        let mut view = m.parallel_view(&mut Default::default()).unwrap();
        let mut cpu = C::default();
        cpu.set_pc(0x1000);
        cpu.set_native_calls(true);
        cpu.set_execution_options(trames_engine::ExecutionOptions {
            interpreter_cooperative: false,
            ..Default::default()
        });
        let mut engine = C::Engine::default();
        let mut handler = Handler {
            calls: 0,
            review,
            readonly: true,
            defer: false,
            expect_loan: None,
        };
        let mut result = cpu.run_scheduled_native(&mut engine, &mut view, 1024, true, &mut handler);
        let mut retired = 0;
        if let Some(at) = review {
            assert_eq!(handler.calls, at);
            let SliceOutcome::Yield { instructions } = result else {
                panic!("review at native return")
            };
            retired = instructions;
            result = cpu.run_scheduled_native(&mut engine, &mut view, 1024, true, &mut handler);
        }
        assert!(
            matches!(result, SliceOutcome::Syscall { instructions } if retired + instructions == 48 * 6 + 1),
            "{result:?}"
        );
        assert_eq!(handler.calls, 48);
    }
    for readonly in [false, true] {
        for credit in (0..=16).chain([1024, 65536]) {
            let mut memory = Memory::default();
            memory.map(0x1000, 2 * PAGE_SIZE, Permissions::RW).unwrap();
            for (pc, words) in [
                (
                    0x1000,
                    vec![0xf9000085u32, 0x9400003f, 0x9400003e, 0xd4000001],
                ),
                (
                    0x1100,
                    vec![0xd2800030, 0xf2a00030, 0xd2800091, 0xd44a8a40, 0xd65f03c0],
                ),
            ] {
                for (i, word) in words.into_iter().enumerate() {
                    memory
                        .write_array(pc + i as u64 * 4, word.to_le_bytes())
                        .unwrap();
                }
            }
            memory.write_array(0x2000, [0u8; 8]).unwrap();
            memory.protect(0x1000, PAGE_SIZE, Permissions::RX).unwrap();
            let mut view = memory.parallel_view(&mut Default::default()).unwrap();
            // SAFETY: this test owns all handles and the sole idle View.
            assert!(unsafe { View::try_private_epoch(&mut [&mut view]) });
            let mut cpu = C::default();
            cpu.set_pc(0x1000);
            cpu.set_x(4, 0x2000);
            cpu.set_x(5, 42);
            cpu.set_native_calls(true);
            cpu.set_execution_options(trames_engine::ExecutionOptions {
                interpreter_cooperative: false,
                ..Default::default()
            });
            let mut engine = C::Engine::default();
            if credit > 1024 {
                let mut warm = Handler {
                    calls: 0,
                    review: None,
                    readonly,
                    defer: false,
                    expect_loan: None,
                };
                assert!(matches!(
                    cpu.run_scheduled_native(&mut engine, &mut view, credit, true, &mut warm),
                    SliceOutcome::Syscall { .. }
                ));
                cpu.set_pc(0x1000);
            }
            let mut handler = Handler {
                calls: 0,
                review: None,
                readonly,
                defer: false,
                expect_loan: (credit > 1024).then_some(readonly),
            };
            let result =
                cpu.run_scheduled_native(&mut engine, &mut view, credit, true, &mut handler);
            assert_eq!(
                handler.calls,
                usize::from(credit >= 6) + usize::from(credit >= 12),
                "credit={credit} readonly={readonly} {result:?}"
            );
            if credit < 14 {
                assert!(
                    matches!(result, SliceOutcome::Yield { instructions } if instructions == credit),
                    "{result:?}"
                );
            } else {
                assert!(
                    matches!(result, SliceOutcome::Syscall { instructions: 14 }),
                    "{result:?}"
                );
            }
            assert!(
                view.data_page_identity(0x2000).is_some(),
                "all raw grants retire on final exit"
            );
            if credit == 65536 {
                cpu.set_pc(0x1000);
                let mut pending = Handler {
                    calls: 0,
                    review: None,
                    readonly,
                    defer: true,
                    expect_loan: None,
                };
                assert!(matches!(
                    cpu.run_scheduled_native(&mut engine, &mut view, credit, true, &mut pending),
                    SliceOutcome::NativeCall {
                        instructions: 5,
                        pc: 0x110c,
                        ..
                    }
                ));
                assert_eq!(pending.calls, 0);
                pending.defer = false;
                assert!(matches!(
                    cpu.run_scheduled_native(&mut engine, &mut view, credit, true, &mut pending),
                    SliceOutcome::Syscall { instructions: 9 }
                ));
                assert_eq!(
                    pending.calls, 2,
                    "defer must neither retire nor replay effects"
                );
            }
        }
    }
}
