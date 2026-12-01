// SPDX-License-Identifier: GPL-3.0-or-later

    #[test]
    fn host_stdio_terminal_probes_use_the_original_nonterminal_without_a_checkpoint() {
        let mut linux = Linux::new(0x3000);
        linux.vfs.set_runtime_info(1, Default::default());
        linux
            .vfs
            .bind_console(Arc::new(trames_vfs::CapturedConsole::default()));
        let [reader, writer] = linux.vfs.pipe(0).unwrap();
        let file = linux.vfs.open_at(-100, b"/file", 0x42, 0o600).unwrap();
        let path = linux
            .vfs
            .open_at(-100, b"/file", trames_vfs::O_PATH, 0)
            .unwrap();
        let direct = DirectSyscalls::new(linux.vfs.direct_descriptors());
        let mut memory = memory();
        for fd in [0, 1, 2, reader, writer, file, path] {
            for request in [0x5401, 0x540f, 0x5413, 0x5429] {
                let args = [fd as u64, request, u64::MAX, 0, 0, 0];
                let expected =
                    linux.syscall(29, args, &mut memory, &mut crate::CapturedOutput::default());
                assert_eq!(expected, Err(Errno(if fd == path { 9 } else { 25 })));
                assert!(direct.supports_call(29, args));
                assert_eq!(direct.invoke(29, args, &mut memory), Some(expected));
            }
        }
        // A numeric slot can become a real PTY; revalidate the original OFD.
        let old = direct.descriptors.get(reader).unwrap();
        linux.vfs.close(reader).unwrap();
        let master = linux.vfs.open_at(-100, b"/dev/ptmx", 2, 0).unwrap();
        assert_eq!(master, reader);
        let args = [reader as u64, 0x5401, 0x1000, 0, 0, 0];
        assert_eq!(direct.invoke(29, args, &mut memory), Some(Ok(0)));
        assert_eq!(
            direct.transfer_fd(&old, 29, args, &mut memory),
            Some(Err(Errno(25)))
        );
    }
    use super::*;
    use trames_memory::{Memory, Permissions, PAGE_SIZE};
    use trames_vfs::{Vfs, O_NONBLOCK};
    #[test]
    fn entropy_controls_keep_the_original_ofd_and_do_not_touch_unused_guest_pointers() {
        let mut v = Vfs::default();
        v.set_runtime_info(1, trames_vfs::RuntimeInfo::default());
        let mut memory = memory();
        for path in [b"/dev/random".as_slice(), b"/dev/urandom"] {
            let fd = v.open_at(-100, path, 2, 0).unwrap();
            let direct = DirectSyscalls::new(v.direct_descriptors());
            let original = direct.descriptors.get(fd).unwrap();
            for request in [0x541b, 0x80045200, 0x40045201, 0x5207, 0xdeadbeef] {
                let args = [fd as u64, request, u64::MAX, 0, 0, 0];
                assert!(direct.supports_call(29, args));
                assert_eq!(direct.invoke(29, args, &mut memory), Some(Err(Errno(25))));
            }
            for request in [0x5421, 0x5452] {
                assert!(!direct.supports_call(29, [fd as u64, request, 0, 0, 0, 0]));
            }
            v.close(fd).unwrap();
            let replacement = v.open_at(-100, b"/dev/zero", 2, 0).unwrap();
            assert_eq!(replacement, fd);
            assert!(!direct.descriptors.get(fd).unwrap().is_entropy_device());
            assert_eq!(
                direct.transfer_fd(
                    &original,
                    29,
                    [fd as u64, 0x80045200, u64::MAX, 0, 0, 0],
                    &mut memory
                ),
                Some(Err(Errno(25)))
            );
            v.close(replacement).unwrap();
        }
    }
    #[test]
    fn membership_changes_resolve_live_slots_and_final_close_before_owner_handoff() {
        let mut v = Vfs::default();
        let [reader, writer] = v.pipe(O_NONBLOCK).unwrap();
        let direct =
            DirectSyscalls::new(v.direct_descriptors()).with_lock_context(v.record_lock_context(1));
        assert_eq!(
            direct.invoke_membership(25, [writer as u64, 1030, 160, 0, 0, 0]),
            Some(Ok(160))
        );
        assert_eq!(
            direct.invoke_membership(24, [160, 200, 0, 0, 0, 0]),
            Some(Ok(200))
        );
        assert_ne!(v.flags(160).unwrap() & trames_vfs::O_CLOEXEC, 0);
        assert_eq!(v.flags(200).unwrap() & trames_vfs::O_CLOEXEC, 0);
        v.write(200, b"live").unwrap();
        assert_eq!(v.read(reader, 4).unwrap(), b"live");
        assert_eq!(
            direct.invoke_membership(24, [writer as u64, reader as u64, 0, 0, 0, 0]),
            Some(Ok(reader as u64))
        );
        assert_eq!(v.write(200, b"x"), Err(Errno(32))); // cached DirectFds did not pin reader
        assert_eq!(
            direct.invoke_membership(57, [writer as u64, 0, 0, 0, 0, 0]),
            Some(Ok(0))
        );
        assert_eq!(v.flags(writer), Err(Errno(9)));
        assert_eq!(direct.fd_control_completed(), 4);
        let (owner, _ring) = v.uring_create(2, 4).unwrap();
        assert_eq!(
            direct.invoke_membership(24, [reader as u64, owner as u64, 0, 0, 0, 0]),
            Some(Ok(owner as u64))
        );
        assert_eq!(v.fd_kind(owner), Ok(trames_vfs::FdKind::PipeWrite));
        assert_eq!(
            direct.invoke_membership(57, [owner as u64, 0, 0, 0, 0, 0]),
            Some(Ok(0))
        );
        assert_eq!(v.fd_kind(owner), Err(Errno(9)));
        assert_eq!(direct.fd_control_completed(), 6);
    }
    #[test]
    fn shared_anonymous_waits_keep_original_event_timer_and_inotify_after_fd_reuse() {
        for kind in 0..3 {
            let mut v = Vfs::default();
            let fd = match kind {
                0 => v.eventfd(0, 0).unwrap(),
                1 => v.timerfd(1, 0).unwrap(),
                _ => {
                    let fd = v.inotify_init(0).unwrap();
                    v.inotify_add(fd, b"/", 0x100).unwrap();
                    fd
                }
            };
            let alias = v.dup(fd, 0, false).unwrap();
            let direct = DirectSyscalls::new(v.direct_descriptors());
            let mut m = memory();
            let target: Arc<dyn IoWake> = Arc::new(Target);
            let wait = pending(
                direct
                    .start(
                        63,
                        [fd as u64, 0x1100, 128, 0, 0, 0],
                        &mut m,
                        1,
                        &Arc::downgrade(&target),
                        None,
                    )
                    .unwrap(),
            );
            assert!(wait.retained_byte.is_some());
            assert_eq!(v.shared_files().close(fd, 1), Some(Ok(())));
            assert_eq!(v.eventfd(9, O_NONBLOCK).unwrap(), fd);
            match kind {
                0 => assert_eq!(v.write(alias, &5u64.to_le_bytes()), Ok(8)),
                1 => {
                    v.timerfd_set(alias, Duration::ZERO, Some(Instant::now()))
                        .unwrap();
                }
                _ => v.mkdir_at(-100, b"/new", 0o700).unwrap(),
            }
            assert_eq!(v.shared_files().close(alias, 1), Some(Ok(())));
            assert!(wait.signal.ready());
            let bytes = complete(direct.resume(wait, &mut m)).unwrap();
            if kind == 2 {
                assert!(bytes >= 16);
                assert_eq!(
                    m.read_array::<4>(0x1104).unwrap(),
                    0x40000100u32.to_le_bytes()
                );
            } else {
                assert_eq!(bytes, 8);
                assert_eq!(m.read_u64(0x1100).unwrap(), if kind == 0 { 5 } else { 1 });
            }
            assert_eq!(v.read(fd, 8).unwrap(), 9u64.to_le_bytes());
            assert_eq!(direct.completed(), 1);
            assert_eq!(direct.timer_completed(), u64::from(kind == 1));
        }
    }
    #[test]
    fn shared_anonymous_completion_uses_accepted_type_when_callbacks_replace_the_slot() {
        use std::sync::atomic::{AtomicBool, Ordering};
        struct Replace {
            files: trames_vfs::SharedFiles,
            fd: u32,
            replacement: u32,
            called: AtomicBool,
        }
        impl IoWake for Replace {
            fn wake_io(&self, _: &Arc<IoSignal>) {
                if !self.called.swap(true, Ordering::Relaxed) {
                    assert_eq!(
                        self.files.duplicate_to(self.replacement, self.fd, 0, 1),
                        Some(Ok(self.fd))
                    );
                }
            }
        }
        for worker in [false, true] {
            for kind in 0..3 {
                let mut v = Vfs::default();
                let fd = match kind {
                    0 => v.eventfd(0, 0).unwrap(),
                    1 => v.timerfd(1, 0).unwrap(),
                    _ => v.inotify_init(0).unwrap(),
                };
                let wd = (kind == 2).then(|| v.inotify_add(fd, b"/", 0x100).unwrap());
                let replacement = v.eventfd(9, O_NONBLOCK).unwrap();
                let direct = DirectSyscalls::new(v.direct_descriptors());
                let target = Arc::new(Replace {
                    files: v.shared_files(),
                    fd,
                    replacement,
                    called: AtomicBool::new(false),
                });
                let wake: Arc<dyn IoWake> = target.clone();
                let signal = IoSignal::new(1, Arc::downgrade(&wake));
                let _subscriptions = direct.descriptors.get(fd).unwrap().subscribe(&signal);
                let mut m = memory();
                let (number, args, expected) = match kind {
                    0 => {
                        m.write_array(0x1100, 5u64.to_le_bytes()).unwrap();
                        (64, [fd as u64, 0x1100, 8, 0, 0, 0], 8)
                    }
                    1 => (86, [fd as u64, 0, 0x1100, 0, 0, 0], 0),
                    _ => (28, [fd as u64, wd.unwrap() as u64, 0, 0, 0, 0], 0),
                };
                let result = if worker {
                    complete(
                        direct
                            .start(number, args, &mut m, 1, &Arc::downgrade(&wake), None)
                            .unwrap(),
                    )
                } else {
                    direct.invoke(number, args, &mut m).unwrap()
                };
                assert_eq!(result, Ok(expected));
                assert!(target.called.load(Ordering::Relaxed));
                assert_eq!(v.read(fd, 8).unwrap(), 9u64.to_le_bytes());
                assert_eq!(direct.completed(), 1);
                assert_eq!(direct.timer_completed(), u64::from(kind == 1));
                assert_eq!(direct.fd_control_completed(), u64::from(kind == 2));
                // The shared entry validates the actual replacement type;
                // completing its native EINVAL does not repeat the old effect.
                if kind != 0 {
                    assert_eq!(direct.invoke(number, args, &mut m), Some(Err(Errno(22))));
                    assert_eq!(direct.completed(), 2);
                }
            }
        }
    }
    #[test]
    fn worker_close_releases_process_locks_then_final_flock_and_close_notification() {
        let mut v = Vfs::default();
        v.set_lock_owner(11);
        let file = v.open_at(-100, b"/file", 0x42, 0o600).unwrap();
        let alias = v.dup(file, 0, false).unwrap();
        let contender = v.open_at(-100, b"/file", 2, 0).unwrap();
        let notify = v.inotify_init(O_NONBLOCK).unwrap();
        v.inotify_add(notify, b"/file", 8).unwrap();
        let close = Arc::downgrade(
            &v.retain_uring_fd(file)
                .unwrap()
                .close_notification()
                .unwrap(),
        );
        let requested = v.normalize_lock(file, 1, 0, 0, 8).unwrap();
        v.record_lock_set(file, requested).unwrap();
        let mut other = requested;
        other.owner = 22;
        assert!(v.record_lock_conflict(contender, other).unwrap().is_some());
        v.flock(file, 6).unwrap();
        let mut epoch = trames_vfs::FileEpoch::default();
        let direct = DirectSyscalls::new(v.direct_descriptors())
            .with_files(epoch.capture(&v, true))
            .with_lock_context(v.record_lock_context(11));
        assert_eq!(
            direct.invoke_membership(57, [alias as u64, 0, 0, 0, 0, 0]),
            Some(Ok(0))
        );
        assert_eq!(v.record_lock_conflict(contender, other).unwrap(), None);
        assert_eq!(v.flock(contender, 6), Err(Errno(11)));
        assert_eq!(v.read(notify, 1024), Err(Errno(11)));
        assert_eq!(
            direct.invoke_membership(57, [file as u64, 0, 0, 0, 0, 0]),
            Some(Ok(0))
        );
        assert!(close.upgrade().is_none());
        assert_eq!(v.flock(contender, 6), Ok(()));
        let event = v.read(notify, 1024).unwrap();
        assert_eq!(u32::from_le_bytes(event[4..8].try_into().unwrap()), 8);
        assert_eq!(v.read(notify, 1024), Err(Errno(11)));
        epoch.finish();
    }
    #[test]
    fn shared_named_fifo_read_keeps_original_ofd_when_replaced_during_the_wait() {
        let mut v = Vfs::default();
        v.mknod_at(-100, b"/fifo", 0o10666, 0).unwrap();
        let reader = v.open_at(-100, b"/fifo", O_NONBLOCK, 0).unwrap();
        let writer = v.open_at(-100, b"/fifo", 1 | O_NONBLOCK, 0).unwrap();
        v.set_status_flags(reader, 0).unwrap();
        let [new_reader, new_writer] = v.pipe(0).unwrap();
        let direct = DirectSyscalls::new(v.direct_descriptors());
        let mut m = memory();
        let target: Arc<dyn IoWake> = Arc::new(Target);
        let wait = pending(
            direct
                .start(
                    63,
                    [reader as u64, 0x1100, 1, 0, 0, 0],
                    &mut m,
                    1,
                    &Arc::downgrade(&target),
                    None,
                )
                .unwrap(),
        );
        v.shared_files()
            .duplicate_to(new_reader, reader, 0, 1)
            .unwrap()
            .unwrap();
        assert_eq!(v.write(writer, b"o"), Ok(1));
        v.write(new_writer, b"n").unwrap();
        assert_eq!(complete(direct.resume(wait, &mut m)), Ok(1));
        assert_eq!(m.read_array::<1>(0x1100).unwrap(), *b"o");
        assert_eq!(v.read(reader, 1).unwrap(), b"n");
        assert_eq!(v.write(writer, b"x"), Err(Errno(32)));
    }
    #[test]
    fn shared_named_fifo_ppoll_waits_for_real_data_then_reports_the_original_hangup() {
        let mut v = Vfs::default();
        v.mknod_at(-100, b"/fifo", 0o10666, 0).unwrap();
        let reader = v.open_at(-100, b"/fifo", O_NONBLOCK, 0).unwrap();
        let direct = DirectSyscalls::new(v.direct_descriptors());
        let mut m = memory();
        m.write_array(0x1000, reader.to_le_bytes()).unwrap();
        m.write_array(0x1004, 1u32.to_le_bytes()).unwrap();
        let target: Arc<dyn IoWake> = Arc::new(Target);
        let args = [0x1000, 1, 0, 0, 0, 0];
        let wait = pending(
            direct
                .start(73, args, &mut m, 1, &Arc::downgrade(&target), None)
                .unwrap(),
        );
        assert!(!wait.signal.ready());
        let writer = v.open_at(-100, b"/fifo", 1 | O_NONBLOCK, 0).unwrap();
        v.write(writer, b"x").unwrap();
        assert!(wait.signal.ready());
        assert_eq!(complete(direct.resume(wait, &mut m)), Ok(1));
        assert_eq!(m.read_array::<2>(0x1006).unwrap(), 1u16.to_le_bytes());
        assert_eq!(v.read(reader, 1).unwrap(), b"x");
        v.close(writer).unwrap();
        assert_eq!(
            complete(
                direct
                    .start(73, args, &mut m, 1, &Arc::downgrade(&target), None)
                    .unwrap()
            ),
            Ok(1)
        );
        assert_eq!(m.read_array::<2>(0x1006).unwrap(), 16u16.to_le_bytes());
    }
    #[test]
    fn syslog_subscription_retries_without_lost_wake_and_cancel_drops_listener() {
        use std::sync::atomic::{AtomicU64, Ordering};
        struct Wake {
            log: trames_vfs::KernelLogAccess,
            count: AtomicU64,
        }
        impl IoWake for Wake {
            fn wake_io(&self, _: &Arc<IoSignal>) {
                // Callback must run outside the log lock.
                assert!(self.log.size(9).unwrap() > 0);
                self.count.fetch_add(1, Ordering::Relaxed);
            }
        }
        let mut v = Vfs::default();
        v.set_runtime_info(1, trames_vfs::RuntimeInfo::default());
        let fd = v.open_at(-100, b"/dev/kmsg", 1, 0).unwrap();
        let direct =
            DirectSyscalls::new(v.direct_descriptors()).with_kernel_log(v.kernel_log_capability());
        let target = Arc::new(Wake {
            log: v.kernel_log_capability(),
            count: AtomicU64::new(0),
        });
        let wake: Arc<dyn IoWake> = target.clone();
        let mut m = memory();
        let args = [2, 0x1000, 1024, 0, 0, 0];
        for _ in 0..3 {
            let pending = pending(
                direct
                    .start(116, args, &mut m, 1, &Arc::downgrade(&wake), None)
                    .unwrap(),
            );
            assert!(!pending.signal.ready());
            assert_eq!(
                direct.descriptors.get(fd).unwrap().write(b"wake-reader"),
                Ok(11)
            );
            assert!(pending.signal.ready());
            assert!(matches!(direct.resume(pending, &mut m), IoAttempt::Complete(Ok(n)) if n > 0));
        }
        assert_eq!(target.count.load(Ordering::Relaxed), 3);
        let cancelled = pending(
            direct
                .start(116, args, &mut m, 1, &Arc::downgrade(&wake), None)
                .unwrap(),
        );
        drop(cancelled);
        v.log(4, "cancelled waiter");
        assert_eq!(target.count.load(Ordering::Relaxed), 3);
        assert!(
            matches!(direct.start(116, args, &mut m, 1, &Arc::downgrade(&wake), None), Some(IoAttempt::Complete(Ok(n))) if n > 0)
        );
        assert!(matches!(
            direct.start(
                116,
                [2, 0x1fff, 2, 0, 0, 0],
                &mut m,
                1,
                &Arc::downgrade(&wake),
                None
            ),
            Some(IoAttempt::Complete(Err(Errno(14))))
        ));
    }
    fn memory() -> Memory {
        let mut m = Memory::default();
        m.map(0x1000, PAGE_SIZE, Permissions::RW).unwrap();
        m
    }
    #[test]
    fn native_tcp_vectors_faults_and_blocking_checkpoint_preserve_stream_bytes() {
        use std::{
            io::{Read, Write},
            net::{Ipv4Addr, TcpListener},
        };
        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
        let mut v = Vfs::default();
        v.configure_network(trames_vfs::NetworkMode::Loopback)
            .unwrap();
        let fd = v.socket(2, 1, 0).unwrap();
        let socket = v.socket_fd(fd).unwrap();
        assert!(matches!(
            socket.connect(listener.local_addr().unwrap()),
            Ok(()) | Err(trames_net::NetError(115))
        ));
        let (mut peer, _) = listener.accept().unwrap();
        assert_eq!(socket.connect_complete(), Ok(true));
        let direct = DirectSyscalls::new(v.direct_descriptors()).with_network(v.direct_network());
        let mut m = memory();
        let target: Arc<dyn IoWake> = Arc::new(Target);
        assert!(matches!(
            direct.start(
                63,
                [fd as u64, 0x1100, 4, 0, 0, 0],
                &mut m,
                1,
                &Arc::downgrade(&target),
                None
            ),
            Some(IoAttempt::Checkpoint)
        ));
        assert_eq!(direct.completed(), 0);
        assert_eq!(
            direct.invoke(64, [fd as u64, 0x1fff, 2, 0, 0, 0], &mut m),
            Some(Err(Errno(14)))
        );
        m.write(0x1100, b"abcd").unwrap();
        for (address, value) in [
            (0x1200, 0x1100u64),
            (0x1208, 1),
            (0x1210, 0x1101),
            (0x1218, 3),
        ] {
            m.write_array(address, value.to_le_bytes()).unwrap();
        }
        assert_eq!(
            direct.invoke(66, [fd as u64, 0x1200, 2, 0, 0, 0], &mut m),
            Some(Ok(4))
        );
        let mut actual = [0; 4];
        peer.read_exact(&mut actual).unwrap();
        assert_eq!(&actual, b"abcd");
        peer.write_all(b"wxyz").unwrap();
        trames_net::wait(&[(socket.clone(), 1)], Duration::from_secs(2)).unwrap();
        assert_eq!(
            direct.invoke(63, [fd as u64, 0x1fff, 4, 0, 0, 0], &mut m),
            Some(Err(Errno(14)))
        );
        assert_eq!(
            direct.invoke(65, [fd as u64, 0x1200, 2, 0, 0, 0], &mut m),
            Some(Ok(4))
        );
        assert_eq!(m.read_array::<4>(0x1100).unwrap(), *b"wxyz");
        assert!(!direct.supports(22, fd));
        assert!(!direct.supports(206, fd));
        let before = direct.socket_completed();
        v.set_status_flags(fd, v.flags(fd).unwrap() | O_NONBLOCK)
            .unwrap();
        assert_eq!(
            direct.invoke(63, [fd as u64, 0x1100, 1, 0, 0, 0], &mut m),
            Some(Err(Errno(11)))
        );
        assert_eq!(direct.socket_completed(), before + 1);
    }
    #[test]
    fn pty_vectors_queries_and_faults_preserve_bytes_and_original_abi() {
        let mut v = Vfs::default();
        v.set_runtime_info(1, Default::default());
        let master = v
            .open_at(trames_vfs::AT_FDCWD, b"/dev/ptmx", 2 | O_NONBLOCK, 0)
            .unwrap();
        v.pty(master)
            .unwrap()
            .unwrap()
            .pair
            .locked
            .store(false, std::sync::atomic::Ordering::Relaxed);
        let slave = v.open_pty_peer(master, 2 | O_NONBLOCK).unwrap();
        let direct =
            DirectSyscalls::new(v.direct_descriptors()).with_terminal(trames_vfs::TerminalAccess {
                session: 0,
                group: 0,
                controlling: None,
                ignore_ttou: false,
            });
        let mut m = memory();
        m.write(0x1100, b"ab\nc").unwrap();
        for (at, value) in [
            (0x1200, 0x1100u64),
            (0x1208, 2),
            (0x1210, 0x1102),
            (0x1218, 2),
        ] {
            m.write_array(at, value.to_le_bytes()).unwrap();
        }
        assert_eq!(
            direct.invoke(66, [slave as u64, 0x1200, 2, 0, 0, 0], &mut m),
            Some(Ok(4))
        );
        assert_eq!(
            direct.invoke(29, [master as u64, 0x541b, 0x1300, 0, 0, 0], &mut m),
            Some(Ok(0))
        );
        assert_eq!(m.read_array::<4>(0x1300).unwrap(), 5u32.to_le_bytes());
        assert_eq!(
            direct.invoke(63, [master as u64, 0x1ffe, 5, 0, 0, 0], &mut m),
            Some(Err(Errno(14)))
        );
        assert_eq!(
            direct.invoke(65, [master as u64, 0x1200, 2, 0, 0, 0], &mut m),
            Some(Ok(4))
        );
        assert_eq!(m.read_array::<4>(0x1100).unwrap(), *b"ab\r\n");
        assert_eq!(
            direct.invoke(63, [master as u64, 0x1100, 1, 0, 0, 0], &mut m),
            Some(Ok(1))
        );
        assert_eq!(m.read_array::<1>(0x1100).unwrap(), *b"c");
        let queries = {
            let end = v.pty(slave).unwrap().unwrap();
            let tty = end.pair.terminal.borrow();
            [
                (0x5401, tty.attributes.to_vec()),
                (0x5413, tty.window.to_vec()),
            ]
        };
        for (request, expected) in queries {
            assert_eq!(
                direct.invoke(29, [slave as u64, request, 0x1fff, 0, 0, 0], &mut m),
                Some(Err(Errno(14)))
            );
            assert_eq!(
                direct.invoke(29, [slave as u64, request, 0x1400, 0, 0, 0], &mut m),
                Some(Ok(0))
            );
            let mut out = vec![0; expected.len()];
            m.read(0x1400, &mut out).unwrap();
            assert_eq!(out, expected);
        }
        assert!(!direct.supports_call(29, [slave as u64, 0x5402, 0, 0, 0, 0]));
        m.write(0x1100, b"safe\x03").unwrap();
        assert_eq!(
            direct.invoke(64, [master as u64, 0x1100, 5, 0, 0, 0], &mut m),
            None
        );
        assert_eq!(
            direct.invoke(63, [slave as u64, 0x1100, 1, 0, 0, 0], &mut m),
            Some(Err(Errno(11)))
        );
    }
    #[test]
    fn pty_peer_creation_preserves_type_flags_lock_limit_and_permission_order() {
        let mut v = Vfs::default();
        v.set_runtime_info(1, Default::default());
        let master = v.open_at(trames_vfs::AT_FDCWD, b"/dev/ptmx", 2, 0).unwrap();
        let pair = v.pty(master).unwrap().unwrap().pair.clone();
        let mut m = memory();
        let invoke = |v: &Vfs, fd, flags, m: &mut Memory| {
            DirectSyscalls::new(v.direct_descriptors())
                .with_resources(v.descriptor_factory())
                .invoke(29, [fd as u64, 0x5441, flags as u64, 0, 0, 0], m)
        };
        v.set_descriptor_limit(master + 1);
        assert_eq!(invoke(&v, master, 0, &mut m), Some(Err(Errno(22))));
        assert_eq!(invoke(&v, master, 2, &mut m), Some(Err(Errno(5))));
        pair.locked
            .store(false, std::sync::atomic::Ordering::Relaxed);
        assert_eq!(invoke(&v, master, 2, &mut m), Some(Err(Errno(24))));
        v.set_descriptor_limit(master + 4);
        let slave = invoke(&v, master, 2 | trames_vfs::O_CLOEXEC | O_NONBLOCK, &mut m)
            .unwrap()
            .unwrap() as u32;
        assert_eq!(
            v.flags(slave).unwrap() & (trames_vfs::O_CLOEXEC | O_NONBLOCK),
            trames_vfs::O_CLOEXEC | O_NONBLOCK
        );
        assert_eq!(invoke(&v, slave, 0, &mut m), Some(Err(Errno(25))));
        v.close(slave).unwrap();
        v.credentials = trames_vfs::Credentials::user(1000, 1000);
        assert_eq!(invoke(&v, master, 2, &mut m), Some(Err(Errno(13))));
        assert_eq!(v.eventfd(0, 0).unwrap(), slave);
    }

    #[test]
    fn pty_short_controls_keep_original_endpoint_fault_order_and_shared_state() {
        let mut v = Vfs::default();
        v.set_runtime_info(1, Default::default());
        let master = v.open_at(trames_vfs::AT_FDCWD, b"/dev/ptmx", 2, 0).unwrap();
        let pair = v.pty(master).unwrap().unwrap().pair.clone();
        pair.locked
            .store(false, std::sync::atomic::Ordering::Relaxed);
        let slave = v.open_pty_peer(master, 2).unwrap();
        let alias = v.dup(master, 0, false).unwrap();
        let direct = DirectSyscalls::new(v.direct_descriptors());
        let mut m = memory();
        for request in [0x80045430, 0x40045431, 0x80045439, 0x5420, 0x80045438] {
            assert_eq!(
                direct.invoke(29, [slave as u64, request, 0, 0, 0, 0], &mut m),
                Some(Err(Errno(25)))
            );
            assert_eq!(
                direct.invoke(29, [alias as u64, request, 0x1fff, 0, 0, 0], &mut m),
                Some(Err(Errno(14)))
            );
        }
        assert!(!pair.locked.load(std::sync::atomic::Ordering::Relaxed));
        assert!(!pair.packet.load(std::sync::atomic::Ordering::Relaxed));
        for (set, get) in [(0x40045431, 0x80045439), (0x5420, 0x80045438)] {
            m.write_array(0x1100, 7u32.to_le_bytes()).unwrap();
            assert_eq!(
                direct.invoke(29, [alias as u64, set, 0x1100, 0, 0, 0], &mut m),
                Some(Ok(0))
            );
            assert_eq!(
                direct.invoke(29, [master as u64, get, 0x1200, 0, 0, 0], &mut m),
                Some(Ok(0))
            );
            assert_eq!(m.read_array::<4>(0x1200).unwrap(), 1u32.to_le_bytes());
        }
        v.close(alias).unwrap();
        assert_eq!(
            v.open_at(trames_vfs::AT_FDCWD, b"/replacement", 0x42, 0o600)
                .unwrap(),
            alias
        );
        assert_eq!(
            direct.invoke(29, [alias as u64, 0x80045430, 0x1200, 0, 0, 0], &mut m),
            None
        );
        assert_eq!(
            direct.invoke(29, [master as u64, 0x80045430, 0x1200, 0, 0, 0], &mut m),
            Some(Ok(0))
        );
        assert_eq!(
            m.read_array::<4>(0x1200).unwrap(),
            pair.number.to_le_bytes()
        );
        assert!(!direct.supports_call(29, [master as u64, 0x5441, 2, 0, 0, 0]));
    }
    #[test]
    fn timer_control_updates_before_output_and_keeps_relative_and_absolute_state() {
        let mut vfs = Vfs::default();
        let fd = vfs.timerfd(1, 0).unwrap();
        let started = Instant::now();
        let direct = DirectSyscalls::new(vfs.direct_descriptors()).with_clock(started);
        let mut m = memory();
        m.write_array(0x1110, 3600u64.to_le_bytes()).unwrap();
        assert_eq!(
            direct.invoke(86, [fd as u64, 0, 0x1100, 0, 0, 0], &mut m),
            Some(Ok(0))
        );
        assert_eq!(
            direct.invoke(87, [fd as u64, 0x1200, 0, 0, 0, 0], &mut m),
            Some(Ok(0))
        );
        assert!(m.read_u64(0x1210).unwrap() >= 3599);
        assert_eq!(
            direct.invoke(86, [fd as u64, 0, 0x1100, 0x2000, 0, 0], &mut m),
            Some(Err(Errno(14)))
        );
        assert!(vfs.timerfd_get(fd).unwrap().1.as_secs() >= 3599);
        assert_eq!(
            direct.invoke(86, [fd as u64, 2, 0x1100, 0, 0, 0], &mut m),
            Some(Ok(0))
        );
        assert_eq!(
            direct.invoke(86, [fd as u64, 1, 0x1100, 0, 0, 0], &mut m),
            Some(Ok(0))
        );
        let old_deadline = vfs.timerfd_resource(fd).unwrap().update(None).1;
        assert!(old_deadline.as_secs() >= 3599);
        vfs.timerfd_set(fd, Duration::ZERO, Some(Instant::now()))
            .unwrap();
        assert_eq!(
            direct.invoke(63, [fd as u64, 0x1300, 7, 0, 0, 0], &mut m),
            Some(Err(Errno(22)))
        );
        assert_eq!(
            direct.invoke(63, [fd as u64, 0x1300, 8, 0, 0, 0], &mut m),
            Some(Ok(8))
        );
        assert_eq!(m.read_u64(0x1300).unwrap(), 1);
    }
    #[test]
    fn worker_created_resources_wait_on_the_original_ofd_after_close_and_reuse() {
        for kind in 0..4 {
            let mut v = Vfs::default();
            let direct =
                DirectSyscalls::new(v.direct_descriptors()).with_resources(v.descriptor_factory());
            let mut m = memory();
            let mut writer = None;
            let fd = match kind {
                0 => direct.invoke_creation(19, [0; 6], &mut m).unwrap().unwrap() as u32,
                1 => direct
                    .invoke_creation(85, [1, 0, 0, 0, 0, 0], &mut m)
                    .unwrap()
                    .unwrap() as u32,
                2 => {
                    assert_eq!(
                        direct.invoke_creation(59, [0x1100, 0, 0, 0, 0, 0], &mut m),
                        Some(Ok(0))
                    );
                    let r = m.read_array::<8>(0x1100).unwrap();
                    writer = Some(u32::from_le_bytes(r[4..].try_into().unwrap()));
                    u32::from_le_bytes(r[..4].try_into().unwrap())
                }
                _ => direct.invoke_creation(26, [0; 6], &mut m).unwrap().unwrap() as u32,
            };
            if kind == 3 {
                v.inotify_add(fd, b"/", 0x100).unwrap();
            }
            let target: Arc<dyn IoWake> = Arc::new(Target);
            let wait = pending(
                direct
                    .start(
                        63,
                        [fd as u64, 0x1200, if kind == 3 { 128 } else { 8 }, 0, 0, 0],
                        &mut m,
                        1,
                        &Arc::downgrade(&target),
                        None,
                    )
                    .unwrap(),
            );
            let alias = v.dup(fd, 0, false).unwrap();
            v.close(fd).unwrap();
            assert_eq!(
                direct.invoke_creation(19, [9, trames_vfs::O_NONBLOCK as u64, 0, 0, 0, 0], &mut m),
                Some(Ok(fd as u64))
            );
            m.write_array(0x1100, 7u64.to_le_bytes()).unwrap();
            match kind {
                0 => assert_eq!(
                    direct.invoke(64, [alias as u64, 0x1100, 8, 0, 0, 0], &mut m),
                    Some(Ok(8))
                ),
                1 => {
                    assert_eq!(v.next_timerfd_deadline(), None);
                    v.timerfd_set(alias, Duration::ZERO, Some(Instant::now()))
                        .unwrap();
                    assert!(v.next_timerfd_deadline().is_some());
                }
                2 => assert_eq!(
                    direct.invoke(64, [writer.unwrap() as u64, 0x1100, 1, 0, 0, 0], &mut m),
                    Some(Ok(1))
                ),
                _ => v.import_file(b"/created", vec![]).unwrap(),
            }
            assert!(wait.signal.ready());
            let IoAttempt::Complete(result) = direct.resume(wait, &mut m) else {
                panic!("new resource wait did not wake")
            };
            assert!(result.unwrap() > 0);
            v.close(alias).unwrap();
            v.close(fd).unwrap();
            if let Some(writer) = writer {
                v.close(writer).unwrap();
            }
        }
    }
    #[test]
    fn timer_rearm_and_disarm_refresh_a_parked_reads_resource_deadline() {
        let mut v = Vfs::default();
        let fd = v.timerfd(1, 0).unwrap();
        let direct = DirectSyscalls::new(v.direct_descriptors());
        let first = Instant::now() + Duration::from_secs(3600);
        v.timerfd_set(fd, Duration::ZERO, Some(first)).unwrap();
        let mut m = memory();
        let target: Arc<dyn IoWake> = Arc::new(Target);
        let wait = pending(
            direct
                .start(
                    63,
                    [fd as u64, 0x1100, 8, 0, 0, 0],
                    &mut m,
                    1,
                    &Arc::downgrade(&target),
                    None,
                )
                .unwrap(),
        );
        assert_eq!(wait.deadline, None);
        assert_eq!(wait.wake_deadline(), Some(first));
        let next = first + Duration::from_secs(3600);
        v.timerfd_set(fd, Duration::ZERO, Some(next)).unwrap();
        assert!(wait.signal.ready());
        let wait = pending(direct.resume(wait, &mut m));
        assert_eq!(wait.wake_deadline(), Some(next));
        v.timerfd_set(fd, Duration::ZERO, None).unwrap();
        assert!(wait.signal.ready());
        let wait = pending(direct.resume(wait, &mut m));
        assert_eq!(wait.wake_deadline(), None);
        drop(wait);
        assert_eq!(direct.timer_completed(), 0);
    }
    #[test]
    fn ppoll_mixed_resources_preflight_invalid_fd_and_preserve_timeout_and_mask_boundaries() {
        let mut v = Vfs::default();
        let [r, w] = v.pipe(0).unwrap();
        let event = v.eventfd(1, 0).unwrap();
        let [a, b] = v.socketpair(1, 1, 0).unwrap();
        let direct = DirectSyscalls::new(v.direct_descriptors());
        let mut m = memory();
        for (i, fd) in [r, event, a, u32::MAX].into_iter().enumerate() {
            let at = 0x1100 + i as u64 * 8;
            m.write_array(at, fd.to_le_bytes()).unwrap();
            m.write_array(at + 4, 0xaabb0001u32.to_le_bytes()).unwrap();
        }
        v.write(w, b"p").unwrap();
        v.write(b, b"s").unwrap();
        let args = [0x1100, 4, 0, 0, 0, 0];
        assert_eq!(direct.invoke(73, args, &mut m), Some(Ok(3)));
        for i in 0..4 {
            assert_eq!(
                m.read_array::<2>(0x1106 + i * 8).unwrap(),
                (if i < 3 { 1u16 } else { 0 }).to_le_bytes()
            );
        }
        let before = m.read_array::<32>(0x1100).unwrap();
        m.write_array(0x1118, 999u32.to_le_bytes()).unwrap();
        assert_eq!(direct.invoke(73, args, &mut m), Some(Ok(4)));
        assert_eq!(m.read_array::<2>(0x111e).unwrap(), 32u16.to_le_bytes());
        assert_eq!(m.read_array::<24>(0x1100).unwrap(), before[..24]);
        assert_eq!(
            direct.invoke(73, [0x1ffc, 1, 0, 0, 0, 0], &mut m),
            Some(Err(Errno(14)))
        );
        assert!(direct.supports_call(73, [0, 0, 0, 0x1200, 8, 0]));
        assert_eq!(
            direct.invoke(73, [0, 0, 0x1200, 0, 0, 0], &mut m),
            Some(Ok(0))
        );
        assert_eq!(v.read(r, 1).unwrap(), b"p");
        assert_eq!(v.read(a, 1).unwrap(), b"s");
    }
    #[test]
    fn accepted_ppoll_keeps_original_pipe_after_close_and_numeric_reuse() {
        let mut v = Vfs::default();
        let [reader, writer] = v.pipe(0).unwrap();
        let direct = DirectSyscalls::new(v.direct_descriptors());
        let mut m = memory();
        m.write_array(0x1100, reader.to_le_bytes()).unwrap();
        m.write_array(0x1104, 1u32.to_le_bytes()).unwrap();
        let target: Arc<dyn IoWake> = Arc::new(Target);
        let wait = pending(
            direct
                .start(
                    73,
                    [0x1100, 1, 0, 0, 0, 0],
                    &mut m,
                    1,
                    &Arc::downgrade(&target),
                    None,
                )
                .unwrap(),
        );
        v.close(reader).unwrap();
        let [replacement, new_writer] = v.pipe(0).unwrap();
        assert_eq!(replacement, reader);
        v.write(new_writer, b"new").unwrap();
        let wait = pending(direct.resume(wait, &mut m));
        v.write(writer, b"old").unwrap();
        assert!(wait.signal.ready());
        assert_eq!(complete(direct.resume(wait, &mut m)), Ok(1));
        assert_eq!(m.read_array::<2>(0x1106).unwrap(), 1u16.to_le_bytes());
        assert_eq!(v.write(writer, b"x"), Err(Errno(32)));
        assert_eq!(v.read(replacement, 3).unwrap(), b"new");
    }
    #[test]
    fn ppoll_checkpoint_rearms_original_set_without_reimporting_changed_guest_buffers() {
        let mut v = Vfs::default();
        let [reader, writer] = v.pipe(0).unwrap();
        let direct = DirectSyscalls::new(v.direct_descriptors());
        let mut m = memory();
        m.map(0x3000, PAGE_SIZE, Permissions::RW).unwrap();
        m.write_array(0x3000, 60u64.to_le_bytes()).unwrap();
        m.write_array(0x3008, 0u64.to_le_bytes()).unwrap();
        m.write_array(0x1100, reader.to_le_bytes()).unwrap();
        m.write_array(0x1104, 1u32.to_le_bytes()).unwrap();
        let args = [0x1100, 1, 0x3000, 0, 0, 0];
        let first: Arc<dyn IoWake> = Arc::new(Target);
        let wait = pending(
            direct
                .start(73, args, &mut m, 1, &Arc::downgrade(&first), None)
                .unwrap(),
        );
        let original_signal = wait.signal.clone();
        let deadline = wait.deadline;
        let accepted = wait.retained_poll.clone().unwrap();
        drop(wait);
        v.close(reader).unwrap();
        let [replacement, new_writer] = v.pipe(0).unwrap();
        assert_eq!(replacement, reader);
        v.write(new_writer, b"new").unwrap();
        m.write_array(0x1100, writer.to_le_bytes()).unwrap();
        m.write_array(0x1104, 4u32.to_le_bytes()).unwrap();
        m.unmap(0x3000, PAGE_SIZE).unwrap();
        let fresh = DirectSyscalls::new(v.direct_descriptors());
        let next: Arc<dyn IoWake> = Arc::new(Target);
        let wait = pending(fresh.start_retained_poll(
            accepted,
            args,
            &mut m,
            1,
            &Arc::downgrade(&next),
            deadline,
        ));
        assert_eq!(wait.deadline, deadline);
        assert!(!wait.signal.ready());
        v.write(writer, b"old").unwrap();
        assert!(wait.signal.ready());
        assert!(!original_signal.ready());
        assert_eq!(complete(fresh.resume(wait, &mut m)), Ok(1));
        assert_eq!(m.read_array::<4>(0x1100).unwrap(), writer.to_le_bytes());
        assert_eq!(m.read_array::<2>(0x1104).unwrap(), 4u16.to_le_bytes());
        assert_eq!(m.read_array::<2>(0x1106).unwrap(), 1u16.to_le_bytes());
        assert_eq!(v.write(writer, b"x"), Err(Errno(32)));
        assert_eq!(v.read(replacement, 3).unwrap(), b"new");
    }

    #[test]
    fn epoll_wait_retains_original_epoll_after_close_reuse_and_new_epoch() {
        let mut v = Vfs::default();
        let event = v.eventfd(0, 0).unwrap();
        let ep = v.epoll_create(0).unwrap();
        v.epoll_ctl(ep, 1, event, 1, 42).unwrap();
        let mut m = memory();
        let target: Arc<dyn IoWake> = Arc::new(Target);
        let direct = DirectSyscalls::new(v.direct_descriptors());
        let args = [ep as u64, 0x1100, 1, u64::MAX, 0, 0];
        let wait = pending(
            direct
                .start(22, args, &mut m, 1, &Arc::downgrade(&target), None)
                .unwrap(),
        );
        v.close(ep).unwrap();
        let replacement = v.epoll_create(0).unwrap();
        assert_eq!(replacement, ep);
        let ready = v.eventfd(1, 0).unwrap();
        v.epoll_ctl(replacement, 1, ready, 1, 999).unwrap();
        assert!(!wait.signal.ready());
        v.write(event, &1u64.to_le_bytes()).unwrap();
        assert!(wait.signal.ready());
        let fresh = DirectSyscalls::new(v.direct_descriptors());
        assert_eq!(complete(fresh.resume(wait, &mut m)), Ok(1));
        assert_eq!(m.read_u64(0x1108).unwrap(), 42);
        assert_eq!(
            v.epoll_wait(replacement, 1, |_, _| Ok(None)).unwrap(),
            vec![(1, 999)]
        );
    }
    #[test]
    fn eventless_regular_file_poll_retains_the_complete_accepted_ofd_until_cancel() {
        let mut v = Vfs::default();
        let fd = v.open_at(-100, b"/poll-file", 0x42, 0o600).unwrap();
        let contender = v.open_at(-100, b"/poll-file", 2, 0).unwrap();
        v.flock(fd, 6).unwrap();
        let direct = DirectSyscalls::new(v.direct_descriptors());
        let mut m = memory();
        m.write_array(0x1100, fd.to_le_bytes()).unwrap();
        m.write_array(0x1104, 0u32.to_le_bytes()).unwrap();
        let target: Arc<dyn IoWake> = Arc::new(Target);
        let wait = pending(
            direct
                .start(
                    73,
                    [0x1100, 1, 0, 0, 0, 0],
                    &mut m,
                    1,
                    &Arc::downgrade(&target),
                    None,
                )
                .unwrap(),
        );
        v.close(fd).unwrap();
        assert_eq!(v.flock(contender, 6), Err(Errno(11)));
        drop(wait);
        v.flock(contender, 6).unwrap();
    }
    fn unix_message(memory: &mut Memory, control_size: u64) {
        for (address, value) in [
            (0x1010, 0x1080u64),
            (0x1018, 2),
            (0x1020, 0x1300),
            (0x1028, control_size),
            (0x1080, 0x1100),
            (0x1088, 2),
            (0x1090, 0x1102),
            (0x1098, 2),
        ] {
            memory.write_array(address, value.to_le_bytes()).unwrap();
        }
        memory.write(0x1100, b"abcd").unwrap();
    }
    #[test]
    fn unix_scalar_and_message_bytes_match_the_original_socket_abi() {
        for number in [206, 207, 211, 212] {
            for flags in [
                0,
                if matches!(number, 207 | 212) {
                    2
                } else {
                    0x4000
                },
            ] {
                let mut results = Vec::new();
                for worker in [false, true] {
                    let mut linux = Linux::new(0x10000);
                    let [fd, peer] = linux.vfs.socketpair(1, 1, 0).unwrap();
                    let mut m = memory();
                    let receive = matches!(number, 207 | 212);
                    unix_message(&mut m, if receive { 32 } else { 0 });
                    m.write_array(0x1260, 2u32.to_le_bytes()).unwrap();
                    if receive {
                        linux.vfs.write(peer, b"wxyz").unwrap();
                    }
                    let args = if number < 210 {
                        [
                            fd as u64,
                            0x1100,
                            4,
                            flags,
                            if receive { 0x1250 } else { 0 },
                            0x1260,
                        ]
                    } else {
                        [fd as u64, 0x1000, flags, 0, 0, 0]
                    };
                    let result = if worker {
                        let direct = DirectSyscalls::new(linux.vfs.direct_descriptors());
                        let result = direct.invoke(number, args, &mut m).expect("byte-only call");
                        assert_eq!(direct.socket_completed(), 1);
                        result
                    } else {
                        linux.network_syscall(number as u64, args, &mut m)
                    };
                    assert_eq!(result, Ok(4));
                    let queued = if receive {
                        linux.vfs.readable_bytes(fd).unwrap().unwrap() as u64
                    } else {
                        assert_eq!(linux.vfs.read(peer, 4).unwrap(), b"abcd");
                        0
                    };
                    results.push((m.read_array::<1024>(0x1000).unwrap(), queued));
                }
                assert_eq!(results[0], results[1], "number={number} flags={flags}");
            }
        }
    }
    #[test]
    fn unix_preflight_waitall_nonblocking_shutdown_and_sigpipe_keep_their_boundaries() {
        let mut vfs = Vfs::default();
        let [fd, peer] = vfs.socketpair(1, 1, 0).unwrap();
        let direct = DirectSyscalls::new(vfs.direct_descriptors());
        let mut m = memory();
        unix_message(&mut m, 0);
        vfs.write(peer, b"ab").unwrap();
        m.write_array(0x1090, 0x2000u64.to_le_bytes()).unwrap();
        assert_eq!(
            direct.invoke(212, [fd as u64, 0x1000, 0, 0, 0, 0], &mut m),
            Some(Err(Errno(14)))
        );
        assert_eq!(vfs.readable_bytes(fd).unwrap(), Some(2));
        assert_eq!(
            direct.invoke(207, [fd as u64, 0x1100, 4, 0x100, 0, 0], &mut m),
            None
        );
        assert_eq!(vfs.readable_bytes(fd).unwrap(), Some(2));
        assert_eq!(
            direct.invoke(29, [fd as u64, 0x541b, 0x1180, 0, 0, 0], &mut m),
            Some(Ok(0))
        );
        assert_eq!(m.read_array::<4>(0x1180).unwrap(), 2u32.to_le_bytes());
        assert!(!direct.supports_call(29, [fd as u64, 0x1234, 0, 0, 0, 0]));
        assert_eq!(
            direct.invoke(207, [fd as u64, 0x1100, 4, 0x140, 0, 0], &mut m),
            Some(Ok(2))
        );
        assert_eq!(
            direct.invoke(207, [fd as u64, 0x1100, 4, 0x40, 0, 0], &mut m),
            Some(Err(Errno(11)))
        );
        assert_eq!(
            direct.invoke(210, [peer as u64, 1, 0, 0, 0, 0], &mut m),
            Some(Ok(0))
        );
        assert_eq!(
            direct.invoke(207, [fd as u64, 0x1100, 4, 0x100, 0, 0], &mut m),
            Some(Ok(0))
        );
        vfs.close(peer).unwrap();
        assert_eq!(
            direct.invoke(206, [fd as u64, 0x1100, 1, 0, 0, 0], &mut m),
            Some(Err(Errno(32)))
        );
        assert_eq!(
            direct.invoke(206, [fd as u64, 0x1100, 1, 0x4000, 0, 0], &mut m),
            Some(Err(Errno(32)))
        );
    }
    #[test]
    fn unix_message_rights_defer_before_bytes_and_use_the_original_owner_once() {
        let mut linux = Linux::new(0x10000);
        let [fd, peer] = linux.vfs.socketpair(1, 1, 0).unwrap();
        let [reader, writer] = linux.vfs.pipe(0).unwrap();
        let direct = DirectSyscalls::new(linux.vfs.direct_descriptors());
        let mut m = memory();
        unix_message(&mut m, 24);
        m.write_array(0x1300, 20u64.to_le_bytes()).unwrap();
        m.write_array(0x1308, 1u32.to_le_bytes()).unwrap();
        m.write_array(0x130c, 1u32.to_le_bytes()).unwrap();
        m.write_array(0x1310, writer.to_le_bytes()).unwrap();
        let args = [fd as u64, 0x1000, 0, 0, 0, 0];
        assert_eq!(direct.invoke(211, args, &mut m), None);
        assert_eq!(linux.vfs.readable_bytes(peer).unwrap(), Some(0));
        let receive = [peer as u64, 0x1000, 0x40000000, 0, 0, 0];
        let target: Arc<dyn IoWake> = Arc::new(Target);
        let pending = pending(
            direct
                .start(212, receive, &mut m, 7, &Arc::downgrade(&target), None)
                .unwrap(),
        );
        assert_eq!(linux.network_syscall(211, args, &mut m), Ok(4));
        assert!(pending.signal.ready());
        assert!(matches!(
            direct.resume(pending, &mut m),
            IoAttempt::Checkpoint
        ));
        assert_eq!(linux.vfs.readable_bytes(peer).unwrap(), Some(4));
        assert_eq!(linux.network_syscall(212, receive, &mut m), Ok(4));
        let received = u32::from_le_bytes(m.read_array(0x1310).unwrap());
        assert_ne!(
            linux.vfs.flags(received).unwrap() & trames_vfs::O_CLOEXEC,
            0
        );
        linux.vfs.close(writer).unwrap();
        linux.vfs.write(received, b"still alive").unwrap();
        assert_eq!(linux.vfs.read(reader, 16).unwrap(), b"still alive");
        assert_eq!(direct.socket_completed(), 0);
    }
    #[test]
    fn file_scalar_vector_positioned_seek_and_stat_share_the_original_abi() {
        for number in 63..=70 {
            let mut vfs = Vfs::default();
            vfs.import_file(b"/data", b"abcdefgh".to_vec()).unwrap();
            let fd = vfs.open_at(trames_vfs::AT_FDCWD, b"/data", 2, 0).unwrap();
            let mut epoch = trames_vfs::FileEpoch::default();
            let direct =
                DirectSyscalls::new(vfs.direct_descriptors()).with_files(epoch.capture(&vfs, true));
            let mut m = memory();
            m.write(0x1100, b"1234").unwrap();
            for (address, value) in [(0x1000, 0x1100), (0x1008, 2), (0x1010, 0x1102), (0x1018, 2)] {
                m.write_array(address, (value as u64).to_le_bytes())
                    .unwrap();
            }
            let vector = matches!(number, 65 | 66 | 69 | 70);
            let args = [
                fd as u64,
                if vector { 0x1000 } else { 0x1100 },
                if vector { 2 } else { 4 },
                2,
                0,
                0,
            ];
            assert_eq!(direct.invoke_file(number, args, &mut m), Some(Ok(4)));
            assert_eq!(vfs.seek(fd, 0, 1).unwrap(), if number < 67 { 4 } else { 0 });
            if number % 2 == 0 {
                assert_eq!(
                    vfs.pread(fd, 8, 0).unwrap(),
                    if number < 67 {
                        b"1234efgh"
                    } else {
                        b"ab1234gh"
                    }
                );
            } else {
                assert_eq!(
                    m.read_array::<4>(0x1100).unwrap(),
                    if number < 67 { *b"abcd" } else { *b"cdef" }
                );
            }
            assert_eq!(
                direct.invoke_file(80, [fd as u64, 0x1200, 0, 0, 0, 0], &mut m),
                Some(Ok(0))
            );
            assert_eq!(
                m.read_array::<128>(0x1200).unwrap(),
                vfs.stat_fd(fd).unwrap()
            );
            assert_eq!(
                direct.invoke_file(62, [fd as u64, 0, 1, 0, 0, 0], &mut m),
                Some(Ok(if number < 67 { 4 } else { 0 }))
            );
            assert_eq!(direct.file_completed(), 3);
            epoch.finish();
        }
    }
    #[test]
    fn positioned_write_keeps_the_accessible_prefix_and_source_growth_preserves_position() {
        let mut vfs = Vfs::default();
        vfs.import_file(b"/data", b"abcd".to_vec()).unwrap();
        let fd = vfs.open_at(trames_vfs::AT_FDCWD, b"/data", 2, 0).unwrap();
        let mut epoch = trames_vfs::FileEpoch::default();
        let direct =
            DirectSyscalls::new(vfs.direct_descriptors()).with_files(epoch.capture(&vfs, true));
        let mut m = memory();
        m.write(0x1100, b"12345678").unwrap();
        for (address, value) in [(0x1000, 0x1100), (0x1008, 2), (0x1010, 0x2000), (0x1018, 2)] {
            m.write_array(address, (value as u64).to_le_bytes())
                .unwrap();
        }
        assert_eq!(
            direct.invoke_file(70, [fd as u64, 0x1000, 2, 0, 0, 0], &mut m),
            Some(Ok(2))
        );
        assert_eq!(vfs.pread(fd, 8, 0).unwrap(), b"12cd");
        assert_eq!(vfs.seek(fd, 0, 1), Ok(0));
        assert_eq!(
            direct.invoke_file(64, [fd as u64, 0x1100, 8, 0, 0, 0], &mut m),
            Some(Ok(8))
        );
        assert_eq!(vfs.seek(fd, 0, 1).unwrap(), 8);
        assert_eq!(vfs.pread(fd, 8, 0).unwrap(), b"12345678");
        vfs.seek(fd, 0, 0).unwrap();
        assert_eq!(
            direct.invoke_file(63, [fd as u64, 0x1100, 8, 0, 0, 0], &mut m),
            Some(Ok(8))
        );
        assert_eq!(m.read_array::<8>(0x1100).unwrap(), *b"12345678");
        assert_eq!(
            direct.invoke_file(67, [fd as u64, 0x2000, 8, u64::MAX, 0, 0], &mut m),
            Some(Err(Errno(14)))
        );
        assert_eq!(
            direct.invoke_file(69, [fd as u64, 0x2000, 2, u64::MAX, 0, 0], &mut m),
            Some(Err(Errno(22)))
        );
        epoch.finish();
    }
    #[test]
    fn blocking_flock_notification_and_retry_keep_original_lease_after_fd_reuse() {
        let mut v = Vfs::default();
        let a = v.open_at(-100, b"/lock", 0x42, 0o600).unwrap();
        let b = v.open_at(-100, b"/lock", 2, 0).unwrap();
        v.flock(a, 5).unwrap();
        v.flock(b, 5).unwrap();
        let mut files = trames_vfs::FileEpoch::default();
        let direct =
            DirectSyscalls::new(v.direct_descriptors()).with_files(files.capture(&v, true));
        let target: Arc<dyn IoWake> = Arc::new(Target);
        let mut m = memory();
        let args = [a as u64, 2, 0, 0, 0, 0];
        // Legacy dispatch cannot speculatively release a conversion's old SH.
        assert!(direct.invoke_file(32, args, &mut m).is_none());
        assert_eq!(v.flock(b, 6), Err(Errno(11)));
        v.flock(b, 5).unwrap();
        let wait = pending(
            direct
                .start(32, args, &mut m, 1, &Arc::downgrade(&target), None)
                .unwrap(),
        );
        assert!(!wait.signal.ready());
        // The failed EX conversion released a's SH, allowing b to convert.
        v.flock(b, 6).unwrap();
        let request = wait.flock.as_ref().unwrap().clone();
        let (_, retained) = v.retain_flock(a, 2).unwrap();
        v.close(a).unwrap();
        let reused = v.open_at(-100, b"/new", 0x42, 0o600).unwrap();
        assert_eq!(reused, a);
        v.flock(reused, 6).unwrap();
        v.flock(b, 8).unwrap();
        assert!(wait.signal.ready());
        assert_eq!(complete(direct.resume(wait, &mut m)), Ok(0));
        assert_eq!(v.flock(b, 6), Err(Errno(11)));
        assert_eq!(direct.fd_control_completed(), 1);
        drop(retained);
        drop(request); // last original reference unlocks /lock.
        assert_eq!(v.flock(b, 6), Ok(()));
        files.finish();
    }

    struct TcpTarget(Arc<trames_vfs::HostEvents>);
    impl IoWake for TcpTarget {
        fn wake_io(&self, _: &Arc<IoSignal>) {}
        fn host_events(&self) -> std::io::Result<Option<Arc<trames_vfs::HostEvents>>> {
            Ok(Some(self.0.clone()))
        }
    }
    #[test]
    fn pending_tcp_uses_original_transport_until_completion_and_releases_close() {
        use std::{
            io::{Read, Write},
            net::{Ipv4Addr, TcpListener},
        };
        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
        let mut v = Vfs::default();
        v.configure_network(trames_vfs::NetworkMode::Loopback)
            .unwrap();
        let fd = v.socket(2, 1, 0).unwrap();
        let socket = v.socket_fd(fd).unwrap();
        assert!(matches!(
            socket.connect(listener.local_addr().unwrap()),
            Ok(()) | Err(trames_net::NetError(115))
        ));
        let (mut peer, _) = listener.accept().unwrap();
        assert_eq!(socket.connect_complete(), Ok(true));
        drop(socket);
        let direct = DirectSyscalls::default().with_network(v.direct_network());
        let mut m = memory();
        let hub = trames_vfs::HostEvents::new().unwrap();
        let target: Arc<dyn IoWake> = Arc::new(TcpTarget(hub.clone()));
        let wait = pending(
            direct
                .start(
                    63,
                    [fd as u64, 0x1100, 1, 0, 0, 0],
                    &mut m,
                    1,
                    &Arc::downgrade(&target),
                    None,
                )
                .unwrap(),
        );
        assert!(wait.native_tcp.is_some());
        assert_eq!(v.close_quiescent_tcp(fd), None);
        assert!(v.socket_fd(fd).is_ok());
        // Force the old joined teardown in this component test. A same-epoch
        // retry still uses its original accepted transport, never the reused FD.
        v.close(fd).unwrap();
        let replacement = v.eventfd(7, 0).unwrap();
        assert_eq!(replacement, fd);
        peer.write_all(b"o").unwrap();
        hub.wait(Some(Instant::now() + Duration::from_secs(2)))
            .unwrap();
        assert_eq!(complete(direct.resume(wait, &mut m)), Ok(1));
        assert_eq!(m.read_array::<1>(0x1100).unwrap(), *b"o");
        assert_eq!(v.read(replacement, 8).unwrap(), 7u64.to_le_bytes());
        peer.set_read_timeout(Some(Duration::from_secs(2))).unwrap();
        assert_eq!(peer.read(&mut [0]).unwrap(), 0);
        assert_eq!(direct.socket_completed(), 1);
    }
    #[test]
    fn tcp_timeout_and_cancellation_drop_all_accepted_transport_leases() {
        use std::{
            io::Read,
            net::{Ipv4Addr, TcpListener},
        };
        for expired in [false, true] {
            let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
            let mut v = Vfs::default();
            v.configure_network(trames_vfs::NetworkMode::Loopback)
                .unwrap();
            let fd = v.socket(2, 1, 0).unwrap();
            let socket = v.socket_fd(fd).unwrap();
            assert!(matches!(
                socket.connect(listener.local_addr().unwrap()),
                Ok(()) | Err(trames_net::NetError(115))
            ));
            let (mut peer, _) = listener.accept().unwrap();
            assert_eq!(socket.connect_complete(), Ok(true));
            drop(socket);
            let direct = DirectSyscalls::default().with_network(v.direct_network());
            let mut m = memory();
            let target: Arc<dyn IoWake> =
                Arc::new(TcpTarget(trames_vfs::HostEvents::new().unwrap()));
            let result = direct
                .start(
                    63,
                    [fd as u64, 0x1100, 1, 0, 0, 0],
                    &mut m,
                    1,
                    &Arc::downgrade(&target),
                    expired.then(Instant::now),
                )
                .unwrap();
            if expired {
                assert_eq!(complete(result), Err(Errno(11)));
            } else {
                let wait = pending(result);
                assert_eq!(v.close_quiescent_tcp(fd), None);
                drop(wait);
            }
            assert_eq!(v.close_quiescent_tcp(fd), Some(Ok(())));
            peer.set_read_timeout(Some(Duration::from_secs(2))).unwrap();
            assert_eq!(peer.read(&mut [0]).unwrap(), 0);
        }
    }

    struct Target;
    impl IoWake for Target {
        fn wake_io(&self, _: &Arc<IoSignal>) {}
    }

    #[test]
    fn native_tcp_epoll_and_ppoll_park_on_edges_without_delaying_last_close() {
        use std::{
            io::{Read, Write},
            net::{Ipv4Addr, TcpListener},
        };
        for epoll in [false, true] {
            let mut vfs = trames_vfs::Vfs::default();
            vfs.configure_network(trames_net::NetworkMode::Loopback)
                .unwrap();
            let fd = vfs.socket(2, 1, 0).unwrap();
            let ep = vfs.epoll_create(0).unwrap();
            // Real clients commonly register before connect completes. Capture
            // promotes this original interest, rather than requiring re-ADD.
            vfs.epoll_ctl(ep, 1, fd, 1, 42).unwrap();
            let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
            let socket = vfs.socket_fd(fd).unwrap();
            assert!(matches!(
                socket.connect(listener.local_addr().unwrap()),
                Ok(()) | Err(trames_net::NetError(115))
            ));
            let (mut peer, _) = listener.accept().unwrap();
            assert_eq!(socket.connect_complete(), Ok(true));
            drop(socket);
            vfs.direct_network();
            let direct = DirectSyscalls::new(vfs.direct_descriptors());
            let mut m = memory();
            let (number, args) = if epoll {
                (22, [ep as u64, 0x1100, 1, 2000, 0, 0])
            } else {
                m.write_array(0x1100, (fd as u64 | (1u64 << 32)).to_le_bytes())
                    .unwrap();
                m.write_array(0x1200, 2u64.to_le_bytes()).unwrap();
                m.write_array(0x1208, 0u64.to_le_bytes()).unwrap();
                (73, [0x1100, 1, 0x1200, 0, 0, 0])
            };
            let hub = trames_vfs::HostEvents::new().unwrap();
            let target: Arc<dyn IoWake> = Arc::new(TcpTarget(hub.clone()));
            let weak = Arc::downgrade(&target);
            let wait = pending(
                direct
                    .start(number, args, &mut m, 1, &weak, None)
                    .expect("worker TCP poll admission"),
            );
            hub.wait(Some(Instant::now() + Duration::from_millis(10)))
                .unwrap();
            assert!(
                !wait.signal.ready(),
                "read-only wait must ignore a writable level"
            );
            peer.write_all(b"x").unwrap();
            hub.wait(Some(Instant::now() + Duration::from_secs(2)))
                .unwrap();
            assert!(wait.signal.ready());
            assert_eq!(complete(direct.resume(wait, &mut m)), Ok(1));
            if epoll {
                assert_eq!(m.read_u64(0x1108).unwrap(), 42);
            } else {
                assert_eq!(m.read_array::<2>(0x1106).unwrap(), 1u16.to_le_bytes());
            }
            assert_eq!(vfs.read(fd, 1).unwrap(), b"x");
            let wait = pending(direct.start(number, args, &mut m, 1, &weak, None).unwrap());
            assert_eq!(
                vfs.close_quiescent_tcp(fd),
                Some(Ok(())),
                "poll subscriptions must not retain TCP I/O leases"
            );
            peer.set_read_timeout(Some(Duration::from_secs(2))).unwrap();
            assert_eq!(peer.read(&mut [0]).unwrap(), 0);
            assert_eq!(vfs.eventfd(1, 0).unwrap(), fd);
            if epoll {
                assert!(
                    direct
                        .descriptors
                        .get(ep)
                        .unwrap()
                        .epoll_wait(1)
                        .unwrap()
                        .is_empty(),
                    "reused FD must not retarget the interest"
                );
            }
            drop(wait);
        }
    }

    #[test]
    fn worker_epoll_control_matches_owner_event_layout_flags_and_fault_order() {
        for (op, address, events) in [
            (1, 0x1200, 1),
            (2, u64::MAX, 1),
            (3, 0x1200, 0xc0000001u32),
            (3, 0x1200, 0x10000),
            (0, 0x1200, 1),
            (3, 0x9000, 1),
            (0x100000002, u64::MAX, 1),
        ] {
            let mut outcomes = Vec::new();
            for worker in [false, true] {
                let mut linux = Linux::new(0x10000);
                let ep = linux.vfs.epoll_create(0).unwrap();
                let event = linux.vfs.eventfd(1, 0).unwrap();
                linux.vfs.epoll_ctl(ep, 1, event, 1, 7).unwrap();
                let mut m = memory();
                m.write_array(0x1200, events.to_le_bytes()).unwrap();
                m.write_array(0x1208, 99u64.to_le_bytes()).unwrap();
                let args = [ep as u64, op, event as u64, address, 0, 0];
                let result = if worker {
                    DirectSyscalls::new(linux.vfs.direct_descriptors())
                        .invoke_epoll_control(21, args, &m)
                        .expect("admitted epoll control")
                } else {
                    linux.syscall(21, args, &mut m, &mut crate::CapturedOutput::default())
                };
                outcomes.push((
                    result,
                    linux.vfs.epoll_wait(ep, 1, |_, _| Ok(None)).unwrap(),
                ));
            }
            assert_eq!(outcomes[0], outcomes[1], "op {op} addr {address:x}");
        }
    }
    #[test]
    fn parked_epoll_subscribes_to_a_new_interest_without_a_cohort_restart() {
        let mut vfs = Vfs::default();
        let ep = vfs.epoll_create(0).unwrap();
        let direct = DirectSyscalls::new(vfs.direct_descriptors());
        let target: Arc<dyn IoWake> = Arc::new(Target);
        let weak = Arc::downgrade(&target);
        let mut m = memory();
        let args = [ep as u64, 0x1100, 1, 2000, 0, 0];
        let IoAttempt::Blocked(wait) = direct.start(22, args, &mut m, 1, &weak, None).unwrap()
        else {
            panic!("empty epoll must park");
        };
        let event = vfs.eventfd(0, 0).unwrap();
        m.write_array(0x1200, 1u32.to_le_bytes()).unwrap();
        m.write_array(0x1208, 42u64.to_le_bytes()).unwrap();
        assert_eq!(
            direct.invoke_epoll_control(21, [ep as u64, 1, event as u64, 0x1200, 0, 0], &m),
            Some(Ok(0))
        );
        assert!(wait.signal.ready());
        let IoAttempt::Blocked(wait) = direct.resume(wait, &mut m) else {
            panic!("new unready source must remain parked");
        };
        assert!(!wait.signal.ready());
        vfs.write(event, &1u64.to_le_bytes()).unwrap();
        assert!(
            wait.signal.ready(),
            "new source is subscribed after ctl notification"
        );
        assert_eq!(complete(direct.resume(wait, &mut m)), Ok(1));
        assert_eq!(m.read_array::<8>(0x1108).unwrap(), 42u64.to_le_bytes());
        // DEL ignores its guest event pointer, including an invalid one.
        assert_eq!(
            direct.invoke_epoll_control(21, [ep as u64, 2, event as u64, u64::MAX, 0, 0], &m),
            Some(Ok(0))
        );
    }
    #[test]
    fn shared_byte_wait_and_fresh_dispatch_keep_original_ofd_after_close_and_reuse() {
        let mut vfs = Vfs::default();
        let [reader, writer] = vfs.pipe(0).unwrap();
        let direct = DirectSyscalls::default().with_membership(vfs.shared_files());
        let target: Arc<dyn IoWake> = Arc::new(Target);
        let mut m = memory();
        let args = [reader as u64, 0x1100, 1, 0, 0, 0];
        let wait = pending(
            direct
                .start(63, args, &mut m, 1, &Arc::downgrade(&target), None)
                .unwrap(),
        );
        assert!(wait.retained_byte.is_some());
        assert!(!wait.signal.ready());
        vfs.close(reader).unwrap();
        let [replacement, replacement_writer] = vfs.pipe(0).unwrap();
        assert_eq!(replacement, reader);
        vfs.write(replacement_writer, b"n").unwrap();
        assert!(!wait.signal.ready());
        let retained = wait.retained_byte.clone().unwrap();
        drop(wait); // checkpoint drops subscriptions, not accepted authority.
        let fresh = DirectSyscalls::default();
        let wait = pending(fresh.start_retained_byte(
            retained,
            63,
            args,
            &mut m,
            1,
            &Arc::downgrade(&target),
        ));
        vfs.write(writer, b"o").unwrap();
        assert!(wait.signal.ready());
        assert_eq!(complete(fresh.resume(wait, &mut m)), Ok(1));
        assert_eq!(m.read_array::<1>(0x1100).unwrap(), *b"o");
        assert_eq!(vfs.read(replacement, 1).unwrap(), b"n");
        assert_eq!(vfs.write(writer, b"x"), Err(Errno(32))); // completed lease released.
    }

    #[test]
    fn blocking_pipe_scalar_and_vector_writes_retain_progress_without_replaying_bytes() {
        for number in [64, 66] {
            for close_reader in [false, true] {
                let mut vfs = Vfs::default();
                let [reader, writer] = vfs.pipe(0).unwrap();
                let direct = DirectSyscalls::default().with_membership(vfs.shared_files());
                let target: Arc<dyn IoWake> = Arc::new(Target);
                let mut memory = Memory::default();
                memory.map(0x1000, 0x22000, Permissions::RW).unwrap();
                let bytes: Vec<_> = (0..131072).map(|i| (i % 251) as u8).collect();
                memory.write(0x2000, &bytes).unwrap();
                memory.write_array(0x1100, 0x2000u64.to_le_bytes()).unwrap();
                memory
                    .write_array(0x1108, (bytes.len() as u64).to_le_bytes())
                    .unwrap();
                let args = if number == 64 {
                    [writer as u64, 0x2000, bytes.len() as u64, u64::MAX, 0, 0]
                } else {
                    [writer as u64, 0x1100, 1, u64::MAX, 0, 0]
                };
                let wait = pending(
                    direct
                        .start_owned_byte(
                            None,
                            number,
                            args,
                            &mut memory,
                            1,
                            &Arc::downgrade(&target),
                        )
                        .unwrap(),
                );
                assert_eq!(
                    wait.retained_byte.as_ref().unwrap().partial_write(),
                    Some(65536)
                );
                if close_reader {
                    vfs.close(reader).unwrap();
                    assert_eq!(
                        complete(direct.resume_owned_byte(wait, &mut memory)),
                        Ok(65536)
                    );
                } else {
                    assert_eq!(vfs.read(reader, 65536).unwrap(), bytes[..65536]);
                    assert_eq!(
                        complete(direct.resume_owned_byte(wait, &mut memory)),
                        Ok(bytes.len() as u64)
                    );
                    assert_eq!(vfs.read(reader, 65536).unwrap(), bytes[65536..]);
                }
            }
        }
    }

    #[test]
    fn unix_stream_resumes_the_original_vectors_and_returns_partial_progress() {
        for number in [64, 66, 206] {
            for close in [false, true] {
                let mut vfs = Vfs::default();
                let [tx, rx] = vfs.socketpair(1, 1, 0).unwrap();
                let direct = DirectSyscalls::new(vfs.direct_descriptors());
                let target: Arc<dyn IoWake> = Arc::new(Target);
                let mut memory = Memory::default();
                let size = crate::MAX_WRITE + 8192;
                memory
                    .map(0x1000, (size + 8192) as u64, Permissions::RW)
                    .unwrap();
                let data: Vec<_> = (0..size).map(|i| (i % 251) as u8).collect();
                memory.write(0x2000, &data).unwrap();
                let args = if number == 66 {
                    // Cross the staging boundary inside the second iovec.
                    for (i, word) in [0x2000, 17, u64::MAX, 0, 0x2011, (size - 17) as u64]
                        .into_iter()
                        .enumerate()
                    {
                        memory
                            .write_array(0x1100 + 8 * i as u64, word.to_le_bytes())
                            .unwrap();
                    }
                    [tx as u64, 0x1100, 3, u64::MAX, 0, 0]
                } else {
                    [tx as u64, 0x2000, size as u64, 0, 0, 0]
                };
                assert_eq!(direct.invoke(number, args, &mut memory), None);
                assert_eq!(vfs.readable_bytes(rx).unwrap(), Some(0));
                let mut wait = pending(
                    direct
                        .start(number, args, &mut memory, 1, &Arc::downgrade(&target), None)
                        .unwrap(),
                );
                let count = wait
                    .retained_byte
                    .as_ref()
                    .unwrap()
                    .interrupted(&mut memory)
                    .unwrap()
                    .unwrap();
                assert!(count > 0 && count < size as u64);
                memory.write(0x1100, &[0; 48]).unwrap();
                if close {
                    vfs.close(rx).unwrap();
                    assert_eq!(complete(direct.resume(wait, &mut memory)), Ok(count));
                    continue;
                }
                let mut received = Vec::new();
                loop {
                    received.extend(vfs.read(rx, 61753).unwrap());
                    match direct.resume(wait, &mut memory) {
                        IoAttempt::Blocked(next) => wait = next,
                        attempt => {
                            assert_eq!(complete(attempt), Ok(size as u64));
                            break;
                        }
                    }
                }
                received.extend(vfs.read(rx, size).unwrap());
                assert_eq!(received, data);
            }
        }
    }

    #[test]
    fn unix_stream_timeout_nonblock_and_fault_preserve_queued_prefix() {
        for timeout in [true, false] {
            let mut v = Vfs::default();
            let [tx, rx] = v.socketpair(1, 1, 0).unwrap();
            let socket = v.local_socket(tx).unwrap().unwrap();
            socket.set_reuse(7, 1024).unwrap();
            let room = socket.buffer_size(false);
            let d = DirectSyscalls::new(v.direct_descriptors());
            let mut m = Memory::default();
            m.map(0x1000, 0x10000, Permissions::RW).unwrap();
            let target: Arc<dyn IoWake> = Arc::new(Target);
            let args = [tx as u64, 0x1000, 65536, 0, 0, 0];
            assert_eq!(d.invoke(64, args, &mut m), None);
            assert_eq!(v.readable_bytes(rx).unwrap(), Some(0));
            let mut wait = pending(
                d.start(64, args, &mut m, 1, &Arc::downgrade(&target), None)
                    .unwrap(),
            );
            if timeout {
                wait.deadline = Some(Instant::now());
            } else {
                v.set_status_flags(tx, O_NONBLOCK).unwrap();
            }
            assert_eq!(complete(d.resume(wait, &mut m)), Ok(room as u64));
            assert_eq!(v.read(rx, 65536).unwrap().len(), room);
            v.set_status_flags(tx, 0).unwrap();
            let fault = [tx as u64, 0x10ffd, 16, 0, 0, 0];
            m.write(0x10ffd, b"end").unwrap();
            assert_eq!(
                complete(
                    d.start(64, fault, &mut m, 1, &Arc::downgrade(&target), None)
                        .unwrap()
                ),
                Ok(3)
            );
            assert_eq!(v.read(rx, 16).unwrap(), b"end");
        }
    }

    #[test]
    fn shared_blocked_writer_keeps_original_endpoint_and_reports_epipe_to_owner() {
        let mut vfs = Vfs::default();
        let [reader, writer] = vfs.pipe(0).unwrap();
        vfs.write(writer, &vec![0; 65536]).unwrap();
        let direct = DirectSyscalls::default().with_membership(vfs.shared_files());
        let target: Arc<dyn IoWake> = Arc::new(Target);
        let mut m = memory();
        m.write(0x1100, b"x").unwrap();
        let args = [writer as u64, 0x1100, 1, 0, 0, 0];
        let wait = pending(
            direct
                .start_owned_byte(None, 64, args, &mut m, 1, &Arc::downgrade(&target))
                .unwrap(),
        );
        vfs.close(writer).unwrap();
        let [replacement, _] = vfs.pipe(0).unwrap();
        assert_eq!(replacement, writer);
        vfs.close(reader).unwrap();
        assert!(wait.signal.ready());
        assert_eq!(
            complete(direct.resume_owned_byte(wait, &mut m)),
            Err(Errno(32))
        );
    }

    #[test]
    fn parked_byte_retry_reads_live_nonblock_but_poll_ignores_status_flags() {
        let mut vfs = Vfs::default();
        let [read, _write] = vfs.pipe(0).unwrap();
        let alias = vfs.dup(read, 0, false).unwrap();
        let direct = DirectSyscalls::new(vfs.direct_descriptors());
        let flags = vfs.fd_flags_snapshot();
        let target: Arc<dyn IoWake> = Arc::new(Target);
        let mut m = memory();
        let wait = pending(
            direct
                .start(
                    63,
                    [read as u64, 0x1100, 1, 0, 0, 0],
                    &mut m,
                    1,
                    &Arc::downgrade(&target),
                    None,
                )
                .unwrap(),
        );
        flags.set_nonblocking(alias, true).unwrap();
        assert!(!wait.signal.ready(), "FIONBIO is not a resource wake");
        assert_eq!(complete(direct.resume(wait, &mut m)), Err(Errno(11)));
        m.write_array(0x1200, [0u8; 8]).unwrap();
        m.write_array(0x1200, read.to_le_bytes()).unwrap();
        m.write_array(0x1204, 1u16.to_le_bytes()).unwrap();
        let wait = pending(
            direct
                .start(
                    73,
                    [0x1200, 1, 0, 0, 0, 0],
                    &mut m,
                    1,
                    &Arc::downgrade(&target),
                    None,
                )
                .unwrap(),
        );
        drop(pending(direct.resume(wait, &mut m)));
    }
    fn pending(attempt: IoAttempt) -> PendingIo {
        match attempt {
            IoAttempt::Blocked(pending) => pending,
            _ => panic!("expected blocked I/O"),
        }
    }
    fn complete(attempt: IoAttempt) -> Result<u64, Errno> {
        match attempt {
            IoAttempt::Complete(result) => result,
            _ => panic!("expected completed I/O"),
        }
    }
    #[test]
    fn fifo_open_waits_on_original_endpoint_and_cancellation_releases_hidden_fd() {
        for number in [56, 437] {
            let mut v = Vfs::default();
            v.mknod_at(-100, b"/rendezvous", 0o10666, 0).unwrap();
            let d = DirectSyscalls::new(v.direct_descriptors())
                .with_resources(v.descriptor_factory())
                .with_paths(v.path_queries());
            let t: Arc<dyn IoWake> = Arc::new(Target);
            let mut m = memory();
            m.write(0x1100, b"/rendezvous\0").unwrap();
            m.write(0x1800, &[0; 24]).unwrap();
            let args = if number == 56 {
                [(-100i64) as u64, 0x1100, 0, 0, 0, 0]
            } else {
                [(-100i64) as u64, 0x1100, 0x1800, 24, 0, 0]
            };
            let wait = pending(
                d.start_file_call(number, args, &mut m, 1, &Arc::downgrade(&t))
                    .unwrap(),
            );
            assert!(!wait.signal.ready());
            assert!(matches!(v.shared_files().lookup(3), Some(Err(Errno(9)))));
            let writer = v
                .open_at(-100, b"/rendezvous", 1 | trames_vfs::O_NONBLOCK, 0)
                .unwrap();
            v.write(writer, b"ready").unwrap();
            v.close(writer).unwrap();
            assert!(wait.signal.ready());
            let reader = complete(d.resume(wait, &mut m)).unwrap() as u32;
            assert_eq!(v.read(reader, 5).unwrap(), b"ready");
            assert_eq!(v.read(reader, 1).unwrap(), b"");
            v.close(reader).unwrap();
            let wait = pending(
                d.start_file_call(number, args, &mut m, 1, &Arc::downgrade(&t))
                    .unwrap(),
            );
            v.close_range(reader, reader, 0).unwrap();
            let replacement = v.open_at(-100, b"/replacement", 0x42, 0o600).unwrap();
            assert_eq!(replacement, reader);
            drop(wait);
            assert_eq!(v.write(replacement, b"still open").unwrap(), 10);
        }
    }
    #[test]
    fn pipe_backpressure_rechecks_pipe_buf_and_broken_pipe_keeps_signal_path() {
        let mut vfs = Vfs::default();
        let [read, write] = vfs.pipe(0).unwrap();
        let direct = DirectSyscalls::new(vfs.direct_descriptors());
        let target: Arc<dyn IoWake> = Arc::new(Target);
        let mut m = memory();
        let bytes = [42; 4096];
        while vfs.write(write, &bytes).is_ok() {}
        m.write(0x1000, &bytes).unwrap();
        let wait = pending(
            direct
                .start(
                    64,
                    [write as u64, 0x1000, 4096, 0, 0, 0],
                    &mut m,
                    1,
                    &Arc::downgrade(&target),
                    None,
                )
                .unwrap(),
        );
        assert_eq!(vfs.read(read, 1).unwrap(), [42]);
        assert!(wait.signal.ready());
        let wait = pending(direct.resume(wait, &mut m));
        assert!(!wait.signal.ready());
        assert_eq!(vfs.read(read, 4095).unwrap(), [42; 4095]);
        assert!(wait.signal.ready());
        assert_eq!(complete(direct.resume(wait, &mut m)), Ok(4096));
        let wait = pending(
            direct
                .start(
                    64,
                    [write as u64, 0x1000, 4096, 0, 0, 0],
                    &mut m,
                    1,
                    &Arc::downgrade(&target),
                    None,
                )
                .unwrap(),
        );
        vfs.close(read).unwrap();
        assert!(wait.signal.ready());
        assert!(matches!(
            direct.resume(wait, &mut m),
            IoAttempt::Complete(Err(Errno(32)))
        ));
        assert_eq!(direct.completed(), 2);
    }
    #[test]
    fn blocked_eventfd_writer_and_pipe_eof_resume_without_replaying_completed_transfers() {
        let mut vfs = Vfs::default();
        let event = vfs.eventfd(0, 0).unwrap();
        vfs.write(event, &(u64::MAX - 1).to_le_bytes()).unwrap();
        let [read, write] = vfs.pipe(0).unwrap();
        let direct = DirectSyscalls::new(vfs.direct_descriptors());
        let target: Arc<dyn IoWake> = Arc::new(Target);
        let mut m = memory();
        m.write_array(0x1000, 1u64.to_le_bytes()).unwrap();
        let wait = pending(
            direct
                .start(
                    64,
                    [event as u64, 0x1000, 8, 0, 0, 0],
                    &mut m,
                    1,
                    &Arc::downgrade(&target),
                    None,
                )
                .unwrap(),
        );
        assert!(!wait.signal.ready());
        assert_eq!(vfs.read(event, 8).unwrap(), (u64::MAX - 1).to_le_bytes());
        assert!(wait.signal.ready());
        assert_eq!(complete(direct.resume(wait, &mut m)), Ok(8));
        assert_eq!(vfs.read(event, 8).unwrap(), 1u64.to_le_bytes());
        let wait = pending(
            direct
                .start(
                    63,
                    [read as u64, 0x1000, 8, 0, 0, 0],
                    &mut m,
                    1,
                    &Arc::downgrade(&target),
                    None,
                )
                .unwrap(),
        );
        vfs.close(write).unwrap();
        assert!(wait.signal.ready());
        assert_eq!(complete(direct.resume(wait, &mut m)), Ok(0));
        assert_eq!(direct.completed(), 2);
    }
    #[test]
    fn epoll_deadline_preflight_event_layout_and_mask_validation() {
        let mut vfs = Vfs::default();
        let event = vfs.eventfd(0, 0).unwrap();
        let ep = vfs.epoll_create(0).unwrap();
        vfs.epoll_ctl(ep, 1, event, 0x40000001, 0x123456789abcdef0)
            .unwrap();
        let direct = DirectSyscalls::new(vfs.direct_descriptors());
        let target: Arc<dyn IoWake> = Arc::new(Target);
        let mut m = memory();
        let args = [ep as u64, 0x1100, 1, 1000, 0, 0];
        let wait = pending(
            direct
                .start(22, args, &mut m, 1, &Arc::downgrade(&target), None)
                .unwrap(),
        );
        let deadline = wait.deadline.unwrap();
        let wait = pending(direct.resume(wait, &mut m));
        assert_eq!(wait.deadline, Some(deadline));
        vfs.write(event, &1u64.to_le_bytes()).unwrap();
        assert!(wait.signal.ready());
        // Failed output validation must not consume ONESHOT.
        let bad = wait;
        // Invalidate the actual accepted destination, rather than rewriting
        // checkpoint metadata (which must no longer retarget the syscall).
        m.protect(0x1000, PAGE_SIZE, Permissions::R).unwrap();
        assert_eq!(complete(direct.resume(bad, &mut m)), Err(Errno(14)));
        m.protect(0x1000, PAGE_SIZE, Permissions::RW).unwrap();
        assert_eq!(
            complete(
                direct
                    .start(22, args, &mut m, 1, &Arc::downgrade(&target), None)
                    .unwrap()
            ),
            Ok(1)
        );
        assert_eq!(
            m.read_array::<16>(0x1100).unwrap(),
            [1, 0, 0, 0, 0, 0, 0, 0, 0xf0, 0xde, 0xbc, 0x9a, 0x78, 0x56, 0x34, 0x12]
        );
        let mut args = args;
        args[3] = 0;
        assert_eq!(
            complete(
                direct
                    .start(22, args, &mut m, 1, &Arc::downgrade(&target), None)
                    .unwrap()
            ),
            Ok(0)
        );
        args[4] = 0x1000;
        assert_eq!(
            complete(
                direct
                    .start(22, args, &mut m, 1, &Arc::downgrade(&target), None)
                    .unwrap()
            ),
            Err(Errno(22))
        );
        args[4] = 0;
        m.write_array(0x1000, 0u64.to_le_bytes()).unwrap();
        m.write_array(0x1008, 1_000_000_000u64.to_le_bytes())
            .unwrap();
        args[3] = 0x1000;
        assert_eq!(
            complete(
                direct
                    .start(441, args, &mut m, 1, &Arc::downgrade(&target), None)
                    .unwrap()
            ),
            Err(Errno(22))
        );
        m.write_array(0x1008, 0u64.to_le_bytes()).unwrap();
        assert_eq!(
            complete(
                direct
                    .start(441, args, &mut m, 1, &Arc::downgrade(&target), None)
                    .unwrap()
            ),
            Ok(0)
        );
    }
    #[test]
    fn blocking_waits_and_sigpipe_complete_without_replaying_io() {
        let mut vfs = Vfs::default();
        let [read, write] = vfs.pipe(0).unwrap();
        let direct = DirectSyscalls::new(vfs.direct_descriptors());
        let mut m = memory();
        assert_eq!(
            direct.invoke(63, [read as u64, 0x1000, 8, 0, 0, 0], &mut m),
            None
        );
        assert_eq!(direct.completed(), 0);
        m.write(0x1000, b"hello").unwrap();
        assert_eq!(
            direct.invoke(64, [write as u64, 0x1000, 5, 0, 0, 0], &mut m),
            Some(Ok(5))
        );
        assert_eq!(vfs.read(read, 8).unwrap(), b"hello");
        vfs.close(read).unwrap();
        assert_eq!(
            direct.invoke(64, [write as u64, 0x1000, 5, 0, 0, 0], &mut m),
            Some(Err(Errno(32)))
        );
        assert_eq!(direct.completed(), 2);
        vfs.set_status_flags(write, O_NONBLOCK).unwrap();
    }
    #[test]
    fn scalar_and_vector_preflight_does_not_consume_eventfd_or_pipe_bytes() {
        let mut vfs = Vfs::default();
        let event = vfs.eventfd(7, O_NONBLOCK).unwrap();
        let [read, write] = vfs.pipe(O_NONBLOCK).unwrap();
        let direct = DirectSyscalls::new(vfs.direct_descriptors());
        let mut m = memory();
        assert_eq!(
            direct.invoke(63, [event as u64, 0x1ffc, 8, 0, 0, 0], &mut m),
            Some(Err(Errno(14)))
        );
        assert_eq!(vfs.read(event, 8).unwrap(), 7u64.to_le_bytes());
        // Two readv destinations: the first is valid but the second is not.
        for (address, value) in [(0x1000, 0x1100), (0x1008, 4), (0x1010, 0x2000), (0x1018, 4)] {
            m.write_array(address, (value as u64).to_le_bytes())
                .unwrap();
        }
        vfs.write(write, b"abcdefgh").unwrap();
        assert_eq!(
            direct.invoke(65, [read as u64, 0x1000, 2, 0, 0, 0], &mut m),
            Some(Err(Errno(14)))
        );
        assert_eq!(vfs.read(read, 8).unwrap(), b"abcdefgh");
        assert_eq!(
            direct.invoke(66, [write as u64, 0x1000, 2, 0, 0, 0], &mut m),
            Some(Err(Errno(14)))
        );
        assert_eq!(vfs.read(read, 8), Err(Errno(11)));
        assert_eq!(
            direct.invoke(63, [read as u64, 0x1100, 8, 0, 0, 0], &mut m),
            Some(Err(Errno(11)))
        );
    }
    #[test]
    fn inotify_read_vectors_queries_and_waits_use_the_shared_queue_without_replay() {
        let mut vfs = Vfs::default();
        let fd = vfs.inotify_init(0).unwrap();
        let wd = vfs.inotify_add(fd, b"/", 0x100).unwrap();
        let direct = DirectSyscalls::new(vfs.direct_descriptors());
        let target: Arc<dyn IoWake> = Arc::new(Target);
        let mut m = memory();
        let wait = pending(
            direct
                .start(
                    63,
                    [fd as u64, 0x1100, 32, 0, 0, 0],
                    &mut m,
                    1,
                    &Arc::downgrade(&target),
                    None,
                )
                .unwrap(),
        );
        vfs.mkdir_at(-100, b"/a", 0o700).unwrap();
        assert!(wait.signal.ready());
        assert_eq!(complete(direct.resume(wait, &mut m)), Ok(32));
        assert_eq!(
            u32::from_le_bytes(m.read_array::<4>(0x1100).unwrap()) as i32,
            wd
        );
        assert_eq!(
            u32::from_le_bytes(m.read_array::<4>(0x1104).unwrap()),
            0x40000100
        );
        assert_eq!(vfs.inotify_available(fd).unwrap(), Some(0));
        vfs.mkdir_at(-100, b"/b", 0o700).unwrap();
        assert_eq!(
            direct.invoke(63, [fd as u64, 0x1ff0, 32, 0, 0, 0], &mut m),
            Some(Err(Errno(14)))
        );
        assert_eq!(
            direct.invoke(63, [fd as u64, 0x1100, 31, 0, 0, 0], &mut m),
            Some(Err(Errno(22)))
        );
        assert_eq!(
            direct.invoke(29, [fd as u64, 0x541b, 0x1200, 0, 0, 0], &mut m),
            Some(Ok(0))
        );
        assert_eq!(u32::from_le_bytes(m.read_array::<4>(0x1200).unwrap()), 32);
        for (address, value) in [
            (0x1000, 0x1100u64),
            (0x1008, 7),
            (0x1010, 0x1107),
            (0x1018, 25),
        ] {
            m.write_array(address, value.to_le_bytes()).unwrap();
        }
        assert_eq!(
            direct.invoke(65, [fd as u64, 0x1000, 2, 0, 0, 0], &mut m),
            Some(Err(Errno(22)))
        );
        assert_eq!(vfs.inotify_available(fd).unwrap(), Some(32));
        vfs.mkdir_at(-100, b"/c", 0o700).unwrap();
        m.write_array(0x1008, 32u64.to_le_bytes()).unwrap();
        m.write_array(0x1010, 0x1180u64.to_le_bytes()).unwrap();
        m.write_array(0x1018, 8u64.to_le_bytes()).unwrap();
        assert_eq!(
            direct.invoke(65, [fd as u64, 0x1000, 2, 0, 0, 0], &mut m),
            Some(Ok(32))
        );
        assert_eq!(m.read_array::<2>(0x1110).unwrap(), *b"b\0");
        assert_eq!(vfs.inotify_available(fd).unwrap(), Some(32));
        assert_eq!(
            direct.invoke(63, [fd as u64, 0x1100, 32, 0, 0, 0], &mut m),
            Some(Ok(32))
        );
        assert_eq!(m.read_array::<2>(0x1110).unwrap(), *b"c\0");
        assert_eq!(vfs.inotify_available(fd).unwrap(), Some(0));
        assert_eq!(
            direct.invoke(64, [fd as u64, 0x1100, 1, 0, 0, 0], &mut m),
            Some(Err(Errno(9)))
        );
        assert_eq!(
            direct.invoke(28, [fd as u64, wd as u64, 0, 0, 0, 0], &mut m),
            Some(Ok(0))
        );
        assert_eq!(
            direct.invoke(28, [fd as u64, wd as u64, 0, 0, 0, 0], &mut m),
            Some(Err(Errno(22)))
        );
        assert_eq!(direct.fd_control_completed(), 2);
        assert_eq!(
            direct.invoke(63, [fd as u64, 0x1100, 16, 0, 0, 0], &mut m),
            Some(Ok(16))
        );
        assert_eq!(
            u32::from_le_bytes(m.read_array::<4>(0x1104).unwrap()),
            0x8000
        );
        assert_eq!(vfs.inotify_remove(fd, wd), Err(Errno(22)));
        let replacement = vfs.inotify_add(fd, b"/", 0x100).unwrap();
        assert_ne!(replacement, wd);
    }
    #[test]
    fn vector_eventfd_obeys_record_sizes_and_commits_partial_progress_once() {
        let mut vfs = Vfs::default();
        let fd = vfs.eventfd(0, O_NONBLOCK).unwrap();
        let direct = DirectSyscalls::new(vfs.direct_descriptors());
        let mut m = memory();
        for (address, value) in [(0x1000, 0x1100), (0x1008, 3), (0x1010, 0x1103), (0x1018, 5)] {
            m.write_array(address, (value as u64).to_le_bytes())
                .unwrap();
        }
        m.write_array(0x1100, 42u64.to_le_bytes()).unwrap();
        assert_eq!(
            direct.invoke(66, [fd as u64, 0x1000, 2, 0, 0, 0], &mut m),
            Some(Err(Errno(22)))
        );
        assert_eq!(vfs.read(fd, 8), Err(Errno(11)));
        m.write_array(0x1008, 8u64.to_le_bytes()).unwrap();
        m.write_array(0x1010, 0x1108u64.to_le_bytes()).unwrap();
        m.write_array(0x1018, 8u64.to_le_bytes()).unwrap();
        m.write_array(0x1108, 1u64.to_le_bytes()).unwrap();
        assert_eq!(
            direct.invoke(66, [fd as u64, 0x1000, 2, 0, 0, 0], &mut m),
            Some(Ok(16))
        );
        m.write_array(0x1100, 0u64.to_le_bytes()).unwrap();
        assert_eq!(
            direct.invoke(65, [fd as u64, 0x1000, 2, 0, 0, 0], &mut m),
            Some(Ok(8))
        );
        assert_eq!(m.read_u64(0x1100).unwrap(), 43);
        assert_eq!(m.read_u64(0x1108).unwrap(), 1);
        assert_eq!(
            direct.invoke(64, [fd as u64, 0x1100, 7, 0, 0, 0], &mut m),
            Some(Err(Errno(22)))
        );
        assert_eq!(vfs.read(fd, 8), Err(Errno(11)));
    }
    #[test]
    fn zero_device_reads_snapshot_iovecs_and_report_only_written_bytes() {
        let mut v = Vfs::default();
        v.set_runtime_info(1, trames_vfs::RuntimeInfo::default());
        for path in [b"/dev/zero", b"/dev/full"] {
            let fd = v.open_at(-100, path, 0, 0).unwrap() as u64;
            let d = DirectSyscalls::new(v.direct_descriptors());
            let mut m = memory();
            for number in [63, 67] {
                m.write(0x1ffe, &[5; 2]).unwrap();
                assert_eq!(
                    d.invoke(number, [fd, 0x1ffe, 4, 12, 0, 0], &mut m),
                    Some(Ok(2))
                );
                assert_eq!(m.read_array::<2>(0x1ffe).unwrap(), [0; 2]);
            }
            for number in [65, 69] {
                // First segment overwrites the second descriptor. Its snapshotted
                // destination straddles an unmapped page.
                for (at, val) in [
                    (0x1000, 0x1010u64),
                    (0x1008, 16),
                    (0x1010, 0x1ffe),
                    (0x1018, 4),
                ] {
                    m.write_array(at, val.to_le_bytes()).unwrap();
                }
                m.write(0x1ffe, &[5; 2]).unwrap();
                assert_eq!(
                    d.invoke(number, [fd, 0x1000, 2, 12, 0, 0], &mut m),
                    Some(Ok(18))
                );
                assert_eq!(m.read_array::<2>(0x1ffe).unwrap(), [0; 2]);
            }
        }
    }
    #[test]
    fn device_scalar_vector_and_positioned_abi_preserves_faults_access_and_original_ofd() {
        for (path, full, zeros) in [
            (b"/dev/null".as_slice(), false, false),
            (b"/dev/zero", false, true),
            (b"/dev/full", true, true),
        ] {
            for flags in [0, 1, 2, trames_vfs::O_PATH] {
                let mut v = Vfs::default();
                v.set_runtime_info(1, trames_vfs::RuntimeInfo::default());
                let fd = v.open_at(-100, path, flags, 0).unwrap();
                let d = DirectSyscalls::new(v.direct_descriptors());
                let mut m = memory();
                for (at, value) in [
                    (0x1000, 0x1100u64),
                    (0x1008, 1),
                    (0x1010, 0x1101),
                    (0x1018, 3),
                ] {
                    m.write_array(at, value.to_le_bytes()).unwrap();
                }
                for number in 63..=70 {
                    m.write(0x1100, b"data").unwrap();
                    let vector = matches!(number, 65 | 66 | 69 | 70);
                    let writing = matches!(number, 64 | 66 | 68 | 70);
                    let args = [
                        fd as u64,
                        if vector { 0x1000 } else { 0x1100 },
                        if vector { 2 } else { 4 },
                        23,
                        0,
                        0,
                    ];
                    let expected = if flags & trames_vfs::O_PATH != 0
                        || writing && flags == 0
                        || !writing && flags == 1
                    {
                        Err(Errno(9))
                    } else if writing && full {
                        Err(Errno(28))
                    } else {
                        Ok(if writing || zeros { 4 } else { 0 })
                    };
                    assert_eq!(
                        d.invoke(number, args, &mut m),
                        Some(expected),
                        "{path:?} flags={flags} number={number}"
                    );
                    if !writing && flags != 1 && flags & trames_vfs::O_PATH == 0 {
                        assert_eq!(
                            m.read_array::<4>(0x1100).unwrap(),
                            if zeros { [0; 4] } else { *b"data" }
                        );
                    }
                }
                if flags == 2 {
                    let bad = [fd as u64, 0x9000, 4, u64::MAX, 0, 0];
                    assert_eq!(d.invoke(67, bad, &mut m), Some(Err(Errno(14))));
                    m.write_array(0x1000, 0x9000u64.to_le_bytes()).unwrap();
                    assert_eq!(
                        d.invoke(69, [fd as u64, 0x1000, 2, 0, 0, 0], &mut m),
                        Some(Err(Errno(14)))
                    );
                    assert_eq!(
                        d.invoke(69, [fd as u64, 0x1000, 2, u64::MAX, 0, 0], &mut m),
                        Some(Err(Errno(22)))
                    );
                    m.write_array(0x1000, 0x1100u64.to_le_bytes()).unwrap();
                    let args = [fd as u64, 0x1000, 2, 0, 0, 0];
                    let file = d.retain_byte(69, args).unwrap().unwrap();
                    v.close(fd).unwrap();
                    assert_eq!(v.eventfd(91, 0).unwrap(), fd);
                    let target: Arc<dyn IoWake> = Arc::new(Target);
                    assert!(
                        matches!(d.start_retained_byte(file,69,args,&mut m,1,&Arc::downgrade(&target)),IoAttempt::Complete(Ok(n)) if n==if zeros{4}else{0})
                    );
                    assert_eq!(v.read(fd, 8).unwrap(), 91u64.to_le_bytes());
                }
            }
        }
    }
