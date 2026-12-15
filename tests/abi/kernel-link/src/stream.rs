// SPDX-License-Identifier: GPL-3.0-or-later
//! A single accepted stream with partial completion at each resource boundary.
use alloc::vec::Vec;
use core::{
    cell::{Cell, RefCell},
    hint::black_box,
};
use trames_kernel::{
    allocation::{Charges, SharedAllocation, SharedBudget},
    files::{
        staging::{Backend, Completion, Pending, StagedImport},
        Errno,
    },
    io::{self, Cursor, Read, Seek, SeekFrom},
};

type Source = Cursor<&'static [u8]>;
type File = RefCell<Cursor<Vec<u8>>>;
struct Device {
    ready: Cell<u8>,
    syncs: Cell<u8>,
    budget: SharedAllocation<RefCell<Charges>>,
}
fn wait<T>(id: u8, progress: usize) -> Completion<T, u8> {
    (Err(Errno(11)), Some(Pending { wait: id, progress }))
}
impl Backend<Source, File, u8> for Device {
    fn ready(&self, id: &u8) -> bool {
        self.ready.get() >= *id
    }
    fn create(&self) -> Completion<File, u8> {
        (
            Ok(File::default()),
            Some(Pending {
                wait: 1,
                progress: 0,
            }),
        )
    }
    fn read(&self, input: &mut Source, out: &mut [u8]) -> Completion<usize, u8> {
        let first = input.position() == 0;
        let n = if first { 3 } else { out.len() };
        match input.read(&mut out[..n]) {
            Ok(n) if first => wait(2, n),
            Ok(n) => (Ok(n), None),
            Err(_) => (Err(Errno(5)), None),
        }
    }
    fn write(&self, file: &File, offset: u64, bytes: &[u8]) -> Completion<usize, u8> {
        let len = if offset == 0 { 1 } else { bytes.len() };
        let result = self.budget.with_charge(
            offset as usize,
            len,
            || 4096,
            |lock| Ok((lock.borrow_mut(), None)),
            |n| *n,
            || {
                let mut out = file.borrow_mut();
                if out.position() != offset {
                    return Err(io::ErrorKind::InvalidInput.into());
                }
                let (n, r) = io::write_record(&mut *out, &bytes[..len]);
                r.map(|_| n)
            },
        );
        match result {
            Ok((n, _)) if offset == 0 => wait(3, n),
            Ok((n, _)) => (Ok(n), None),
            Err(_) => (Err(Errno(5)), None),
        }
    }
    fn sync(&self, _: &File) -> Completion<(), u8> {
        if self.syncs.replace(self.syncs.get() + 1) == 0 {
            wait(4, 0)
        } else {
            (Ok(()), None)
        }
    }
}

pub fn probe() -> Result<(), u32> {
    let before = super::arena::remaining();
    if before < super::arena::IMPORT_BYTES {
        return Err(245);
    }
    let budget = SharedBudget::new(4096);
    let device = Device {
        ready: Cell::new(0),
        syncs: Cell::new(0),
        budget: SharedAllocation::new(budget.clone()),
    };
    let bytes: &'static [u8] = black_box(b"staged");
    let mut stage = StagedImport::new(Cursor::new(bytes));
    for (id, progress) in [(1, 0), (2, 0), (3, 1), (4, 6)] {
        if stage.run(&device, &|| false).map_err(|e| e.0)?
            || stage.wait() != Some(&id)
            || stage.bytes() != progress
            || stage.run(&device, &|| false).map_err(|e| e.0)?
            || stage.run(&device, &|| true) != Err(Errno(4))
        {
            return Err(24);
        }
        device.ready.set(id);
    }
    if !stage.run(&device, &|| false).map_err(|e| e.0)?
        || !stage.run(&device, &|| false).map_err(|e| e.0)?
        || stage.wait().is_some()
        || device.syncs.get() != 2
        || budget.available() != 0
    {
        return Err(25);
    }
    let mut file = stage.file().borrow_mut();
    file.seek(SeekFrom::Start(0)).map_err(|_| 26u32)?;
    let mut result = [0; 6];
    file.read_exact(&mut result).map_err(|_| 26u32)?;
    if result != bytes {
        return Err(27);
    }
    drop(file);
    stage.discard();
    drop(device);
    if budget.available() != 4096 || before - super::arena::remaining() < super::arena::IMPORT_BYTES
    {
        return Err(28);
    }
    Ok(())
}
