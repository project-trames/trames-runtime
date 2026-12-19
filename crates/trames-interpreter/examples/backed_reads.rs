// SPDX-License-Identifier: GPL-3.0-or-later
//! Fixed ordinary/file-backed load work; both use canonical worker memory.
#![recursion_limit = "512"]
use std::sync::{
    atomic::{AtomicBool, Ordering},
    Arc,
};
use std::time::Instant;
use trames_engine::Cpu as _;
use trames_interpreter::{Cpu, Engine, SliceOutcome};
use trames_memory::{
    MappedResidents, Memory, MemoryError, PageBacking, Permissions, SharedPage, PAGE_SIZE,
};
struct FilePage {
    bytes: Arc<SharedPage>,
    owners: MappedResidents,
    identity: u64,
    eof: AtomicBool,
}
impl FilePage {
    fn new(value: u64) -> Arc<Self> {
        Arc::new(Self {
            bytes: Arc::new(SharedPage::new({
                let mut bytes = [0; PAGE_SIZE as usize];
                bytes[..8].copy_from_slice(&value.to_le_bytes());
                bytes
            })),
            owners: Default::default(),
            identity: trames_memory::new_backing_identity(),
            eof: AtomicBool::new(false),
        })
    }
}
impl PageBacking for FilePage {
    fn mapped_residents(&self) -> Option<&MappedResidents> {
        Some(&self.owners)
    }
    fn parallel_key(&self) -> Option<(u64, u64)> {
        Some((self.identity, 0))
    }
    fn shared_page(&self) -> Option<Arc<SharedPage>> {
        Some(self.bytes.clone())
    }
    fn cpu_borrow_safe(&self) -> bool {
        true
    }
    fn check(&self, address: u64) -> Result<(), MemoryError> {
        if self.eof.load(Ordering::Relaxed) {
            Err(MemoryError::Bus(address))
        } else {
            Ok(())
        }
    }
    fn read(&self, offset: usize, out: &mut [u8]) -> Result<(), MemoryError> {
        self.bytes.copy_read(offset, out);
        Ok(())
    }
    fn write(&self, offset: usize, bytes: &[u8]) -> Result<(), MemoryError> {
        self.bytes.copy_write(offset, bytes);
        Ok(())
    }
    fn sync(&self) -> Result<(), MemoryError> {
        Ok(())
    }
    fn version(&self) -> u64 {
        0
    }
    fn writable(&self) -> bool {
        true
    }
    fn next_page(&self, _: u64) -> Result<Arc<dyn PageBacking>, MemoryError> {
        Err(MemoryError::InvalidRange)
    }
}

fn main() {
    for mode in ["anonymous", "file"] {
        for pages in [1u64, 16, 128] {
            let mut memory = Memory::default();
            memory.map(0x1000, PAGE_SIZE, Permissions::RW).unwrap();
            for page in 0..pages {
                memory
                    .write_array(0x1000 + page * 8, 0xf9400020u32.to_le_bytes())
                    .unwrap();
                memory
                    .write_array(0x1004 + page * 8, 0x91400421u32.to_le_bytes())
                    .unwrap();
                let base = 0x100000 + page * PAGE_SIZE;
                if mode == "file" {
                    memory
                        .map_backed(
                            base,
                            vec![FilePage::new(page + 7)],
                            true,
                            Permissions::R,
                            false,
                        )
                        .unwrap();
                } else {
                    memory.map(base, PAGE_SIZE, Permissions::RW).unwrap();
                    memory.write_array(base, (page + 7).to_le_bytes()).unwrap();
                    memory.protect(base, PAGE_SIZE, Permissions::R).unwrap();
                }
            }
            let at = 0x1000 + pages * 8;
            memory
                .write_array(at, (0xd1400021u32 | ((pages as u32) << 10)).to_le_bytes())
                .unwrap();
            memory
                .write_array(at + 4, 0xf1000442u32.to_le_bytes())
                .unwrap();
            let branch = 0x54000001 | (((-(pages as i64 * 2 + 2) as u32) & 0x7ffff) << 5);
            memory.write_array(at + 8, branch.to_le_bytes()).unwrap();
            memory
                .write_array(at + 12, 0xd4000001u32.to_le_bytes())
                .unwrap();
            memory.protect(0x1000, PAGE_SIZE, Permissions::RX).unwrap();
            let mut view = memory.parallel_view(&mut Default::default()).unwrap();
            assert!(unsafe { trames_memory::parallel::View::try_private_epoch(&mut [&mut view]) });
            let loops = 2_097_152 / (pages * 2 + 3);
            let retired = loops * (pages * 2 + 3) + 1;
            let mut cpu = Cpu::new(0x1000, 0);
            let mut engine = Engine::default();
            for sample in 0..5 {
                cpu.set_pc(0x1000);
                cpu.set_x(1, 0x100000);
                cpu.set_x(2, loops);
                let start = Instant::now();
                let result = cpu.run_with_engine(&mut engine, &mut view, retired + 1);
                let ns = start.elapsed().as_nanos();
                assert!(
                    matches!(result, SliceOutcome::Syscall { instructions } if instructions == retired),
                    "{result:?}"
                );
                assert_eq!(cpu.x(0), pages + 6);
                assert_eq!(cpu.x(1), 0x100000);
                assert_eq!(cpu.x(2), 0);
                println!("{{\"mode\":\"{mode}\",\"pages\":{pages},\"sample\":{sample},\"instructions\":{retired},\"ns\":{ns}}}");
            }
        }
    }
}
