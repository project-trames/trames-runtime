// SPDX-License-Identifier: GPL-3.0-or-later
//! Accepted main/interpreter bytes and anonymous page progress survive pressure.
use super::*;
use alloc::sync::Arc;

pub type LoaderFor<A> = ImageLoader<'static, A>;
pub struct ImageLoader<'a, A: GuestAbi> {
    abi: PhantomData<A>,
    bytes: Input<'a>,
    file: Option<MappingFileInfo>,
    interpreter: Option<(Input<'a>, Option<MappingFileInfo>)>,
    memory: Option<Memory>,
    work: Option<ImageWork>,
    main: Option<Layout>,
    wait: Option<Arc<trames_memory::PageWait>>,
    resources: trames_memory::CgroupMemoryContext,
}
impl<A: GuestAbi> LoaderFor<A> {
    pub fn new(
        bytes: Vec<u8>,
        memory_limit: usize,
        file: Option<MappingFileInfo>,
        interpreter: Option<(Vec<u8>, Option<MappingFileInfo>)>,
    ) -> Result<Self, ElfError> {
        Self::new_with_va_limit(
            bytes,
            memory_limit,
            file,
            interpreter,
            trames_memory::ADDRESS_LIMIT,
        )
    }
    pub fn new_with_va_limit(
        bytes: Vec<u8>,
        memory_limit: usize,
        file: Option<MappingFileInfo>,
        interpreter: Option<(Vec<u8>, Option<MappingFileInfo>)>,
        va_limit: u64,
    ) -> Result<Self, ElfError> {
        Self::from_inputs(
            Input::owned(bytes),
            memory_limit,
            file,
            interpreter.map(|(bytes, file)| (Input::owned(bytes), file)),
            va_limit,
        )
    }
}

impl<'a, A: GuestAbi> ImageLoader<'a, A> {
    /// File inputs have already completed prepare(), including PT_INTERP.
    pub fn from_inputs(
        bytes: Input<'a>,
        memory_limit: usize,
        file: Option<MappingFileInfo>,
        interpreter: Option<(Input<'a>, Option<MappingFileInfo>)>,
        va_limit: u64,
    ) -> Result<Self, ElfError> {
        Self::in_address_space(
            bytes,
            Memory::new(memory_limit),
            file,
            interpreter,
            va_limit,
        )
    }

    /// Load into the fresh mm selected by the CPU. No visible segment
    /// effects have been applied when the file headers are validated.
    pub fn in_address_space(
        bytes: Input<'a>,
        mut memory: Memory,
        file: Option<MappingFileInfo>,
        interpreter: Option<(Input<'a>, Option<MappingFileInfo>)>,
        va_limit: u64,
    ) -> Result<Self, ElfError> {
        memory.set_va_limit(va_limit)?;
        let header = bytes.header::<A>(0x4000_0000)?;
        if header.interpreter.is_some() != interpreter.is_some() {
            return Err(ElfError::Interpreter(2));
        }
        // Resolve and validate PT_INTERP before the first main segment effect.
        if let Some((bytes, _)) = &interpreter {
            loader_header::<A>(bytes, INTERPRETER_BASE.min(va_limit / 2))?;
        }
        let work = Some(ImageWork::new(&memory, header)?);
        Ok(Self {
            abi: PhantomData,
            bytes,
            file,
            interpreter,
            memory: Some(memory),
            work,
            main: None,
            wait: None,
            resources: trames_memory::CgroupMemoryContext::capture(),
        })
    }
    pub fn with_map_count(mut self, policy: trames_memory::MapCount) -> Self {
        self.memory
            .as_mut()
            .expect("unstarted ELF")
            .bind_map_count(policy);
        self
    }
    pub fn wait(&self) -> Option<&Arc<trames_memory::PageWait>> {
        self.wait.as_ref()
    }
    pub fn run(&mut self) -> Result<Option<LoadedElfFor<A>>, ElfError> {
        assert!(self.memory.is_some(), "completed ELF load");
        if self.wait.as_ref().is_some_and(|wait| !wait.ready()) {
            return Ok(None);
        }
        let _resumed = self.wait.take();
        let _resources = self.resources.enter();
        if self.main.is_none() {
            let result = self.work.as_mut().unwrap().run(
                &mut self.bytes,
                self.memory.as_mut().unwrap(),
                self.file.as_ref(),
            );
            match result {
                Err(ElfError::Memory(MemoryError::Pending(fault))) => {
                    self.wait = Some(fault.wait);
                    return Ok(None);
                }
                result => result?,
            }
            self.main = Some(self.work.take().unwrap().plan.layout);
        }
        let (start_entry, interpreter_base) = if let Some((bytes, file)) = &mut self.interpreter {
            let memory = self.memory.as_mut().unwrap();
            if self.work.is_none() {
                self.work = Some(ImageWork::new(
                    memory,
                    loader_header::<A>(bytes, INTERPRETER_BASE.min(memory.va_limit() / 2))?,
                )?);
            }
            match self
                .work
                .as_mut()
                .unwrap()
                .run(bytes, memory, file.as_ref())
            {
                Err(ElfError::Memory(MemoryError::Pending(fault))) => {
                    self.wait = Some(fault.wait);
                    return Ok(None);
                }
                result => {
                    result?;
                    let loader = self.work.take().unwrap().plan.layout;
                    (loader.entry, loader.bias)
                }
            }
        } else {
            (self.main.as_ref().unwrap().entry, 0)
        };
        let main = self.main.take().unwrap();
        Ok(Some(LoadedElfFor {
            abi: PhantomData,
            memory: self.memory.take().unwrap(),
            entry: main.entry,
            phdr: main.phdr,
            phnum: main.phnum,
            start_entry,
            interpreter_base,
            code: main.code,
            data: main.data,
            brk_base: main.end,
        }))
    }
}
fn loader_header<'a, A: GuestAbi>(
    bytes: &'a Input<'_>,
    base: u64,
) -> Result<Header<'a, A>, ElfError> {
    let header = bytes.header::<A>(base).map_err(|error| match error {
        ElfError::Invalid(_) | ElfError::Unsupported(_) => ElfError::Interpreter(80),
        error => error,
    })?;
    if header.interpreter.is_some() {
        return Err(ElfError::Invalid("nested PT_INTERP"));
    }
    Ok(header)
}
