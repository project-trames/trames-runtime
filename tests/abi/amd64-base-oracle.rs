// SPDX-License-Identifier: GPL-3.0-or-later
//! Load an externally assembled ELF and export the generated vDSO for inspection.
use trames_execution::X86_64Abi;
fn main() {
    let args: Vec<_> = std::env::args().collect();
    let bytes = std::fs::read(&args[1]).unwrap();
    let mut elf = trames_elf::load_for::<X86_64Abi>(&bytes, 8 * 1024 * 1024).unwrap();
    assert_ne!(
        elf.entry % 4,
        0,
        "assembler fixture has an unaligned x86 entry"
    );
    let base = trames_linux::vdso::install_for::<X86_64Abi>(&mut elf.memory).unwrap();
    let sp = trames_linux::image::build_initial_stack_for(
        &mut elf,
        &[b"oracle".to_vec()],
        &[],
        &Default::default(),
        trames_linux::image::X86_64Features,
        &[(trames_linux::vdso::AUXV, base)],
        None,
    )
    .unwrap();
    assert_eq!(sp % 16, 0);
    assert_eq!(elf.memory.read_u64(sp).unwrap(), 1);
    assert_eq!(elf.memory.read_array::<2>(elf.entry).unwrap(), [0xb8, 60]);
    std::fs::write(&args[2], trames_linux::vdso::image_for::<X86_64Abi>()).unwrap();
    if let Some(path) = args.get(3) {
        std::fs::write(path, trames_linux::vdso::image()).unwrap();
    }
    println!(
        "ELF entry={:#x}, stack={:#x}, vDSO={:#x}; loaded, not executed",
        elf.entry, sp, base
    );
}
