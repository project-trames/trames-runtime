// SPDX-License-Identifier: GPL-3.0-or-later
//! Linux process-entry ABI shared by interpreter and hardware execution.
use core::marker::PhantomData;
use trames_elf::{LoadedElf, LoadedElfFor};
use trames_execution::Features;
use trames_execution::{Aarch64Abi, ExecutionArchitecture, X86_64Abi};
use trames_memory::{Memory, MemoryError, Permissions, PAGE_SIZE};
use trames_shared::prelude::*;
#[cfg(test)]
#[path = "image_resource_tests.rs"]
mod resource_tests;
// Keep the grow-down VMA below the signal trampoline on every VA profile.
pub const STACK_TOP: u64 = 0x0000_7fff_ffd0_0000 - PAGE_SIZE;
pub const STACK_SIZE: u64 = trames_vfs::MemoryResourceLimits::STACK_SIZE;
pub use trames_kernel::image::EXEC_STRING_BYTES;
pub const EXEC_ARGUMENT_BYTES: usize = trames_kernel::image::argument_bytes(STACK_SIZE);
#[derive(Debug)]
pub enum ImageError {
    Arguments(&'static str),
    Memory(MemoryError),
}
impl From<MemoryError> for ImageError {
    fn from(value: MemoryError) -> Self {
        Self::Memory(value)
    }
}
/// Architecture-specific auxv and signal trampoline. No architecture field is stored.
pub trait ProcessAbi: ExecutionArchitecture {
    fn capabilities(features: Self::Features) -> (u64, u64, Option<u64>);
    const SIGRETURN: &'static [u8];
}
impl ProcessAbi for Aarch64Abi {
    fn capabilities(f: Features) -> (u64, u64, Option<u64>) {
        (
            f.hwcap,
            f.hwcap2,
            (f.hwcap2 & (1 << 23) != 0).then_some(trames_execution::SME_SIGNAL_STACK_MIN),
        )
    }
    const SIGRETURN: &'static [u8] = &[0x68, 0x11, 0x80, 0xd2, 0x01, 0x00, 0x00, 0xd4];
}
/// Baseline x87/SSE2 only; do not advertise XSAVE/AVX/CET until their signal state exists.
pub use trames_execution::X86_64Features;
impl ProcessAbi for X86_64Abi {
    fn capabilities(_: X86_64Features) -> (u64, u64, Option<u64>) {
        (0, 0, Some(2048))
    }
    // mov $15, %eax; syscall; ud2. x86 handlers must supply SA_RESTORER.
    const SIGRETURN: &'static [u8] = &[0xb8, 15, 0, 0, 0, 0x0f, 0x05, 0x0f, 0x0b];
}
pub type InitialStack = InitialStackFor<Aarch64Abi>;
#[allow(clippy::too_many_arguments)]
pub fn build_initial_stack(
    elf: &mut LoadedElf,
    argv: &[Vec<u8>],
    envp: &[Vec<u8>],
    credentials: &trames_vfs::Credentials,
    features: Features,
    extra_auxv: &[(u64, u64)],
    exec_filename: Option<&[u8]>,
) -> Result<u64, ImageError> {
    build_initial_stack_for::<Aarch64Abi>(
        elf,
        argv,
        envp,
        credentials,
        features,
        extra_auxv,
        exec_filename,
    )
}
#[allow(clippy::too_many_arguments)]
pub fn build_initial_stack_for<A: ProcessAbi>(
    elf: &mut LoadedElfFor<A>,
    argv: &[Vec<u8>],
    envp: &[Vec<u8>],
    credentials: &trames_vfs::Credentials,
    features: A::Features,
    extra_auxv: &[(u64, u64)],
    exec_filename: Option<&[u8]>,
) -> Result<u64, ImageError> {
    let mut stack = InitialStackFor::<A>::new(
        elf,
        argv,
        envp,
        credentials,
        features,
        extra_auxv,
        exec_filename,
    )?;
    let mut wait = None;
    loop {
        match stack.run(&mut elf.memory) {
            Err(ImageError::Memory(MemoryError::Pending(fault))) => {
                let wait = match &mut wait {
                    Some(wait) => wait,
                    slot @ None => slot.insert(
                        trames_shared::HostWait::new().map_err(|_| MemoryError::BackingIo(5))?,
                    ),
                };
                wait.begin();
                wait.retain(fault.wait.subscribe(wait.signal()));
                if let Some(deadline) = fault.wait.deadline() {
                    wait.until(deadline);
                }
                if !fault.wait.ready() {
                    wait.wait().map_err(|_| MemoryError::BackingIo(5))?;
                }
            }
            result => return result,
        }
    }
}

/// One unpublished initial stack. Entropy, pointers and completed physical
/// page writes remain the originals when allocation pressure suspends exec.
pub struct InitialStackFor<A: ProcessAbi> {
    abi: PhantomData<A>,
    writes: Vec<(u64, Vec<u8>)>,
    index: usize,
    written: usize,
    mapped: bool,
    trampoline: u8,
    ranges: trames_memory::ImageRanges,
    resources: trames_memory::CgroupMemoryContext,
    sp: u64,
    stack_top: u64,
    stack_size: u64,
    trampoline_address: u64,
}
impl<A: ProcessAbi> InitialStackFor<A> {
    #[allow(clippy::too_many_arguments)]
    pub fn new(
        elf: &LoadedElfFor<A>,
        argv: &[Vec<u8>],
        envp: &[Vec<u8>],
        credentials: &trames_vfs::Credentials,
        features: A::Features,
        extra_auxv: &[(u64, u64)],
        exec_filename: Option<&[u8]>,
    ) -> Result<Self, ImageError> {
        Self::with_stack_limit(
            elf,
            argv,
            envp,
            credentials,
            features,
            extra_auxv,
            exec_filename,
            STACK_SIZE,
        )
    }
    #[allow(clippy::too_many_arguments)]
    pub fn with_stack_limit(
        elf: &LoadedElfFor<A>,
        argv: &[Vec<u8>],
        envp: &[Vec<u8>],
        credentials: &trames_vfs::Credentials,
        features: A::Features,
        extra_auxv: &[(u64, u64)],
        exec_filename: Option<&[u8]>,
        soft: u64,
    ) -> Result<Self, ImageError> {
        use trames_kernel::image::{Entry, Error};
        let stack_top =
            trames_execution::signal_trampoline_address(elf.memory.va_limit()) - PAGE_SIZE;
        let mut entropy = [0; 16];
        crate::fill_entropy(&mut entropy)
            .map_err(|_| ImageError::Arguments("host entropy source unavailable"))?;
        let plan = Entry {
            top: stack_top,
            soft,
            filename: exec_filename,
            platform: A::NAME.as_bytes(),
            ids: [
                credentials.uid,
                credentials.euid,
                credentials.gid,
                credentials.egid,
            ],
            secure: credentials.secure_exec(),
            capabilities: A::capabilities(features),
            entry: elf.entry,
            interpreter_base: elf.interpreter_base,
            phdr: elf.phdr,
            phnum: elf.phnum,
            extra: extra_auxv,
        }
        .build(
            argv.len(),
            envp.len(),
            argv.iter().chain(envp).map(Vec::as_slice),
            entropy,
        )
        .map_err(|e| match e {
            Error::Arguments(s) => ImageError::Arguments(s),
            Error::Allocation => ImageError::Memory(MemoryError::Limit),
        })?;
        let sp = plan.sp;
        // A high or unlimited soft limit must not eagerly reserve the entire VA space.
        let stack_size = soft
            .min(STACK_SIZE)
            .next_multiple_of(PAGE_SIZE)
            .max((stack_top - sp).next_multiple_of(PAGE_SIZE));
        let ranges = trames_memory::ImageRanges {
            arguments: plan.arguments,
            environment: plan.environment,
            start_stack: sp,
            executable: trames_memory::ExecutableRanges {
                code: elf.code,
                data: elf.data,
                start_brk: elf.brk_base,
            },
        };
        let writes = vec![(sp, plan.bytes)];
        Ok(Self {
            abi: PhantomData,
            writes,
            index: 0,
            written: 0,
            mapped: false,
            trampoline: 0,
            ranges,
            resources: trames_memory::CgroupMemoryContext::capture(),
            sp,
            stack_top,
            stack_size,
            trampoline_address: trames_execution::signal_trampoline_address(elf.memory.va_limit()),
        })
    }
    pub fn run(&mut self, memory: &mut Memory) -> Result<u64, ImageError> {
        let _resources = self.resources.enter();
        if !self.mapped {
            memory.map_initial_stack(self.stack_top - self.stack_size, self.stack_size)?;
            self.mapped = true;
        }
        while let Some((address, bytes)) = self.writes.get(self.index) {
            while self.written < bytes.len() {
                let at = address + self.written as u64;
                let count = (bytes.len() - self.written).min((PAGE_SIZE - at % PAGE_SIZE) as usize);
                memory.write(at, &bytes[self.written..self.written + count])?;
                self.written += count;
            }
            self.index += 1;
            self.written = 0;
        }
        let trampoline = self.trampoline_address;
        if self.trampoline == 0 {
            memory.map(trampoline, PAGE_SIZE, Permissions::RW)?;
            self.trampoline = 1;
        }
        if self.trampoline == 1 {
            memory.write(trampoline, A::SIGRETURN)?;
            self.trampoline = 2;
        }
        if self.trampoline == 2 {
            memory.protect(trampoline, PAGE_SIZE, Permissions::RX)?;
            self.trampoline = 3;
        }
        memory.set_image_ranges(self.ranges);
        Ok(self.sp)
    }
}
