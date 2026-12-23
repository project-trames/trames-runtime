// SPDX-License-Identifier: GPL-3.0-or-later
//! Synchronous embedding launch adapter. Scheduled workers keep ImageLoader
//! across resource waits, including the accepted interpreter and source.
use super::*;

pub fn load(bytes: &[u8], memory_limit: usize) -> Result<LoadedElf, ElfError> {
    load_for::<Aarch64Abi>(bytes, memory_limit)
}
pub fn load_with_interpreter(
    bytes: &[u8],
    memory_limit: usize,
    resolve: impl FnMut(&[u8]) -> Result<Vec<u8>, ElfError>,
) -> Result<LoadedElf, ElfError> {
    load_with_interpreter_for::<Aarch64Abi>(bytes, memory_limit, resolve)
}
pub fn load_with_files(
    bytes: &[u8],
    memory_limit: usize,
    main_file: Option<&MappingFileInfo>,
    resolve: impl FnMut(&[u8]) -> Result<(Vec<u8>, Option<MappingFileInfo>), ElfError>,
) -> Result<LoadedElf, ElfError> {
    load_with_files_for::<Aarch64Abi>(bytes, memory_limit, main_file, resolve)
}
pub fn load_for<A: GuestAbi>(
    bytes: &[u8],
    memory_limit: usize,
) -> Result<LoadedElfFor<A>, ElfError> {
    load_with_interpreter_for::<A>(bytes, memory_limit, |_| {
        Err(ElfError::Unsupported(
            "interpreter requires a guest filesystem",
        ))
    })
}

pub fn load_with_interpreter_for<A: GuestAbi>(
    bytes: &[u8],
    memory_limit: usize,
    mut resolve: impl FnMut(&[u8]) -> Result<Vec<u8>, ElfError>,
) -> Result<LoadedElfFor<A>, ElfError> {
    load_with_files_for::<A>(bytes, memory_limit, None, |path| {
        resolve(path).map(|b| (b, None))
    })
}

pub fn load_with_files_for<A: GuestAbi>(
    bytes: &[u8],
    memory_limit: usize,
    main_file: Option<&MappingFileInfo>,
    resolve: impl FnMut(&[u8]) -> Result<(Vec<u8>, Option<MappingFileInfo>), ElfError>,
) -> Result<LoadedElfFor<A>, ElfError> {
    load_with_files_for_va_limit::<A>(
        bytes,
        memory_limit,
        main_file,
        resolve,
        trames_memory::ADDRESS_LIMIT,
    )
}
pub fn load_with_files_for_va_limit<A: GuestAbi>(
    bytes: &[u8],
    memory_limit: usize,
    main_file: Option<&MappingFileInfo>,
    resolve: impl FnMut(&[u8]) -> Result<(Vec<u8>, Option<MappingFileInfo>), ElfError>,
    va_limit: u64,
) -> Result<LoadedElfFor<A>, ElfError> {
    load_with_mapping_limits::<A>(
        bytes,
        memory_limit,
        main_file,
        resolve,
        va_limit,
        Default::default(),
    )
}
pub fn load_with_mapping_limits<A: GuestAbi>(
    bytes: &[u8],
    memory_limit: usize,
    main_file: Option<&MappingFileInfo>,
    mut resolve: impl FnMut(&[u8]) -> Result<(Vec<u8>, Option<MappingFileInfo>), ElfError>,
    va_limit: u64,
    map_count: trames_memory::MapCount,
) -> Result<LoadedElfFor<A>, ElfError> {
    let header = Header::<A>::parse(bytes, 0x4000_0000)?;
    // Linux opens and validates PT_INTERP before begin_new_exec. A missing
    // loader must still return ENOENT even if a later PT_LOAD cannot map.
    let interpreter = header.interpreter.map(&mut resolve).transpose()?;
    load_inputs::<A>(
        Input::borrowed(bytes),
        memory_limit,
        main_file.cloned(),
        interpreter.map(|(bytes, file)| (Input::owned(bytes), file)),
        va_limit,
        map_count,
    )
}

pub fn load_inputs<'a, A: GuestAbi>(
    bytes: Input<'a>,
    memory_limit: usize,
    main_file: Option<MappingFileInfo>,
    interpreter: Option<(Input<'a>, Option<MappingFileInfo>)>,
    va_limit: u64,
    map_count: trames_memory::MapCount,
) -> Result<LoadedElfFor<A>, ElfError> {
    ImageLoader::<A>::from_inputs(bytes, memory_limit, main_file, interpreter, va_limit)?
        .with_map_count(map_count)
        .load_blocking()
}

impl<A: GuestAbi> ImageLoader<'_, A> {
    /// Initial launch only. A scheduled exec resumes through run instead.
    pub fn load_blocking(mut self) -> Result<LoadedElfFor<A>, ElfError> {
        wait_for(|| match self.run()? {
            Some(loaded) => Ok(loaded),
            None => Err(self
                .wait()
                .expect("retained ELF mapping wait")
                .fault(0)
                .into()),
        })
    }
}

/// Blocking adapter only for initial launch. Worker exec retains its page wait.
pub fn wait_for<T>(mut operation: impl FnMut() -> Result<T, ElfError>) -> Result<T, ElfError> {
    let mut wait = None;
    loop {
        let page = match operation() {
            Err(ElfError::Memory(MemoryError::Pending(fault))) => fault.wait,
            result => return result,
        };
        let wait = match &mut wait {
            Some(wait) => wait,
            slot @ None => slot.insert(
                trames_shared::EmbeddingWait::new().map_err(|_| MemoryError::BackingIo(5))?,
            ),
        };
        wait.begin();
        wait.retain(page.subscribe(wait.signal()));
        if let Some(deadline) = page.deadline() {
            wait.until(deadline);
        }
        if !page.ready() {
            wait.wait().map_err(|_| MemoryError::BackingIo(5))?;
        }
    }
}
