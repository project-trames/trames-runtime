// SPDX-License-Identifier: GPL-3.0-or-later
//! Compile-time mapping ABI. Resource ownership and publication remain shared.
use crate::Linux;
use trames_execution::memory::mapping::{self, MappingAbi};
use trames_execution::{Aarch64Abi, GuestAbi, X86_64Abi};
use trames_memory::{MappingProgress, Memory, PAGE_SIZE};
use trames_vfs::Errno;

pub trait LinuxMemoryAbi: MappingAbi + trames_memory::UserAbi {
    fn mapping_address(address: u64) -> u64;
    fn report_no_read(prot: u64) -> bool;
    fn mmap_window(flags: u64) -> (u64, u64);
    #[inline(always)]
    fn hint_available(memory: &Memory, address: u64, len: u64, flags: u64) -> bool {
        let (_, high) = Self::mmap_window(flags);
        let high = high.min(memory.va_limit());
        address.checked_add(len).is_some_and(|end| end <= high) && memory.is_free(address, len)
    }
    fn find_mapping(memory: &Memory, start: u64, len: u64, flags: u64) -> Option<u64> {
        let (low, high) = Self::mmap_window(flags);
        let high = high.min(memory.va_limit());
        let start = if start >= high {
            low.max(0x1000_0000)
        } else {
            start.max(low)
        };
        let fits = |at: u64| at.checked_add(len).is_some_and(|end| end <= high);
        let first = memory.find_free(start, len).filter(|&at| fits(at));
        // The 256 MiB placement hint is not the ABI floor. On exhaustion
        // include low holes beside a static executable's brk, without
        // crossing MAP_32BIT's lower bound or returning a null pointer.
        let fallback = low.max(PAGE_SIZE);
        first.or_else(|| {
            (start > fallback)
                .then(|| memory.find_free(fallback, len).filter(|&at| fits(at)))
                .flatten()
        })
    }
}
impl LinuxMemoryAbi for Aarch64Abi {
    #[inline(always)]
    fn mapping_address(address: u64) -> u64 {
        crate::memory_queries::untag_mapping(address)
    }
    #[inline(always)]
    fn report_no_read(prot: u64) -> bool {
        prot & 3 == 2
    }
    #[inline(always)]
    fn mmap_window(_: u64) -> (u64, u64) {
        (0, Self::ADDRESS_LIMIT)
    }
    #[inline(always)]
    fn hint_available(memory: &Memory, address: u64, len: u64, _: u64) -> bool {
        address
            .checked_add(len)
            .is_some_and(|end| end <= memory.va_limit())
            && memory.is_free(address, len)
    }
    // Retain the legacy ARM cursor policy for the full address space. A small
    // JIT layout must recycle holes once its upward cursor reaches the end.
    fn find_mapping(memory: &Memory, start: u64, len: u64, _: u64) -> Option<u64> {
        // Keep legacy placement unchanged unless the caller opted into a
        // smaller JIT address space. Its reservation cursor lives in the upper
        // half of that space, rather than at the legacy 64TiB hint.
        let start =
            if memory.va_limit() < trames_memory::ADDRESS_LIMIT && start >= memory.va_limit() {
                memory.va_limit() / 2
            } else {
                start
            };
        memory.find_free(start, len).or_else(|| {
            (memory.va_limit() < trames_memory::ADDRESS_LIMIT && start != 0x1000_0000)
                .then(|| memory.find_free(0x1000_0000, len))
                .flatten()
        })
    }
}
impl LinuxMemoryAbi for X86_64Abi {
    #[inline(always)]
    fn mapping_address(address: u64) -> u64 {
        address
    }
    #[inline(always)]
    fn report_no_read(prot: u64) -> bool {
        prot & 1 == 0 && prot & 6 != 0
    }
    #[inline(always)]
    fn mmap_window(flags: u64) -> (u64, u64) {
        if flags & 0x40 != 0 && flags & (0x10 | 0x100000) == 0 {
            (1 << 30, 1 << 31)
        } else {
            (0, Self::ADDRESS_LIMIT)
        }
    }
}
impl Linux {
    pub(crate) fn mapping_syscall<A: LinuxMemoryAbi>(
        &mut self,
        number: u32,
        a: [u64; 6],
        memory: &mut Memory,
    ) -> Result<u64, Errno> {
        match number {
            214 => Ok(self.brk_for::<A>(a[0], memory)),
            222 => self.mmap_impl_for::<A>(a, memory),
            216 => self.mremap_for::<A>(a, memory),
            215 | 226 => self.mapping_control::<A>(number, a, memory),
            _ => unreachable!("statically decoded mapping call"),
        }
    }
    #[inline(always)]
    pub(crate) fn mapping_control<A: LinuxMemoryAbi>(
        &self,
        number: u32,
        a: [u64; 6],
        memory: &mut Memory,
    ) -> Result<u64, Errno> {
        let Some((start, len, edit)) = Self::anonymous_edit_args::<A>(number, a)? else {
            return Ok(0);
        };
        memory
            .apply_anonymous_edit(start, len, edit)
            .map_err(Self::memory_errno)?;
        if number == 226 {
            memory.report_write_only(start, len, A::report_no_read(a[2]));
        }
        Ok(0)
    }

    /// Same ABI preflight for joined and concurrent original-mm edits.
    fn anonymous_edit_args<A: LinuxMemoryAbi>(
        number: u32,
        a: [u64; 6],
    ) -> Result<Option<(u64, u64, mapping::AnonymousEdit)>, Errno> {
        mapping::edit::<A>(number, A::mapping_address(a[0]), a[1], a[2]).map_err(Errno)
    }

    /// Read the caller's user arguments through its actual execution
    /// backend. Only owned metadata crosses to the original mm.
    pub fn mapping_from_task<A: LinuxMemoryAbi>(
        &mut self,
        number: u32,
        a: [u64; 6],
        input: &impl trames_memory::CpuMemory,
        memory: &mut Memory,
    ) -> Option<MappingProgress<Result<u64, Errno>>> {
        let result = match number {
            167 if a[0] == crate::PR_SET_VMA && memory.hardware_mappings() => {
                Self::prepare_vma_name(input, a)
                    .and_then(|name| Self::apply_vma_name(memory, a, name))
            }
            235 if memory.hardware_mappings() => {
                let can_move_all = self
                    .vfs
                    .credentials
                    .has_cap(trames_vfs::capabilities::SYS_NICE);
                crate::mempolicy::prepare_bind::<A>(input, a, can_move_all)
                    .and_then(|plan| crate::mempolicy::apply_bind(memory, plan))
            }
            _ => return self.mapping_live_for::<A>(number, a, memory),
        };
        Some(MappingProgress::ready(result))
    }

    pub fn mapping_live_for<A: LinuxMemoryAbi>(
        &mut self,
        number: u32,
        a: [u64; 6],
        memory: &mut Memory,
    ) -> Option<MappingProgress<Result<u64, Errno>>> {
        if matches!(number, 196 | 197 | 216 | 222) {
            let result = if matches!(number, 196 | 197) {
                self.shm_progress::<A>(number, a, memory, true)
            } else if number == 222 {
                self.mmap_live_for::<A>(a, memory)
            } else {
                self.remap_progress::<A>(a, memory, true)
            };
            return match result {
                Ok(progress) => progress,
                Err(error) => Some(MappingProgress::ready(Err(error))),
            };
        }
        self.single_mapping_live_for::<A>(number, a, memory)
            .map(|result| match result {
                Ok(progress) => progress.map(Ok),
                Err(error) => MappingProgress::ready(Err(error)),
            })
    }
    fn single_mapping_live_for<A: LinuxMemoryAbi>(
        &mut self,
        number: u32,
        a: [u64; 6],
        memory: &mut Memory,
    ) -> Option<Result<MappingProgress<u64>, Errno>> {
        match number {
            214 => return self.change_brk::<A>(a[0], memory, true).map(Ok),

            228..=231 | 284 if memory.hardware_mappings() => {
                return Some(
                    self.memory_lock::<A>(u64::from(number), a, memory)
                        .map(MappingProgress::ready),
                );
            }
            450 if memory.hardware_mappings() => {
                return Some(
                    crate::mempolicy::home_node::<A>(memory, a).map(MappingProgress::ready),
                );
            }
            282 if memory.hardware_mappings() => {
                return Some(
                    self.create_userfaultfd(memory, a[0])
                        .map(MappingProgress::ready),
                );
            }
            233 if a[2] as u32 != 4 && memory.hardware_mappings() => {
                return crate::memory_query(memory, number, a)
                    .map(|r| r.map(MappingProgress::ready));
            }
            215 | 226 => {}
            233 if a[2] as u32 == 4 => {}
            _ => return None,
        }
        let (start, len, edit) = match Self::anonymous_edit_args::<A>(number, a) {
            Ok(Some(parsed)) => parsed,
            Ok(None) => return Some(Ok(MappingProgress::ready(0))),
            Err(error) => return Some(Err(error)),
        };
        let Some(result) = memory.edit_anonymous_live(start, len, edit) else {
            // Committing previously inaccessible reservation pages needs
            // no withdrawal and is also valid for software-only execution.
            return (number == 226)
                .then(|| self.mprotect_additive_for::<A>(a, memory))
                .flatten()
                .map(|r| r.map(MappingProgress::ready));
        };
        Some(result.map_err(Self::memory_errno).map(|progress| {
            progress.map(|()| {
                if number == 226 {
                    memory.report_write_only(start, len, A::report_no_read(a[2]));
                }
                0
            })
        }))
    }
}

#[test]
fn amd64_mmap_falls_back_below_the_normal_cursor_without_escaping_map32() {
    let mut memory = Memory::default();
    memory.set_va_limit(1 << 32).unwrap();
    memory
        .map(0x8800_0000, PAGE_SIZE, trames_memory::Permissions::RW)
        .unwrap();
    memory
        .map(0x0040_0000, PAGE_SIZE, trames_memory::Permissions::RW)
        .unwrap();
    let find = |len, flags| X86_64Abi::find_mapping(&memory, 0x1000_0000, len, flags);
    assert_eq!(find(PAGE_SIZE, 0), Some(0x1000_0000));
    assert_eq!(find(1 << 31, 0), Some(0x0040_0000 + PAGE_SIZE));
    assert_eq!(find(1 << 31, 0x40), None);
    assert_eq!(find(PAGE_SIZE, 0x40), Some(1 << 30));
}

#[test]
fn shared_mapping_commits_match_joined_abi_and_preserve_the_break_on_failure() {
    use trames_memory::{CpuMemory, ExecutionState, MappingWithdrawal, MemoryError};

    struct Hardware(alloc::sync::Arc<trames_memory::PageWait>);
    impl ExecutionState for Hardware {
        fn invalidate_instructions(&self) {}
        fn concurrent_mappings(&self) -> bool {
            true
        }
        fn invalidate_mappings(
            &self,
            ranges: &[core::ops::Range<u64>],
        ) -> Result<MappingWithdrawal, MemoryError> {
            Ok(MappingWithdrawal {
                generation: 1,
                wait: (ranges.len() == 2 && ranges[0].start == 0xa00000).then(|| self.0.clone()),
            })
        }
        fn complete_mapping_edit(&self, _: u64) -> Result<(), MemoryError> {
            Ok(())
        }
    }
    fn check<A: LinuxMemoryAbi>() {
        const HEAP: u64 = 0x800000;
        const AT: u64 = 0x900000;
        const P: u64 = PAGE_SIZE;
        let mut live = Linux::new(HEAP);
        let mut joined = Linux::new(HEAP);
        let mut source = Memory::default();
        let mut reference = Memory::default();
        let ack = alloc::sync::Arc::<trames_memory::PageWait>::default();
        source
            .get_or_init_execution_state(|| Ok(alloc::sync::Arc::new(Hardware(ack.clone()))))
            .unwrap();

        let mut view = source.task_memory().unwrap();
        let mut run = |number, args, expected| {
            let result = match live
                .mapping_live_for::<A>(number, args, &mut source)
                .unwrap_or_else(|| panic!("unexpected checkpoint for {number} {args:?}"))
            {
                MappingProgress::Committed {
                    value,
                    completion: None,
                } => value,
                _ => panic!("unexpected wait for {number} {args:?}"),
            };
            let original = joined.mapping_syscall::<A>(number, args, &mut reference);
            assert_eq!(result, original);
            assert_eq!(result, expected);
            assert_eq!(live.heap_context(), joined.heap_context());
            assert_eq!(source.mapped_bytes(), reference.mapped_bytes());
            view.refresh_mappings();
        };
        let fixed = |a, prot, flags| [a, P, prot, flags, u64::MAX, 0];
        let brk = |a| [a, 0, 0, 0, 0, 0];
        run(214, brk(HEAP + 1), Ok(HEAP + 1));
        run(214, brk(HEAP + 5), Ok(HEAP + 5));
        run(222, fixed(HEAP + P, 3, 0x100022), Ok(HEAP + P));
        run(214, brk(HEAP + P + 1), Ok(HEAP + 5));
        run(214, brk(HEAP - 1), Ok(HEAP + 5));
        run(214, brk(HEAP), Ok(HEAP));
        run(222, fixed(AT, 0, 0x32), Ok(AT));
        run(222, fixed(AT, 3, 0x100022), Err(Errno(17)));
        run(222, fixed(AT + 5, 3, 0x32), Err(Errno(22)));
        run(226, [AT, P - 1, 3, 0, 0, 0], Ok(0));
        run(222, fixed(AT, 1, 0x32), Ok(AT));
        run(222, fixed(AT, 2, 0x32), Ok(AT));
        run(216, [AT, P, 3 * P, 0, 0, 0], Ok(AT));
        run(216, [AT, 3 * P, P, 0, 0, 0], Ok(AT));
        run(216, [AT, P, P, 3, AT, 0], Err(Errno(22)));
        run(216, [AT, P, P, 3, AT + P, 0], Ok(AT + P));
        run(222, fixed(AT, 0, 0x32), Ok(AT));
        run(216, [AT + P, P, P, 3, AT, 0], Ok(AT));
        run(215, [AT, P, 0, 0, 0, 0], Ok(0));
        run(222, fixed(0, 1, 0x22), Ok(0x1000_0000));
        // Executable and shared additions into holes are visible to
        // the live peer. An invalid file completes before any withdrawal.
        run(222, fixed(AT, 5, 0x32), Ok(AT));
        run(222, fixed(AT, 3, 2), Err(Errno(9)));
        run(222, fixed(AT + 2 * P, 3, 0x100021), Ok(AT + 2 * P));
        // MAP_LOCKED uses the original address selection, including the
        // occupied hint, and must not reboot the other task's mapping state.
        run(222, fixed(AT, 3, 0x2022), Ok(0x1000_0000 + P));
        assert_eq!(live.heap_context().2, 0x1000_0000 + 2 * P);
        assert!(!live.has_pending_mmap());
        assert_eq!(view.read_array::<1>(AT), Ok([0]));
        drop(view);
        source.publish_joined().unwrap();
        source.unmap(AT, 3 * P).unwrap();
        let mut view = source.task_memory().unwrap();
        // Linux fixed movement removes its destination before finding
        // the hole in the source. The error must retain the remote wait.
        const OLD: u64 = 0xa00000;
        for at in [OLD, AT] {
            assert!(
                matches!(live.mapping_live_for::<A>(222, fixed(at, 3, 0x32), &mut source),
                Some(MappingProgress::Committed {value: Ok(a), completion: None}) if a == at)
            );
            view.refresh_mappings();
            view.write_array(at, at.to_le_bytes()).unwrap();
        }
        let result = live.mapping_live_for::<A>(216, [OLD, 2 * P, 2 * P, 3, AT, 0], &mut source);
        let Some(MappingProgress::Committed {
            value: Err(Errno(14)),
            completion: Some(wait),
        }) = result
        else {
            panic!("lost fixed-move error or acknowledgement");
        };
        assert!(alloc::sync::Arc::ptr_eq(&ack, &wait) && !wait.ready());
        ack.finish();
        view.refresh_mappings();
        assert!(view.read_u64(AT).is_err());
        assert_eq!(view.read_u64(OLD), Ok(OLD));
        assert!(source.is_free(AT, 2 * P));
    }
    check::<Aarch64Abi>();
    check::<X86_64Abi>();
}
