// SPDX-License-Identifier: GPL-3.0-or-later
use super::*;
use fd::AsFd;
use std::{
    fs::{File, OpenOptions},
    io::{Read, Write},
    sync::atomic::{AtomicU64, Ordering},
};
fn file() -> (File, std::path::PathBuf) {
    static NEXT: AtomicU64 = AtomicU64::new(0);
    let path = std::env::temp_dir().join(format!(
        "trames-platform-{}-{}",
        std::process::id(),
        NEXT.fetch_add(1, Ordering::Relaxed)
    ));
    let file = OpenOptions::new()
        .read(true)
        .write(true)
        .create_new(true)
        .open(&path)
        .unwrap();
    (file, path)
}
#[test]
fn original_file_identity_and_bytes_survive_handle_close_and_another_file() {
    let (mut original, path) = file();
    original.write_all(b"original").unwrap();
    let key = file_key(&original).unwrap();
    let retained = original.as_fd().try_clone_to_owned().unwrap();
    drop(original);
    let (mut replacement, other) = file();
    replacement.write_all(b"replacement").unwrap();
    let original = File::from(retained);
    assert_eq!(file_key(&original).unwrap(), key);
    assert_ne!(file_key(&replacement).unwrap(), key);
    use fs::FileExt;
    let mut bytes = [0; 8];
    original.read_exact_at(&mut bytes, 0).unwrap();
    assert_eq!(&bytes, b"original");
    drop(original);
    drop(replacement);
    std::fs::remove_file(path).unwrap();
    std::fs::remove_file(other).unwrap();
}
#[test]
fn reserve_backing_preserves_eof_bytes_and_larger_extents() {
    use std::os::windows::io::AsRawHandle;
    use windows_sys::Win32::Storage::FileSystem::{
        FileStandardInfo, GetFileInformationByHandleEx, FILE_STANDARD_INFO,
    };
    let (mut backing, path) = file();
    backing.write_all(b"unchanged").unwrap();
    reserve_file(&backing, 65536).unwrap();
    let mut info = FILE_STANDARD_INFO::default();
    assert_ne!(
        unsafe {
            GetFileInformationByHandleEx(
                backing.as_raw_handle(),
                FileStandardInfo,
                (&raw mut info).cast(),
                std::mem::size_of_val(&info) as u32,
            )
        },
        0
    );
    assert!(info.AllocationSize >= 65536);
    assert_eq!(info.EndOfFile, 9);
    reserve_file(&backing, 4).unwrap();
    let mut info_after = FILE_STANDARD_INFO::default();
    assert_ne!(
        unsafe {
            GetFileInformationByHandleEx(
                backing.as_raw_handle(),
                FileStandardInfo,
                (&raw mut info_after).cast(),
                std::mem::size_of_val(&info_after) as u32,
            )
        },
        0
    );
    assert_eq!(info_after.AllocationSize, info.AllocationSize);
    assert_eq!(backing.metadata().unwrap().len(), 9);
    let mut bytes = [0; 9];
    fs::FileExt::read_exact_at(&backing, &mut bytes, 0).unwrap();
    assert_eq!(&bytes, b"unchanged");
    assert_eq!(
        reserve_file(&backing, u64::MAX).unwrap_err().kind(),
        std::io::ErrorKind::InvalidInput
    );
    drop(backing);
    std::fs::remove_file(path).unwrap();
}
#[test]
fn sparse_file_reservation_rejects_native_noop_without_growing_eof() {
    let (backing, path) = file();
    mark_sparse(&backing).unwrap();
    assert_eq!(
        reserve_file(&backing, 65536).unwrap_err().kind(),
        std::io::ErrorKind::Unsupported
    );
    assert_eq!(file_allocated_bytes(&backing).unwrap(), 0);
    assert_eq!(backing.metadata().unwrap().len(), 0);
    drop(backing);
    std::fs::remove_file(path).unwrap();
}
#[test]
fn mapped_original_files_alias_bytes_and_disjoint_placeholder_views() {
    let (left, path) = file();
    let (right, other) = file();
    mark_sparse(&left).unwrap();
    mark_sparse(&right).unwrap();
    left.set_len(131072).unwrap();
    right.set_len(65536).unwrap();
    let mut mapping = Mapping::reserve(131072).unwrap();
    mapping.map_file(&left, 65536, 0, 65536).unwrap();
    mapping.map_file(&right, 0, 65536, 65536).unwrap();
    // SAFETY: this test has unique stopped host byte access; no hardware or
    // protocol actor is running. No slice into mapped storage is created.
    unsafe {
        mapping.pointer().as_ptr().write_volatile(0x71);
        mapping.pointer().as_ptr().add(65536).write_volatile(0x29);
    }
    use fs::FileExt;
    let mut byte = [0];
    left.read_exact_at(&mut byte, 65536).unwrap();
    assert_eq!(byte, [0x71]);
    right.read_exact_at(&mut byte, 0).unwrap();
    assert_eq!(byte, [0x29]);
    assert!(mapping.map_file(&left, 0, 0, 65536).is_err());
    drop(mapping);
    drop(left);
    drop(right);
    std::fs::remove_file(path).unwrap();
    std::fs::remove_file(other).unwrap();
}
#[test]
fn protocol_rights_follow_the_original_byte_and_own_the_original_file() {
    use unix_net::UnixStream;
    let (mut writer, reader) = UnixStream::pair().unwrap();
    let (file, path) = file();
    let key = file_key(&file).unwrap();
    let fd = file.as_fd().try_clone_to_owned().unwrap();
    writer.write_all(b"a").unwrap();
    assert_eq!(writer.send_owned(b"bc", &[fd]).unwrap(), 2);
    drop(file);
    let mut rights = std::collections::VecDeque::new();
    let mut byte = [0];
    assert_eq!(reader.receive(&mut byte, Some(&mut rights)).unwrap(), 1);
    assert_eq!(byte, [b'a']);
    assert!(rights.is_empty());
    assert_eq!(reader.receive(&mut byte, Some(&mut rights)).unwrap(), 1);
    assert_eq!(byte, [b'b']);
    assert_eq!(rights.len(), 1);
    let file = File::from(rights.pop_front().unwrap());
    assert_eq!(file_key(&file).unwrap(), key);
    drop(file);
    std::fs::remove_file(path).unwrap();
}
#[test]
fn windows_iocp_can_be_driven_by_the_original_waiting_thread() {
    use polling::{Event, Events, Poller};
    use std::time::Duration;
    let listener = std::net::TcpListener::bind((std::net::Ipv4Addr::LOCALHOST, 0)).unwrap();
    let mut writer = std::net::TcpStream::connect(listener.local_addr().unwrap()).unwrap();
    let (mut reader, _) = listener.accept().unwrap();
    reader.set_nonblocking(true).unwrap();
    let poller = Poller::new().unwrap();
    // SAFETY: retained reader is removed before its owner or poller drops.
    unsafe {
        poller.add(&reader, Event::readable(17)).unwrap();
    }
    writer.write_all(b"ready").unwrap();
    let mut events = Events::new();
    poller
        .wait(&mut events, Some(Duration::from_secs(2)))
        .unwrap();
    assert!(events.iter().any(|event| event.key == 17 && event.readable));
    poller.delete(&reader).unwrap();
    let mut bytes = [0; 5];
    reader.read_exact(&mut bytes).unwrap();
    assert_eq!(&bytes, b"ready");
}

#[test]
fn close_wakes_with_unread_capabilities_and_a_retained_readiness_socket() {
    use std::time::{Duration, Instant};
    let (writer, reader) = unix_net::UnixStream::pair().unwrap();
    let retained_writer = writer.as_fd().try_clone_to_owned().unwrap();
    let reader_copy = reader.try_clone().unwrap();
    let monitor = PeerClose::from(reader);
    let (file, path) = file();
    writer.send_borrowed(b"queued", &[file.as_fd()]).unwrap();
    assert!(!monitor.closed().unwrap());
    let poller = poller::Poller::empty().unwrap();
    let (event, _) = monitor.wait_fd().unwrap();
    unsafe {
        poller.set(event, false, 29, false).unwrap();
    }
    drop(writer);
    assert!(!monitor.closed().unwrap());
    drop(retained_writer);
    assert!(monitor.closed().unwrap());
    assert_eq!(
        poller
            .wait(Some(Instant::now() + Duration::from_secs(2)))
            .unwrap(),
        [29]
    );
    let mut bytes = [0; 6];
    let mut rights = std::collections::VecDeque::new();
    assert_eq!(
        reader_copy.receive(&mut bytes, Some(&mut rights)).unwrap(),
        6
    );
    assert_eq!(&bytes, b"queued");
    assert_eq!(
        file_key(&File::from(rights.pop_front().unwrap())).unwrap(),
        file_key(&file).unwrap()
    );
    poller.remove(event, false);
    assert!(monitor.closed().unwrap());
    drop(file);
    std::fs::remove_file(path).unwrap();
}

#[test]
fn coalesced_messages_preserve_all_capabilities_across_receive_limits() {
    let (writer, reader) = unix_net::UnixStream::pair().unwrap();
    let (file, path) = file();
    let batch: Vec<_> = (0..20).map(|_| file.as_fd()).collect();
    assert_eq!(writer.send_borrowed(b"first", &batch).unwrap(), 5);
    assert_eq!(writer.send_borrowed(b"second", &batch).unwrap(), 6);
    let mut bytes = [0; 64];
    let mut rights = std::collections::VecDeque::new();
    let mut received = Vec::new();
    let mut count = 0;
    while received.len() < 11 {
        let size = reader.receive(&mut bytes, Some(&mut rights)).unwrap();
        assert!(size > 0);
        assert!(rights.len() <= 28);
        count += rights.len();
        rights.clear();
        received.extend_from_slice(&bytes[..size]);
    }
    assert_eq!(received, b"firstsecond");
    assert_eq!(count, 40);
    drop(file);
    std::fs::remove_file(path).unwrap();
}

#[test]
fn directional_pipe_preserves_buffered_bytes_then_eof() {
    use fd::AsRawFd;
    use std::time::{Duration, Instant};
    let (mut reader, mut writer) = NativePipe::pair().unwrap();
    assert!(!reader.writable().unwrap());
    assert!(writer.writable().unwrap());
    let poller = poller::Poller::empty().unwrap();
    let source = reader.as_fd().as_raw_fd();
    unsafe {
        poller.set(source, false, 63, false).unwrap();
    }
    writer.write_all(b"clipboard").unwrap();
    drop(writer);
    assert_eq!(
        poller
            .wait(Some(Instant::now() + Duration::from_secs(2)))
            .unwrap(),
        [63]
    );
    let mut bytes = [0; 9];
    reader.read_exact(&mut bytes).unwrap();
    assert_eq!(&bytes, b"clipboard");
    assert_eq!(reader.read(&mut bytes).unwrap(), 0);
    poller.remove(source, false);
}

#[test]
fn directional_pipe_import_keeps_bytes_and_eof_after_original_owner_retires() {
    let (reader, mut writer) = NativePipe::pair().unwrap();
    writer.write_all(b"retained").unwrap();
    let original = reader.into_fd();
    let copy = original.try_clone().unwrap();
    drop(original);
    let mut imported = NativePipe::import(copy).unwrap();
    let mut bytes = [0; 8];
    imported.read_exact(&mut bytes).unwrap();
    assert_eq!(&bytes, b"retained");
    drop(writer);
    assert_eq!(imported.read(&mut bytes).unwrap(), 0);
}

#[test]
fn channel_backpressure_wakes_blocked_sender_and_preserves_all_bytes() {
    let (mut writer, mut reader) = unix_net::UnixStream::pair().unwrap();
    writer
        .set_write_timeout(Some(std::time::Duration::from_secs(5)))
        .unwrap();
    reader
        .set_read_timeout(Some(std::time::Duration::from_secs(5)))
        .unwrap();
    let send = std::thread::spawn(move || {
        writer.write_all(&vec![0x6d; 1024 * 1024]).unwrap();
    });
    let mut bytes = Vec::new();
    reader.read_to_end(&mut bytes).unwrap();
    send.join().unwrap();
    assert_eq!(bytes.len(), 1024 * 1024);
    assert!(bytes.iter().all(|byte| *byte == 0x6d));
}

#[test]
fn waitable_cancellation_drains_before_handle_close_and_reuse() {
    use std::os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle};
    use std::time::{Duration, Instant};
    use windows_sys::Win32::System::Threading::{CreateEventW, ResetEvent, SetEvent};
    let event = || {
        let raw = unsafe { CreateEventW(std::ptr::null(), 1, 0, std::ptr::null()) };
        assert!(!raw.is_null());
        unsafe { OwnedHandle::from_raw_handle(raw) }
    };
    let queue = poller::Poller::empty().unwrap();
    for id in 1..=2048 {
        let owner = event();
        let raw = owner.as_raw_handle();
        let fd = fd::RawFd::Event(raw as isize);
        unsafe { queue.set(fd, false, id, false).unwrap() };
        if id % 2 == 0 {
            assert_ne!(unsafe { SetEvent(raw) }, 0);
        }
        // Cancellation may race a queued callback. An already posted event
        // keeps its original id and must never use a recycled native handle.
        queue.remove(fd, false);
        drop(owner);
    }
    let owner = event();
    let raw = owner.as_raw_handle();
    let fd = fd::RawFd::Event(raw as isize);
    for (key, rearm) in [(2049, false), (2049, true), (2050, true)] {
        unsafe { queue.set(fd, false, key, rearm).unwrap() };
        assert_ne!(unsafe { SetEvent(raw) }, 0);
        let end = Instant::now() + Duration::from_secs(3);
        while !queue.wait(Some(end)).unwrap().contains(&key) {
            assert!(Instant::now() < end);
        }
        assert_ne!(unsafe { ResetEvent(raw) }, 0);
    }
    queue.remove(fd, false);
    for _ in 0..256 {
        let wake = event();
        let queue = unsafe { poller::Poller::new(fd::RawFd::Event(wake.as_raw_handle() as isize)) }
            .unwrap();
        assert_ne!(unsafe { SetEvent(wake.as_raw_handle()) }, 0);
        assert_eq!(
            queue
                .wait(Some(Instant::now() + Duration::from_secs(3)))
                .unwrap(),
            [0]
        );
        drop(queue);
        drop(wake);
    }
}

#[test]
fn sparse_reservations_keep_data_across_range_batches_and_reopen() {
    use fs::FileExt;
    let (backing, path) = file();
    mark_sparse(&backing).unwrap();
    // Exercise more ranges than one FSCTL result buffer can hold.
    let base = (5u64 << 30) + 11;
    let step = 256 * 1024;
    for i in 0..132 {
        backing
            .write_all_at(&[1 + i as u8], base + i * step)
            .unwrap();
    }
    let end = base + 131 * step + 123;
    let reserved = end - base;
    materialize_range(&backing, base, end).unwrap();
    materialize_range(&backing, base + 3, end - 1).unwrap();
    drop(backing);
    let reopened = File::open(&path).unwrap();
    let allocated = file_allocated_bytes(&reopened).unwrap();
    assert!(
        allocated >= reserved && allocated < 2 * reserved,
        "{allocated}"
    );
    assert_eq!(reopened.metadata().unwrap().len(), end);
    for i in 0..132 {
        let mut bytes = [0; 3];
        reopened
            .read_exact_at(&mut bytes, base + i * step - 1)
            .unwrap();
        assert_eq!(bytes, [0, 1 + i as u8, 0]);
    }
    drop(reopened);
    std::fs::remove_file(path).unwrap();
}
