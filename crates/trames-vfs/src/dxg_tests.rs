// SPDX-License-Identifier: GPL-3.0-or-later
use super::*;
use std::sync::atomic::{AtomicUsize, Ordering::Relaxed};
use trames_memory::{Memory, PAGE_SIZE, Permissions};

struct Mock(Arc<AtomicUsize>);
impl trames_platform::dxg::Adapter for Mock {
    fn query(&self, _: u32, bytes: &mut [u8]) -> trames_platform::dxg::Result<u32> {
        bytes.copy_from_slice(&795u32.to_le_bytes());
        Ok(0)
    }
}
impl Drop for Mock {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Relaxed);
    }
}
struct MockBackend(Arc<AtomicUsize>);
impl Backend for MockBackend {
    fn enumerate(&self, _: u64) -> trames_platform::dxg::Result<Vec<AdapterInfo>> {
        Ok(vec![self.open(96816)?])
    }
    fn open(&self, luid: u64) -> trames_platform::dxg::Result<AdapterInfo> {
        self.0.fetch_add(1, Relaxed);
        Ok(AdapterInfo {
            adapter: Arc::new(Mock(self.0.clone())),
            luid,
            sources: 1,
            present_move_regions: false,
        })
    }
}
fn setup() -> (Vfs, u32, Arc<AtomicUsize>, Memory) {
    let mut vfs = Vfs::default();
    vfs.set_runtime_info(1, RuntimeInfo::default());
    assert!(matches!(
        vfs.open_at(-100, b"/dev/dxg", 0, 0),
        Err(Errno(2))
    ));
    let count = Arc::new(AtomicUsize::new(0));
    vfs.enable_dxg(Arc::new(MockBackend(count.clone())))
        .unwrap();
    // The real worker path uses a private query view, before any joined open.
    vfs.path_queries()
        .stat_at_with_mount(-100, b"/dev/dxg", false)
        .unwrap()
        .unwrap();
    let fd = vfs.open_at(-100, b"/dev/dxg", 0, 0).unwrap();
    let mut memory = Memory::default();
    memory.map(0x1000, PAGE_SIZE, Permissions::RW).unwrap();
    (vfs, fd, count, memory)
}
fn file(vfs: &Vfs, fd: u32) -> Arc<File> {
    vfs.fd_flags_snapshot()
        .descriptor_control(fd)
        .unwrap()
        .shared_file()
        .dxg_file()
        .unwrap()
}
#[test]
fn device_handles_are_process_scoped_shared_on_reopen_and_released_on_last_close() {
    let (mut vfs, fd, count, mut memory) = setup();
    let mut open = [0; 12];
    open[..8].copy_from_slice(&96816u64.to_le_bytes());
    memory.write(0x1000, &open).unwrap();
    let first = file(&vfs, fd);
    first.ioctl(1, OPEN, 0x1000, &mut memory).unwrap();
    assert_eq!(count.load(Relaxed), 1);
    assert_eq!(memory.read_array::<4>(0x1008).unwrap(), 1u32.to_le_bytes());
    let fd2 = vfs.open_at(-100, b"/dev/dxg", 0, 0).unwrap();
    let second = file(&vfs, fd2);
    assert!(Arc::ptr_eq(&first, &second));
    assert_eq!(second.ioctl(2, CLOSE, 0x1008, &mut memory), Err(Errno(25)));
    assert_eq!(count.load(Relaxed), 1);
    vfs.close(fd).unwrap();
    vfs.close(fd2).unwrap();
    drop(first);
    assert_eq!(count.load(Relaxed), 1);
    drop(second);
    assert_eq!(count.load(Relaxed), 0);
}
#[test]
fn cancelled_or_faulting_copyout_releases_unpublished_native_adapters() {
    let (vfs, fd, count, mut memory) = setup();
    let file = file(&vfs, fd);
    for fault in [false, true] {
        let mut args = [0; 24];
        args[8..12].copy_from_slice(&1u32.to_le_bytes());
        args[16..24].copy_from_slice(&(if fault { 0x3000u64 } else { 0x1100 }).to_le_bytes());
        memory.write(0x1000, &args).unwrap();
        let mut control = Control::new(file.clone());
        let mut output = CopiedOutput::default();
        file.prepare_ioctl(&mut control, 1, ENUM3, 0x1000, &memory, &mut output)
            .unwrap();
        assert_eq!(count.load(Relaxed), 1);
        if fault {
            assert!(output.progress(&mut memory).is_err());
        }
        drop(control);
        assert_eq!(count.load(Relaxed), 0);
    }
    assert_eq!(
        file.ioctl(1, ENUM3 ^ (1 << 16), 0x1000, &mut memory),
        Err(Errno(25))
    );
    assert_eq!(count.load(Relaxed), 0);
}
