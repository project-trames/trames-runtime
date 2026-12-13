// SPDX-License-Identifier: GPL-3.0-or-later
//! A single joined-edit trace for software execution, native functions and
//! real vCPUs. Keep engines alive across edits and switch away before revoking.
use trames_engine::{Cpu, CpuFault, SliceOutcome};
use trames_execution::{ExecutionArchitecture, X86_64Abi, X86_64RegisterFile};
use trames_memory::{parallel::Registry, Access, Memory, MemoryError, Permissions, PAGE_SIZE};

const CODE: u64 = 0x10000;
const DATA: u64 = 0x200000;
const SIZE: u64 = 0x4000;
const WORD: u64 = DATA + PAGE_SIZE - 8;
const NEIGHBOR: u64 = DATA + 2 * PAGE_SIZE;
const STORED: u64 = 73;

fn setup(code: &[u8], value: u64) -> Memory {
    let mut m = Memory::default();
    m.map(CODE, SIZE, Permissions::RW).unwrap();
    m.write(CODE, code).unwrap();
    m.protect(CODE, SIZE, Permissions::RX).unwrap();
    m.map(DATA, SIZE, Permissions::RW).unwrap();
    m.write_array(WORD, value.to_le_bytes()).unwrap();
    m.write_array(NEIGHBOR, 55u64.to_le_bytes()).unwrap();
    m
}

fn trace(code: &[u8], mut run: impl FnMut(&mut Memory, u64, bool) -> Result<u64, MemoryError>) {
    let mut parent = setup(code, 11);
    let mut peer = setup(code, 22);
    let denied = |access| {
        Err(MemoryError::Permission {
            address: WORD,
            access,
        })
    };
    for _ in 0..2 {
        assert_eq!(run(&mut parent, WORD, false), Ok(11));
        assert_eq!(run(&mut parent, NEIGHBOR, false), Ok(55));
        assert_eq!(run(&mut peer, WORD, false), Ok(22));
    }
    // Revoke just one guest page even on a host with a larger granule.
    parent.protect(DATA, PAGE_SIZE, Permissions::R).unwrap();
    assert_eq!(run(&mut parent, WORD, true), denied(Access::Write));
    assert_eq!(run(&mut parent, WORD, false), Ok(11));
    assert_eq!(run(&mut peer, WORD, false), Ok(22));
    parent.protect(DATA, PAGE_SIZE, Permissions::NONE).unwrap();
    assert_eq!(run(&mut parent, WORD, false), denied(Access::Read));
    assert_eq!(run(&mut parent, NEIGHBOR, false), Ok(55));
    parent.protect(DATA, PAGE_SIZE, Permissions::RW).unwrap();
    assert_eq!(run(&mut parent, WORD, false), Ok(11));
    let mut child = parent.try_fork().unwrap();
    assert_eq!(run(&mut parent, WORD, true), Ok(STORED));
    assert_eq!(run(&mut child, WORD, false), Ok(11));
    assert_eq!(run(&mut parent, WORD, false), Ok(STORED));
    assert_eq!(run(&mut peer, WORD, false), Ok(22));

    // Keep a writable translation hot while discarding, then replace the
    // underlying page with identical permissions without an intervening run.
    parent.discard(DATA, PAGE_SIZE).unwrap();
    assert_eq!(run(&mut parent, WORD, false), Ok(0));
    assert_eq!(run(&mut parent, WORD, true), Ok(STORED));
    parent.map_fixed(DATA, PAGE_SIZE, Permissions::RW).unwrap();
    parent.write_array(WORD, 33u64.to_le_bytes()).unwrap();
    assert_eq!(run(&mut parent, WORD, false), Ok(33));
    parent.unmap(DATA, PAGE_SIZE).unwrap();
    assert_eq!(
        run(&mut parent, WORD, false),
        Err(MemoryError::Unmapped(WORD))
    );
    assert_eq!(run(&mut child, WORD, false), Ok(11));
    assert_eq!(run(&mut parent, NEIGHBOR, false), Ok(55));
    parent.map(DATA, PAGE_SIZE, Permissions::RW).unwrap();
    assert_eq!(run(&mut parent, WORD, false), Ok(0));
    assert_eq!(run(&mut peer, WORD, false), Ok(22));
}

fn scheduled<A: ExecutionArchitecture, C: Cpu<A>>(
    engine: &mut C::Engine,
    code: &[u8],
    configure: impl Fn(&mut C, u64),
    value: impl Fn(&C) -> u64,
) {
    let mut registry = Registry::default();
    trace(code, |memory, address, store| {
        C::prepare_hardware_memory(memory, &mut registry).unwrap();
        let mut view = memory.parallel_view(&mut registry).unwrap();
        C::prepare_hardware_view(&mut view);
        let pc = CODE + if store { 8 } else { 0 };
        let mut cpu = C::new(pc, 0x80000);
        configure(&mut cpu, address);
        let mut yields = 0;
        let result = loop {
            match cpu.run_scheduled(engine, &mut view, u64::MAX, false) {
                SliceOutcome::Yield { .. } if yields < 64 => yields += 1,
                SliceOutcome::Syscall { .. } => break Ok(value(&cpu)),
                SliceOutcome::Fault(CpuFault::Memory {
                    pc: fault_pc,
                    error,
                }) => {
                    assert_eq!(fault_pc, pc);
                    break Err(error);
                }
                other => panic!("unexpected execution result {other:?}"),
            }
        };
        drop(view);
        memory.commit_parallel().unwrap();
        result
    });
}

#[allow(dead_code)]
pub fn arm<C: trames_engine::Aarch64Cpu>(engine: &mut C::Engine) {
    // ldr x1, [x0]; svc #0; str x1, [x0]; svc #0
    let words: [u32; 4] = [0xf9400001, 0xd4000001, 0xf9000001, 0xd4000001];
    let code = words
        .into_iter()
        .flat_map(u32::to_le_bytes)
        .collect::<Vec<_>>();
    scheduled::<_, C>(
        engine,
        &code,
        |cpu, address| {
            cpu.set_x(0, address);
            cpu.set_x(1, STORED);
            cpu.set_x(8, 172);
        },
        |cpu| cpu.x(1),
    );
}

#[allow(dead_code)]
pub fn amd64<C: Cpu<X86_64Abi> + X86_64RegisterFile>(engine: &mut C::Engine) {
    // mov rbx,[rdi]; syscall; (padding); mov [rdi],rbx; syscall
    let code = [
        0x48, 0x8b, 0x1f, 0x0f, 0x05, 0x90, 0x90, 0x90, 0x48, 0x89, 0x1f, 0x0f, 0x05,
    ];
    scheduled::<_, C>(
        engine,
        &code,
        |cpu, address| {
            let regs = cpu.general_registers_mut();
            regs.rdi = address;
            regs.rbx = STORED;
            regs.rax = 39;
        },
        |cpu| cpu.general_registers().rbx,
    );
}

#[allow(dead_code)]
pub fn native() {
    use trames_memory::{NativeAccessError, NativeMemory};
    trace(&[0], |memory, address, store| {
        let result = if store {
            NativeMemory::fill_with(memory, address, 8, |buf| {
                buf.copy_from_slice(&STORED.to_le_bytes())
            })
            .map(|_| STORED)
        } else {
            memory.native_read_array(address).map(u64::from_le_bytes)
        };
        result.map_err(|e| match e {
            NativeAccessError::Memory(error) => error,
            other => panic!("unexpected native result {other:?}"),
        })
    });
}
