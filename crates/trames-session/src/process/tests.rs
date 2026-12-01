// SPDX-License-Identifier: GPL-3.0-or-later

    use trames_cpu::Cpu;
    type Process = crate::process::Process<Cpu>;
    type Kernel = crate::process::Kernel<Cpu>;

    use super::*;
    use trames_memory::{Permissions, PAGE_SIZE};
    #[test]
    fn mount_through_a_fresh_proc_fd_refreshes_descriptor_identity() {
        let mut k = kernel();
        let mut p = process();
        let mut io = trames_linux::CapturedOutput::default();
        p.linux
            .vfs
            .mkdir_at(trames_vfs::AT_FDCWD, b"/target", 0o755)
            .unwrap();
        let fd = p
            .linux
            .vfs
            .open_at(
                trames_vfs::AT_FDCWD,
                b"/target",
                trames_vfs::O_PATH | trames_vfs::O_DIRECTORY,
                0,
            )
            .unwrap();
        let path = format!("/proc/self/fd/{fd}\0");
        p.memory.write(0x1000, path.as_bytes()).unwrap();
        p.memory.write(0x1100, b"tmpfs\0").unwrap();
        k.call(1, &mut p, 40, [0x1100, 0x1000, 0x1100, 6, 0, 0], &mut io);
        assert_eq!(p.cpu.x(0), 0);
        let file = p
            .linux
            .vfs
            .open_at(trames_vfs::AT_FDCWD, b"/target/new", 0x42, 0o600)
            .unwrap();
        p.linux.vfs.write(file, b"mounted").unwrap();
        p.linux.vfs.close(file).unwrap();
        p.linux.vfs.umount(b"/target", 0).unwrap();
        assert_eq!(
            p.linux.vfs.stat_at(trames_vfs::AT_FDCWD, b"/target/new"),
            Err(Errno(2))
        );
    }
    #[test]
    fn shared_resources_are_visible_without_propagation_and_private_domains_remain_separate() {
        let mut k = kernel();
        let mut p = process();
        p.linux.vfs.mkdir_at(AT_FDCWD, b"/dir", 0o700).unwrap();
        let fd = p
            .linux
            .vfs
            .open_at(AT_FDCWD, b"/file", 0x42, 0o600)
            .unwrap();
        let memory = p.memory.share();
        k.processes.insert(2, p.fork_with_memory(memory));
        let mut independent = p.fork();
        independent.vm_id = 9;
        k.processes.insert(3, independent);
        let mut io = trames_linux::CapturedOutput::default();

        k.call(1, &mut p, 25, [fd as u64, 2, 1, 0, 0, 0], &mut io);
        assert_eq!(
            k.processes
                .read(&2)
                .linux
                .vfs
                .fd_flags_snapshot()
                .get(fd)
                .unwrap()
                & 0x80000,
            0x80000
        );
        assert_eq!(
            k.processes
                .read(&3)
                .linux
                .vfs
                .fd_flags_snapshot()
                .get(fd)
                .unwrap()
                & 0x80000,
            0
        );
        p.memory.write(0x1000, b"/dir\0").unwrap();
        k.call(1, &mut p, 49, [0x1000, 0, 0, 0, 0, 0], &mut io);
        assert_eq!(k.processes.read(&2).linux.vfs.cwd().unwrap(), b"/dir");
        assert_eq!(k.processes.read(&3).linux.vfs.cwd().unwrap(), b"/");
        k.call(1, &mut p, 166, [0o077, 0, 0, 0, 0, 0], &mut io);
        assert_eq!(k.processes.read(&2).linux.vfs.umask(), 0o077);
        assert_eq!(k.processes.read(&3).linux.vfs.umask(), 0o022);
        k.call(1, &mut p, 214, [0xb000, 0, 0, 0, 0, 0], &mut io);
        assert_eq!(
            k.processes.read(&2).linux.heap_context(),
            p.linux.heap_context()
        );
        assert_ne!(
            k.processes.read(&3).linux.heap_context(),
            p.linux.heap_context()
        );
        k.call(1, &mut p, 57, [fd as u64, 0, 0, 0, 0, 0], &mut io);
        assert_eq!(k.processes.read(&2).linux.vfs.fd_kind(fd), Err(Errno(9)));
        assert!(k.processes.read(&3).linux.vfs.fd_kind(fd).is_ok());
    }

    #[test]
    fn reset_hand_is_published_before_another_shared_thread_can_deliver_it() {
        let mut k = kernel();
        let mut p = process();
        k.processes.insert(
            2,
            p.fork_state(p.memory.clone(), false, false, true, Default::default()),
        );
        let mut io = trames_linux::CapturedOutput::default();
        for (offset, value) in [(0, 0x4000u64), (8, 0x80000000), (16, 0), (24, 0)] {
            write_u64(&mut p.memory, 0x2000 + offset, value).unwrap();
        }
        k.call(1, &mut p, 134, [10, 0x2000, 0, 8, 0, 0], &mut io);
        assert_eq!(k.processes.read(&2).signals.actions.get(10).handler, 0x4000);
        Kernel::queue_one(1, &mut p, 10, 0);
        assert_eq!(k.deliver(1, &mut p), Ok(true));
        assert_eq!(p.cpu.pc, 0x4000);
        assert_eq!(k.processes.read(&2).signals.actions.get(10).handler, 0);
    }

    #[test]
    fn host_root_signal_uses_guest_pending_delivery_without_signalling_other_jobs() {
        struct Control(Option<u32>);
        impl GuestOutput for Control {
            fn source_console(&mut self) -> std::sync::Arc<dyn trames_vfs::ConsoleIo> {
                std::sync::Arc::new(trames_vfs::CapturedConsole::default())
            }

            fn root_signal(&mut self) -> Option<u32> {
                self.0.take()
            }
            fn poll_host(
                &mut self,
                _: &trames_vfs::Vfs,
            ) -> std::io::Result<trames_linux::HostState> {
                Ok(trames_linux::HostState::Running)
            }
            fn write(&mut self, _: OutputFd, b: &[u8]) -> std::io::Result<usize> {
                Ok(b.len())
            }
        }
        for live in [false, true] {
            let mut k = kernel();
            let mut root = process();
            root.signals.set_mask(1 << 36);
            k.processes
                .insert(2, root.fork_with_memory(root.memory.clone()));
            k.processes.insert(1, root);
            k.publish_io_tasks(None);
            if live {
                assert!(!k
                    .cohort_control(&[(1, 0), (2, 1)], &mut Control(Some(37)))
                    .unwrap());
            } else {
                k.host_poll(&mut Control(Some(37))).unwrap();
            }
            assert_eq!(
                k.processes.read(&1).next_signal(u64::MAX).map(|s| s.0),
                Some(37)
            );
            assert!(k.processes.read(&2).next_signal(u64::MAX).is_none());
            if live {
                assert!(!k
                    .cohort_control(&[(1, 0), (2, 1)], &mut Control(Some(65)))
                    .unwrap());
            } else {
                k.host_poll(&mut Control(Some(65))).unwrap();
            }
        }
    }

    #[test]
    fn host_spawn_loads_literal_argv_and_reports_group_completion() {
        use std::sync::atomic::Ordering;
        let mut k = kernel();
        let mut root = process();
        let mut image = vec![0u8; 140];
        image[..7].copy_from_slice(b"\x7fELF\x02\x01\x01");
        for (at, value) in [(16, 2u16), (18, 183), (52, 64), (54, 56), (56, 1)] {
            image[at..at + 2].copy_from_slice(&value.to_le_bytes());
        }
        for (at, value) in [(20, 1u32), (64, 1), (68, 5)] {
            image[at..at + 4].copy_from_slice(&value.to_le_bytes());
        }
        for (at, value) in [
            (24, 0x400080u64),
            (32, 64),
            (80, 0x400000),
            (96, 140),
            (104, 140),
            (112, 4096),
        ] {
            image[at..at + 8].copy_from_slice(&value.to_le_bytes());
        }
        for (at, value) in [(128, 0xd2800540u32), (132, 0xd2800ba8), (136, 0xd4000001)] {
            image[at..at + 4].copy_from_slice(&value.to_le_bytes());
        }
        root.linux
            .vfs
            .import_executable(b"/program", image)
            .unwrap();
        let vfs = root.linux.vfs.clone();
        let process = Arc::new(trames_linux::HostProcess::default());
        let status = process.status_cell();
        k.processes.insert(1, root);
        let id = k
            .spawn_host(trames_linux::HostSpawn {
                argv: vec![b"program".to_vec(), b"a b;$(literal)".to_vec()],
                environment: vec![b"PATH=/".to_vec(), b"X=literal value".to_vec()],
                vfs,
                process,
            })
            .unwrap();
        let mut child = k.processes.remove(&id).unwrap();
        child.limits.set(7, (8, 16));
        child.limits.set(1, (3, u64::MAX));
        assert_eq!(child.linux.vfs.descriptor_limit(), 8);
        assert_eq!(child.linux.vfs.file_size_limit_handle().get(), 3);
        assert_eq!(child.cpu.pc, 0x400080);
        assert_eq!(child.group(), id);
        assert_eq!(child.session(), id);
        assert!(child
            .linux
            .environment
            .iter()
            .any(|s| s == b"X=literal value"));
        assert_eq!(status.load(Ordering::Relaxed), trames_linux::HOST_RUNNING);
        k.syscall(
            id,
            &mut child,
            220,
            [0x10f00, 0, 0, 0, 0, 0],
            &mut trames_linux::CapturedOutput::default(),
        )
        .unwrap();
        k.exit_one(id, &mut child, 42 << 8);
        assert_eq!(status.load(Ordering::Relaxed), trames_linux::HOST_RUNNING);
        k.processes.insert(id, child);
        let mut thread = k.processes.remove(&(id + 1)).unwrap();
        k.exit_one(id + 1, &mut thread, 0);
        assert_eq!(status.load(Ordering::Relaxed), 0);
        assert!(k.processes.contains_key(&1));
    }
    #[test]
    fn host_command_signal_is_scoped_to_its_process_group() {
        struct Control;
        impl GuestOutput for Control {
            fn source_console(&mut self) -> std::sync::Arc<dyn trames_vfs::ConsoleIo> {
                std::sync::Arc::new(trames_vfs::CapturedConsole::default())
            }

            fn host_signal(&mut self) -> Option<(u32, u32)> {
                None
            }
            fn write(&mut self, _: OutputFd, b: &[u8]) -> std::io::Result<usize> {
                Ok(b.len())
            }
        }
        struct Signal(bool);
        impl GuestOutput for Signal {
            fn source_console(&mut self) -> std::sync::Arc<dyn trames_vfs::ConsoleIo> {
                std::sync::Arc::new(trames_vfs::CapturedConsole::default())
            }

            fn host_signal(&mut self) -> Option<(u32, u32)> {
                if std::mem::take(&mut self.0) {
                    Some((2, 2))
                } else {
                    None
                }
            }
            fn write(&mut self, _: OutputFd, b: &[u8]) -> std::io::Result<usize> {
                Ok(b.len())
            }
        }
        let mut k = kernel();
        let root = process();
        let mut child = root.fork();
        child.set_group(2);
        child.tgid = 2;
        k.processes.insert(1, root);
        k.processes.insert(2, child);
        k.host_poll(&mut Signal(true)).unwrap();
        assert_eq!(
            k.processes.read(&2).next_signal(u64::MAX).map(|s| s.0),
            Some(2)
        );
        assert!(k.processes.read(&1).next_signal(u64::MAX).is_none());
        k.host_poll(&mut Control).unwrap();
    }
    #[test]
    fn solo_cpu_with_unrelated_blocked_io_keeps_serial_mmu_but_connected_peer_can_handoff() {
        let mut k = kernel();
        let cpu = process();
        let mut idle = process();
        idle.vm_id = cpu.vm_id + 1;
        let [read, _] = idle.linux.vfs.pipe(0).unwrap();
        idle.state = State::Blocked(63, [read as u64, 0x1000, 1, 0, 0, 0]);
        assert!(idle.worker_io_candidate(1));
        k.processes.insert(1, cpu);
        k.processes.insert(2, idle);
        assert!(!k.parallel_candidate(false));

        // A pipe crossing VM boundaries still admits single-slot producer /
        // consumer handoff. This must not be replaced with "two ready only".
        let mut sender = process();
        let [read, write] = sender.linux.vfs.pipe(0).unwrap();
        let mut receiver = sender.fork();
        receiver.vm_id += 1;
        sender.linux.vfs.close(read).unwrap();
        receiver.linux.vfs.close(write).unwrap();
        receiver.state = State::Blocked(63, [read as u64, 0x1000, 1, 0, 0, 0]);
        k.processes.insert(1, sender);
        k.processes.insert(2, receiver);
        assert!(k.parallel_candidate(false));
        k.processes.get_mut(&2).unwrap().linux.trace = true;
        assert!(
            k.parallel_candidate(false),
            "logging cannot exclude the connected receiver"
        );
        k.processes.get_mut(&2).unwrap().state = State::Ready;
        assert!(k.parallel_candidate(false));
    }
    #[test]
    fn legacy_log_waiter_needs_a_real_writer_to_divert_solo_cpu() {
        let mut k = kernel();
        let mut cpu = process();
        cpu.linux.vfs.set_runtime_info(1, Default::default());
        let mut waiter = cpu.fork();
        waiter.vm_id += 1;
        waiter.state = State::Blocked(116, [2, 0x1000, 128, 0, 0, 0]);
        assert!(waiter.worker_io_candidate(2));
        k.processes.insert(1, cpu);
        k.processes.insert(2, waiter);
        assert!(!k.parallel_candidate(false));
        let fd = k
            .processes
            .get_mut(&1)
            .unwrap()
            .linux
            .vfs
            .open_at(-100, b"/dev/kmsg", 1, 0)
            .unwrap();
        assert!(k.parallel_candidate(false));
        k.processes
            .get_mut(&1)
            .unwrap()
            .linux
            .vfs
            .close(fd)
            .unwrap();
        assert!(!k.parallel_candidate(false));
    }
    #[test]
    fn solo_cpu_can_adopt_its_vm_futex_waiter_but_not_an_unrelated_vm() {
        let mut k = kernel();
        let cpu = process();
        let mut waiter = cpu.fork();
        let wait = k
            .futexes
            .wait((0, cpu.vm_id, 0x1000), 2, u32::MAX, || Ok::<_, Errno>(()))
            .unwrap();
        waiter.state = State::Futex {
            wait,
            deadline: None,
        };
        k.processes.insert(1, cpu);
        k.processes.insert(2, waiter);
        assert!(k.parallel_candidate(false));
        k.processes.get_mut(&2).unwrap().vm_id += 1;
        assert!(!k.parallel_candidate(false));
        k.processes.get_mut(&1).unwrap().state = State::Blocked(260, [0; 6]);
        assert!(!k.parallel_candidate(false));
    }
    #[test]
    fn solo_cpu_adopts_inherited_tcp_waiter_but_not_unrelated_socket_waiter() {
        use std::net::{Ipv4Addr, TcpListener};
        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
        let mut k = kernel();
        let mut cpu = process();
        cpu.linux
            .vfs
            .configure_network(trames_vfs::NetworkMode::Loopback)
            .unwrap();
        let fd = cpu.linux.vfs.socket(2, 1, 0).unwrap();
        let socket = cpu.linux.vfs.socket_fd(fd).unwrap();
        assert!(matches!(
            socket.connect(listener.local_addr().unwrap()),
            Ok(()) | Err(trames_net::NetError(115))
        ));
        let _peer = listener.accept().unwrap().0;
        assert_eq!(socket.connect_complete(), Ok(true));
        let mut waiter = cpu.fork();
        waiter.vm_id += 1;
        waiter.state = State::Blocked(63, [fd as u64, 0x1000, 1, 0, 0, 0]);
        k.processes.insert(1, cpu);
        k.processes.insert(2, waiter);
        assert!(k.parallel_candidate(false));
        // Shared socket identity, rather than a guest FD number or namespace,
        // must decide the single-active-task exception.
        k.processes.insert(1, process());
        assert!(!k.parallel_candidate(false));
    }
    #[test]
    fn flock_wait_survives_owner_handoff_close_reuse_and_cleans_up_on_completion() {
        let mut k = kernel();
        let mut p = process();
        let a = p.linux.vfs.open_at(-100, b"/lock", 0x42, 0o600).unwrap();
        let b = p.linux.vfs.open_at(-100, b"/lock", 2, 0).unwrap();
        p.linux.vfs.flock(b, 6).unwrap();
        let (request, file) = p.linux.vfs.retain_flock(a, 2).unwrap();
        let call = crate::run_queue::IoCall {
            binder: None,
            aio: None,
            message: None,
            file: None,
            file_checkpoint: None,
            uring: None,
            number: 32,
            args: [a as u64, 2, 0, 0, 0, 0],
            deadline: None,
            flock: Some(request),
            record: None,
            retained_socket: None,
            retained_byte: None,
            tcp_liveness: None,
            retained_poll: None,
        };
        drop(file);
        p.retain_worker_flock(Some(&call)); // Joined before close/dup.
        p.linux.vfs.close(a).unwrap();
        assert_eq!(p.linux.vfs.open_at(-100, b"/new", 0x42, 0o600).unwrap(), a);
        p.linux.vfs.flock(a, 6).unwrap();
        p.retain_worker_flock(Some(&call)); // Next join must not switch to /new.
        p.state = State::Blocked(32, call.args);
        assert!(p.worker_io_candidate(1));
        let mut io = trames_linux::CapturedOutput::default();
        assert_eq!(k.syscall(1, &mut p, 32, call.args, &mut io), Ok(None));
        p.linux.vfs.flock(b, 8).unwrap();
        drop(call.flock); // worker handoff no longer owns a lease.
        assert_eq!(k.syscall(1, &mut p, 32, call.args, &mut io), Ok(Some(0)));
        assert!(p.flock_wait.is_none());
        assert_eq!(p.linux.vfs.flock(b, 6), Ok(()));
    }

    #[test]
    fn joined_pipe_wait_skips_unrelated_retries_and_keeps_original_ofd() {
        let mut k = kernel();
        let mut p = process();
        let [reader, writer] = p.linux.vfs.pipe(0).unwrap();
        let args = [reader as u64, 0x1000, 1, 0, 0, 0];
        let mut io = trames_linux::CapturedOutput::default();
        k.call(1, &mut p, 63, args, &mut io);
        assert!(matches!(p.state, State::Blocked(63, _)));
        assert!(p.byte_wait.is_some());
        let before = k.syscalls;
        p.linux.vfs.close(reader).unwrap();
        let [replacement, replacement_writer] = p.linux.vfs.pipe(0).unwrap();
        assert_eq!(reader, replacement);
        p.linux.vfs.write(replacement_writer, b"n").unwrap();
        for _ in 0..100 {
            k.call(1, &mut p, 63, args, &mut io);
        }
        assert_eq!(k.syscalls, before);
        p.linux.vfs.write(writer, b"o").unwrap();
        k.call(1, &mut p, 63, args, &mut io);
        assert!(matches!(p.state, State::Ready));
        assert_eq!(p.cpu.x(0), 1);
        let mut byte = [0];
        p.memory.read(0x1000, &mut byte).unwrap();
        assert_eq!(byte, *b"o");
        assert!(p.byte_wait.is_none());
        assert_eq!(p.linux.vfs.write(writer, b"x"), Err(Errno(32)));
        assert_eq!(p.linux.vfs.read(replacement, 1).unwrap(), b"n");
    }

    #[test]
    fn joined_ppoll_keeps_imported_fds_and_timeout_through_close_and_guest_buffer_changes() {
        let mut k = kernel();
        let mut p = process();
        let [reader, writer] = p.linux.vfs.pipe(0).unwrap();
        p.memory.map(0x20000, PAGE_SIZE, Permissions::RW).unwrap();
        p.memory.write_array(0x20000, 60u64.to_le_bytes()).unwrap();
        p.memory.write_array(0x20008, 0u64.to_le_bytes()).unwrap();
        p.memory.write_array(0x1000, reader.to_le_bytes()).unwrap();
        p.memory.write_array(0x1004, 1u32.to_le_bytes()).unwrap();
        let args = [0x1000, 1, 0x20000, 0, 0, 0];
        let mut io = trames_linux::CapturedOutput::default();
        k.call(1, &mut p, 73, args, &mut io);
        let deadline = p.poll_deadline;
        assert!(deadline.is_some() && p.retained_poll.is_some());
        p.linux.vfs.close(reader).unwrap();
        let [replacement, new_writer] = p.linux.vfs.pipe(0).unwrap();
        assert_eq!(replacement, reader);
        p.linux.vfs.write(new_writer, b"new").unwrap();
        p.memory.write_array(0x1000, writer.to_le_bytes()).unwrap();
        p.memory.write_array(0x1004, 4u32.to_le_bytes()).unwrap();
        p.memory.unmap(0x20000, PAGE_SIZE).unwrap();
        k.call(1, &mut p, 73, args, &mut io);
        assert!(matches!(p.state, State::Blocked(73, _)));
        assert_eq!(p.poll_deadline, deadline);
        p.poll_deadline = Some(Instant::now());
        Arc::make_mut(p.retained_poll.as_mut().unwrap()).deadline = p.poll_deadline;
        k.call(1, &mut p, 73, args, &mut io);
        assert!(matches!(p.state, State::Ready));
        assert_eq!(p.cpu.x(0), 0);
        assert!(p.retained_poll.is_none() && p.poll_deadline.is_none());
        assert_eq!(
            p.memory.read_array::<2>(0x1006).unwrap(),
            0u16.to_le_bytes()
        );
        assert_eq!(p.linux.vfs.write(writer, b"x"), Err(Errno(32)));
        assert_eq!(p.linux.vfs.read(replacement, 3).unwrap(), b"new");
    }

    #[test]
    fn pselect_keeps_original_set_and_shared_ofd_after_close_reuse_and_timeout_buffer_unmap() {
        let mut k = kernel();
        let mut p = process();
        let [reader, writer] = p.linux.vfs.pipe(0).unwrap();
        p.memory.map(0x20000, PAGE_SIZE, Permissions::RW).unwrap();
        p.memory.write_array(0x20000, 60u64.to_le_bytes()).unwrap();
        p.memory.write_array(0x20008, 0u64.to_le_bytes()).unwrap();
        p.memory
            .write_array(0x1000, (1u64 << reader).to_le_bytes())
            .unwrap();
        let args = [writer as u64 + 1, 0x1000, 0, 0, 0x20000, 0];
        let mut io = trames_linux::CapturedOutput::default();
        k.call(1, &mut p, 72, args, &mut io);
        assert!(matches!(p.state, State::Blocked(72, _)));
        assert!(p.retained_poll.is_some());
        assert!(p.worker_io_candidate(1));
        let deadline = p.poll_deadline;
        p.linux.vfs.close(reader).unwrap();
        let [replacement, new_writer] = p.linux.vfs.pipe(0).unwrap();
        assert_eq!(replacement, reader);
        p.linux.vfs.write(new_writer, b"new").unwrap();
        p.memory.unmap(0x20000, PAGE_SIZE).unwrap();
        k.call(1, &mut p, 72, args, &mut io);
        assert!(matches!(p.state, State::Blocked(72, _)));
        assert_eq!(p.poll_deadline, deadline);
        p.memory
            .write_array(0x1000, (1u64 << writer).to_le_bytes())
            .unwrap();
        p.linux.vfs.write(writer, b"old").unwrap();
        k.call(1, &mut p, 72, args, &mut io);
        assert!(matches!(p.state, State::Ready));
        assert_eq!(p.cpu.x(0), 1);
        assert_eq!(
            p.memory.read_array::<8>(0x1000).unwrap(),
            (1u64 << reader).to_le_bytes()
        );
        assert!(p.retained_poll.is_none() && p.poll_deadline.is_none());
        assert_eq!(p.linux.vfs.write(writer, b"x"), Err(Errno(32)));
        assert_eq!(p.linux.vfs.read(replacement, 3).unwrap(), b"new");
    }

    #[test]
    fn retained_ppoll_stop_continue_signal_and_exit_preserve_or_release_original_ofds() {
        let mut k = kernel();
        let mut p = process();
        let [reader, writer] = p.linux.vfs.pipe(0).unwrap();
        p.memory.write_array(0x1000, reader.to_le_bytes()).unwrap();
        p.memory.write_array(0x1004, 1u32.to_le_bytes()).unwrap();
        let mut io = trames_linux::CapturedOutput::default();
        k.call(1, &mut p, 73, [0x1000, 1, 0, 0, 0, 0], &mut io);
        p.linux.vfs.close(reader).unwrap();
        Kernel::queue_one(1, &mut p, 19, 1);
        k.deliver(1, &mut p).unwrap();
        assert!(p.stopped());
        assert!(p.retained_poll.is_some());
        Kernel::queue_one(1, &mut p, 18, 1);
        assert!(matches!(p.state, State::Blocked(73, _)));
        p.signals.actions.set_handler(10, 0x5000);
        Kernel::queue_one(1, &mut p, 10, 1);
        k.deliver(1, &mut p).unwrap();
        assert!(p.retained_poll.is_none());
        assert_eq!(p.linux.vfs.write(writer, b"x"), Err(Errno(32)));

        let mut p = process();
        let [reader, writer] = p.linux.vfs.pipe(0).unwrap();
        p.memory.write_array(0x1000, reader.to_le_bytes()).unwrap();
        p.memory.write_array(0x1004, 1u32.to_le_bytes()).unwrap();
        k.call(1, &mut p, 73, [0x1000, 1, 0, 0, 0, 0], &mut io);
        p.linux.vfs.close(reader).unwrap();
        let mut peer = p.fork();
        assert!(peer.retained_poll.is_none());
        k.exit(1, &mut p, 0);
        assert!(p.retained_poll.is_none());
        assert_eq!(peer.linux.vfs.write(writer, b"x"), Err(Errno(32)));
    }

    #[test]
    fn mixed_ppoll_keeps_shared_pipe_and_signalfd_ofds_after_close_reuse() {
        let mut k = kernel();
        let mut p = process();
        let [reader, writer] = p.linux.vfs.pipe(0).unwrap();
        let signal = p.linux.vfs.signalfd(-1, 1 << 10, 0).unwrap();
        for (i, fd) in [reader, signal].into_iter().enumerate() {
            p.memory
                .write_array(0x1000 + i as u64 * 8, fd.to_le_bytes())
                .unwrap();
            p.memory
                .write_array(0x1004 + i as u64 * 8, 1u32.to_le_bytes())
                .unwrap();
        }
        let mut io = trames_linux::CapturedOutput::default();
        let args = [0x1000, 2, 0, 0, 0, 0];
        k.call(1, &mut p, 73, args, &mut io);
        assert!(matches!(p.state, State::Blocked(73, _)));
        assert!(p.worker_io_candidate(1));
        p.linux.vfs.close(reader).unwrap();
        let [replacement, new_writer] = p.linux.vfs.pipe(0).unwrap();
        assert_eq!(replacement, reader);
        p.linux.vfs.close(signal).unwrap();
        let replacement_signal = p.linux.vfs.eventfd(1, 0).unwrap();
        assert_eq!(replacement_signal, signal);
        p.linux.vfs.write(new_writer, b"new").unwrap();
        k.call(1, &mut p, 73, args, &mut io);
        assert!(matches!(p.state, State::Blocked(73, _)));
        p.linux.vfs.write(writer, b"x").unwrap();
        k.call(1, &mut p, 73, args, &mut io);
        assert!(matches!(p.state, State::Ready));
        assert_eq!(p.cpu.x(0), 1);
        assert_eq!(
            p.memory.read_array::<2>(0x1006).unwrap(),
            1u16.to_le_bytes()
        );
        assert_eq!(
            p.memory.read_array::<2>(0x100e).unwrap(),
            0u16.to_le_bytes()
        );
        assert!(p.retained_poll.is_none());
        assert_eq!(p.linux.vfs.write(writer, b"x"), Err(Errno(32)));
        assert_eq!(p.linux.vfs.read(replacement, 3).unwrap(), b"new");
    }

    #[test]
    fn actual_ppoll_worker_handoff_releases_original_reader_before_the_next_join() {
        let mut k = kernel();
        k.cpu_count = 2;
        k.workers = crate::workers::Pool::new(2);
        k.per_cpu = vec![Duration::ZERO; 2];
        let mut p = process();
        p.signals.io.scheduling.set_affinity(3);
        let [reader, writer] = p.linux.vfs.pipe(0).unwrap();
        let [ack_reader, ack_writer] = p.linux.vfs.pipe(0).unwrap();
        p.memory.write(0x1200, b"a").unwrap();
        p.memory.write_array(0x1000, reader.to_le_bytes()).unwrap();
        p.memory.write_array(0x1004, 1u32.to_le_bytes()).unwrap();
        // The ACK is sent only after poll completes. The producer must see
        // EPIPE before an owner checkpoint can retire an extra saved poll pin.
        let parent_code: Vec<_> = [
            0xd2800000u32 | (ack_writer << 5),
            0xd2824001,
            0xd2800022,
            0xd2800808,
            0xd4000001,
            0x14000000,
        ]
        .into_iter()
        .flat_map(u32::to_le_bytes)
        .collect();
        p.memory.write(0x4000, &parent_code).unwrap();
        let mut io = trames_linux::CapturedOutput::default();
        k.call(1, &mut p, 73, [0x1000, 1, 0, 0, 0, 0], &mut io);
        assert!(p.retained_poll.is_some());
        p.linux.vfs.close(reader).unwrap();
        let [replacement, new_writer] = p.linux.vfs.pipe(0).unwrap();
        assert_eq!(replacement, reader);
        p.linux.vfs.write(new_writer, b"new").unwrap();
        let mut producer = p.fork();
        assert!(producer.retained_poll.is_none());
        producer.tgid = 2;
        producer.vm_id = 2;
        producer.family.set_parent(1);
        producer.signals.actions.set_handler(13, 1);
        producer.memory.write(0x1100, b"o").unwrap();
        // write(old_writer); read(ack_reader); write(old_writer).
        let code: Vec<_> = [
            0xd4000001u32,
            0xd2800000 | (ack_reader << 5),
            0xd2826001,
            0xd2800022,
            0xd28007e8,
            0xd4000001,
            0xd2800000 | (writer << 5),
            0xd2822001,
            0xd2800022,
            0xd2800808,
            0xd4000001,
            0x14000000,
        ]
        .into_iter()
        .flat_map(u32::to_le_bytes)
        .collect();
        producer.memory.write(0x4000, &code).unwrap();
        producer.cpu.set_x(0, writer as u64);
        producer.cpu.set_x(1, 0x1100);
        producer.cpu.set_x(2, 1);
        producer.cpu.set_x(8, 64);
        p.memory
            .protect(0x4000, PAGE_SIZE, Permissions::RX)
            .unwrap();
        producer
            .memory
            .protect(0x4000, PAGE_SIZE, Permissions::RX)
            .unwrap();
        k.processes.insert(1, p);
        k.processes.insert(2, producer);
        for _ in 0..4 {
            let limit = k.instructions + 1_000_000;
            assert!(k.parallel_round(&mut io, limit).unwrap());
            if k.processes.read(&2).cpu.x(0) == error(Errno(32)) {
                break;
            }
        }
        assert_eq!(k.processes.read(&2).cpu.x(0), error(Errno(32)));
        assert!(k.worker_poll_syscalls > 0);
        let p = &mut *k.processes.get_mut(&1).unwrap();
        assert!(p.retained_poll.is_none());
        assert_eq!(p.cpu.x(0), 1);
        assert_eq!(
            p.memory.read_array::<2>(0x1006).unwrap(),
            1u16.to_le_bytes()
        );
        assert_eq!(p.linux.vfs.read(replacement, 3).unwrap(), b"new");
    }

    #[test]
    fn solo_cpu_adopts_related_retained_poll_after_all_original_numeric_fds_are_closed() {
        let mut k = kernel();
        let mut waiter = process();
        let [reader, writer] = waiter.linux.vfs.pipe(0).unwrap();
        waiter
            .memory
            .write_array(0x1000, reader.to_le_bytes())
            .unwrap();
        waiter
            .memory
            .write_array(0x1004, 1u32.to_le_bytes())
            .unwrap();
        let mut io = trames_linux::CapturedOutput::default();
        k.call(1, &mut waiter, 73, [0x1000, 1, 0, 0, 0, 0], &mut io);
        waiter.linux.vfs.close(reader).unwrap();
        let producer = waiter.fork();
        waiter.linux.vfs.close(writer).unwrap();
        assert!(waiter.retained_poll.is_some());
        assert!(waiter.worker_io_candidate(1));
        k.processes.insert(1, waiter);
        k.processes.insert(2, producer);
        assert!(k.parallel_candidate(false));
        k.processes.insert(2, process());
        assert!(!k.parallel_candidate(false));
    }

    #[test]
    fn exiting_blocked_pipe_reader_releases_accepted_ofd() {
        let mut k = kernel();
        let mut p = process();
        let [reader, writer] = p.linux.vfs.pipe(0).unwrap();
        let mut peer = p.fork();
        peer.linux.vfs.close(reader).unwrap();
        let mut io = trames_linux::CapturedOutput::default();
        k.call(1, &mut p, 63, [reader as u64, 0x1000, 1, 0, 0, 0], &mut io);
        p.linux.vfs.close(reader).unwrap();
        assert_eq!(peer.linux.vfs.write(writer, b"x"), Ok(1));
        k.exit(1, &mut p, 0);
        assert!(p.byte_wait.is_none());
        assert_eq!(peer.linux.vfs.write(writer, b"x"), Err(Errno(32)));
    }

    #[test]
    fn stopped_pipe_wait_survives_continue_but_caught_signal_releases_it() {
        let mut k = kernel();
        let mut p = process();
        let [reader, writer] = p.linux.vfs.pipe(0).unwrap();
        let mut io = trames_linux::CapturedOutput::default();
        k.call(1, &mut p, 63, [reader as u64, 0x1000, 1, 0, 0, 0], &mut io);
        p.linux.vfs.close(reader).unwrap();
        Kernel::queue_one(1, &mut p, 19, 1);
        k.deliver(1, &mut p).unwrap();
        assert!(p.stopped());
        assert!(p.byte_wait.is_some());
        Kernel::queue_one(1, &mut p, 18, 1);
        assert!(matches!(p.state, State::Blocked(63, _)));
        p.signals.actions.set_handler(10, 0x5000);
        Kernel::queue_one(1, &mut p, 10, 1);
        k.deliver(1, &mut p).unwrap();
        assert!(p.byte_wait.is_none());
        assert!(p.retained_byte.is_none());
        assert_eq!(p.linux.vfs.write(writer, b"x"), Err(Errno(32)));
    }

    #[test]
    fn retained_writer_delivers_sigpipe_from_original_endpoint_on_source() {
        let mut k = kernel();
        let mut p = process();
        let [reader, writer] = p.linux.vfs.pipe(0).unwrap();
        p.linux.vfs.write(writer, &vec![0; 65536]).unwrap();
        p.memory.write(0x1000, b"x").unwrap();
        let args = [writer as u64, 0x1000, 1, 0, 0, 0];
        let mut io = trames_linux::CapturedOutput::default();
        k.call(1, &mut p, 64, args, &mut io);
        let wait = p.byte_wait.take().unwrap();
        let call = crate::run_queue::IoCall::from(&wait);
        drop(wait);
        p.linux.vfs.close(writer).unwrap();
        let [replacement, _] = p.linux.vfs.pipe(0).unwrap();
        assert_eq!(replacement, writer);
        p.linux.vfs.close(reader).unwrap();
        // A fresh worker completes EPIPE and signals the original task once.
        let result = trames_linux::DirectSyscalls::default()
            .with_task_signal(p.signals.io.clone())
            .start_retained_byte(
                call.retained_byte.clone().unwrap(),
                64,
                args,
                &mut p.memory,
                1,
                &Arc::downgrade(&k.byte_target),
            );
        assert!(matches!(
            result,
            trames_linux::IoAttempt::Complete(Err(Errno(32)))
        ));
        assert_ne!(p.pending_bits() & (1 << 12), 0);
        assert!(p.retained_byte.is_none());
    }

    #[test]
    fn owner_pipe_wait_rearms_on_worker_and_reads_original_after_fd_reuse() {
        let mut k = kernel();
        k.cpu_count = 2;
        k.workers = crate::workers::Pool::new(2);
        k.per_cpu = vec![Duration::ZERO; 2];
        let mut p = process();
        p.signals.io.scheduling.set_affinity(3);
        // Spin after the read completes, while the producer's exit joins.
        p.memory
            .write(0x4000, &0x14000000u32.to_le_bytes())
            .unwrap();
        let [reader, writer] = p.linux.vfs.pipe(0).unwrap();
        let mut io = trames_linux::CapturedOutput::default();
        k.call(1, &mut p, 63, [reader as u64, 0x1000, 1, 0, 0, 0], &mut io);
        p.linux.vfs.close(reader).unwrap();
        let [replacement, replacement_writer] = p.linux.vfs.pipe(0).unwrap();
        assert_eq!(reader, replacement);
        p.linux.vfs.write(replacement_writer, b"n").unwrap();
        let mut producer = p.fork();
        producer.tgid = 2;
        producer.vm_id = 2;
        producer.family.set_parent(1);
        producer.memory.write(0x1100, b"o").unwrap();
        // write(writer, buf, 1); exit(0).
        let code: Vec<_> = [0xd4000001u32, 0xd2800ba8, 0xd2800000, 0xd4000001]
            .into_iter()
            .flat_map(u32::to_le_bytes)
            .collect();
        producer.memory.write(0x4000, &code).unwrap();
        producer.cpu.set_x(0, writer as u64);
        producer.cpu.set_x(1, 0x1100);
        producer.cpu.set_x(2, 1);
        producer.cpu.set_x(8, 64);
        p.memory
            .protect(0x4000, PAGE_SIZE, Permissions::RX)
            .unwrap();
        producer
            .memory
            .protect(0x4000, PAGE_SIZE, Permissions::RX)
            .unwrap();
        k.processes.insert(1, p);
        k.processes.insert(2, producer);
        assert!(k.parallel_round(&mut io, 1_000_000).unwrap());
        let mut p = k.processes.remove(&1).unwrap();
        if matches!(p.state, State::Blocked(63, args) if args[0] == reader as u64) {
            let State::Blocked(number, args) = p.state else {
                unreachable!()
            };
            k.call(1, &mut p, number, args, &mut io);
        }
        let mut byte = [0];
        p.memory.read(0x1000, &mut byte).unwrap();
        assert_eq!(byte, *b"o");
        assert!(matches!(p.state, State::Ready));
        assert!(p.byte_wait.is_none());
        assert!(p.retained_byte.is_none());
        assert_eq!(p.linux.vfs.read(replacement, 1).unwrap(), b"n");
    }

    #[test]
    fn joined_native_event_wait_is_external_until_completion() {
        let mut k = kernel();
        let mut p = process();
        let fd = p.linux.vfs.eventfd(0, 0).unwrap();
        let event = p.linux.vfs.native_event(fd).unwrap();
        let mut io = trames_linux::CapturedOutput::default();
        k.call(1, &mut p, 63, [fd as u64, 0x1000, 8, 0, 0, 0], &mut io);
        assert!(matches!(p.state, State::Blocked(63, _)));
        let code: Vec<_> = [0xd2800000u32, 0xd2800ba8, 0xd4000001]
            .into_iter()
            .flat_map(u32::to_le_bytes)
            .collect();
        p.memory.write(0x4000, &code).unwrap();
        p.memory
            .protect(0x4000, PAGE_SIZE, Permissions::RX)
            .unwrap();
        k.processes.insert(1, p);
        let completion = event.clone();
        let producer = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(20));
            completion.notify();
        });
        // No native socket, terminal, guest producer or timer can wake this task.
        // The old idle liveness test returned Deadlock before the callback.
        let result = k.drive(&mut io, 1000);
        producer.join().unwrap();
        assert_eq!(result.unwrap().code, 0);
        assert_eq!(k.processes.read(&1).memory.read_u64(0x1000).unwrap(), 1);
        drop(event); // The native surface retains its producer through the wait.
    }

    #[test]
    fn joined_exec_disk_completion_is_live_without_guest_or_native_event_peers() {
        for delay in [Duration::ZERO, Duration::from_millis(20)] {
            let mut k = kernel();
            let mut p = process();
            // This task has returned from its worker cohort while its accepted
            // ELF load is still in the disk pool. On failure, continue after
            // exec with the exact errno, then exit normally.
            let code: Vec<_> = [0xaa0003fcu32, 0xd2800000, 0xd2800ba8, 0xd4000001]
                .into_iter()
                .flat_map(u32::to_le_bytes)
                .collect();
            p.memory.write(0x4000, &code).unwrap();
            p.memory
                .protect(0x4000, PAGE_SIZE, Permissions::RX)
                .unwrap();
            let pending = Arc::new(exec::Pending::new());
            p.exec_pending = Some(exec::Preparation::Disk(pending.clone()));
            p.state = State::Blocked(221, [0x1000, 0, 0, 0, 0, 0]);
            k.processes.insert(1, p);
            let producer = std::thread::spawn(move || {
                std::thread::sleep(delay);
                pending.complete(Err(Errno(5).into()));
            });
            let result = k.drive(&mut trames_linux::CapturedOutput::default(), 1000);
            producer.join().unwrap();
            assert_eq!(result.unwrap().code, 0);
            assert_eq!(k.processes.read(&1).cpu.x(28), error(Errno(5)));
            assert!(k.processes.read(&1).exec_pending.is_none());
            assert_eq!(k.service_requests, 0);
        }
    }

    #[test]
    fn joined_timer_wait_expires_without_a_notification_after_close_and_fd_reuse() {
        let mut k = kernel();
        let mut p = process();
        let timer = p.linux.vfs.timerfd(1, 0).unwrap();
        let deadline = Instant::now() + Duration::from_secs(1);
        p.linux
            .vfs
            .timerfd_set(timer, Duration::ZERO, Some(deadline))
            .unwrap();
        let mut io = trames_linux::CapturedOutput::default();
        k.call(1, &mut p, 63, [timer as u64, 0x1000, 8, 0, 0, 0], &mut io);
        assert!(matches!(p.state, State::Blocked(63, _)));
        assert_eq!(
            p.byte_wait.as_ref().unwrap().wake_deadline(),
            Some(deadline)
        );
        assert!(!p.byte_wait.as_ref().unwrap().signal.ready());
        Kernel::queue_one(1, &mut p, 19, 0);
        assert!(k.deliver(1, &mut p).unwrap());
        assert!(p.byte_wait_deadline().is_none());
        Kernel::queue_one(1, &mut p, 18, 0);
        assert!(!p.stopped());
        assert_eq!(p.byte_wait_deadline(), Some(deadline));
        p.linux.vfs.close(timer).unwrap();
        assert_eq!(
            p.linux.vfs.eventfd(9, trames_vfs::O_NONBLOCK).unwrap(),
            timer
        );
        let replacement = p.linux.vfs.direct_descriptors().get(timer).unwrap();
        assert!(p.linux.vfs.next_timerfd_deadline().is_none());
        // Exit after the original pending read completes. No guest or host
        // write will notify it, and the table now contains only the eventfd.
        let code: Vec<_> = [0xd2800000u32, 0xd2800ba8, 0xd4000001]
            .into_iter()
            .flat_map(u32::to_le_bytes)
            .collect();
        p.memory.write(0x4000, &code).unwrap();
        p.memory
            .protect(0x4000, PAGE_SIZE, Permissions::RX)
            .unwrap();
        k.processes.insert(1, p);
        assert_eq!(k.drive(&mut io, 1000).unwrap().code, 0);
        assert_eq!(k.processes.read(&1).memory.read_u64(0x1000).unwrap(), 1);
        assert_eq!(replacement.read(8).unwrap(), 9u64.to_le_bytes());
        assert!(k.processes.read(&1).byte_wait.is_none());
    }

    #[test]
    fn flock_handoff_reuses_file_but_replaces_a_completed_requests_operation() {
        let mut k = kernel();
        let mut p = process();
        let a = p.linux.vfs.open_at(-100, b"/lock", 0x42, 0o600).unwrap();
        let b = p.linux.vfs.open_at(-100, b"/lock", 2, 0).unwrap();
        let (shared, _) = p.linux.vfs.retain_flock(a, 1).unwrap();
        let mut call = crate::run_queue::IoCall {
            binder: None,
            aio: None,
            message: None,
            file: None,
            file_checkpoint: None,
            uring: None,
            number: 32,
            args: [a as u64, 1, 0, 0, 0, 0],
            deadline: None,
            flock: Some(shared.clone()),
            record: None,
            retained_socket: None,
            retained_byte: None,
            tcp_liveness: None,
            retained_poll: None,
        };
        p.retain_worker_flock(Some(&call));
        shared.try_lock().unwrap(); // First SH wait completed on the worker.
        p.linux.vfs.flock(b, 5).unwrap();
        let (exclusive, _) = p.linux.vfs.retain_flock(a, 2).unwrap();
        assert_eq!(exclusive.try_lock(), Err(Errno(11)));
        call.args[1] = 2;
        call.flock = Some(exclusive);
        p.retain_worker_flock(Some(&call));
        p.state = State::Blocked(32, call.args);
        let mut io = trames_linux::CapturedOutput::default();
        assert_eq!(k.syscall(1, &mut p, 32, call.args, &mut io), Ok(None));
        p.linux.vfs.flock(b, 8).unwrap();
        assert_eq!(k.syscall(1, &mut p, 32, call.args, &mut io), Ok(Some(0)));
        assert_eq!(p.linux.vfs.flock(b, 5), Err(Errno(11))); // a acquired EX, not stale SH.
    }

    #[test]
    fn actual_flock_worker_handoff_releases_original_ofd_before_the_next_join() {
        let mut k = kernel();
        k.cpu_count = 2;
        k.workers = crate::workers::Pool::new(2);
        k.per_cpu = vec![Duration::ZERO; 2];
        let mut p = process();
        p.signals.io.scheduling.set_affinity(3);
        let a = p.linux.vfs.open_at(-100, b"/lock", 0x42, 0o600).unwrap();
        let b = p.linux.vfs.open_at(-100, b"/lock", 2, 0).unwrap();
        p.linux.vfs.flock(b, 6).unwrap();
        let [ack_reader, ack_writer] = p.linux.vfs.pipe(trames_vfs::O_NONBLOCK).unwrap();
        p.memory.write(0x1200, b"a").unwrap();
        let parent_code: Vec<_> = [
            0xd2800000u32 | (ack_writer << 5),
            0xd2824001,
            0xd2800022,
            0xd2800808,
            0xd4000001,
            0x14000000,
        ]
        .into_iter()
        .flat_map(u32::to_le_bytes)
        .collect();
        p.memory.write(0x4000, &parent_code).unwrap();
        let mut io = trames_linux::CapturedOutput::default();
        k.call(1, &mut p, 32, [a as u64, 2, 0, 0, 0, 0], &mut io);
        assert!(p.flock_wait.as_ref().unwrap().0.retains_file());
        p.linux.vfs.close(a).unwrap();
        assert_eq!(
            p.linux
                .vfs
                .open_at(-100, b"/replacement", 0x42, 0o600)
                .unwrap(),
            a
        );
        p.linux.vfs.flock(a, 6).unwrap();
        let mut producer = p.fork();
        assert!(producer.flock_wait.is_none());
        producer.tgid = 2;
        producer.vm_id = 2;
        producer.family.set_parent(1);
        // unlock(b); read(ack) until not EAGAIN; flock(b, LOCK_EX | LOCK_NB).
        // Keep a guest runnable across a cohort's host-time cutoff. If both
        // tasks block, the kernel may legitimately return to owner scheduling,
        // which would stop this test from isolating worker-side final release.
        // The parent sends ACK after its accepted flock and last OFD drop.
        let code: Vec<_> = [
            0xd4000001u32,
            0xd2800000 | (ack_reader << 5),
            0xd2826001,
            0xd2800022,
            0xd28007e8,
            0xd4000001,
            0xb1002c1f, // cmn x0, #11: retry only -EAGAIN
            0x54ffff40, // b.eq back to the read argument setup
            0xd2800000 | (b << 5),
            0xd28000c1,
            0xd2800408,
            0xd4000001,
            0x14000000,
        ]
        .into_iter()
        .flat_map(u32::to_le_bytes)
        .collect();
        producer.memory.write(0x4000, &code).unwrap();
        producer.cpu.set_x(0, b as u64);
        producer.cpu.set_x(1, 8);
        producer.cpu.set_x(8, 32);
        p.memory
            .protect(0x4000, PAGE_SIZE, Permissions::RX)
            .unwrap();
        producer
            .memory
            .protect(0x4000, PAGE_SIZE, Permissions::RX)
            .unwrap();
        k.processes.insert(1, p);
        k.processes.insert(2, producer);
        let deadline = Instant::now() + Duration::from_secs(5);
        loop {
            let limit = k.instructions + 1_000_000;
            assert!(
                k.parallel_round(&mut io, limit).unwrap(),
                "parent pc={:#x}/ready={}, producer pc={:#x}/ready={}, candidate={}",
                k.processes.read(&1).cpu.pc,
                matches!(k.processes.read(&1).state, State::Ready),
                k.processes.read(&2).cpu.pc,
                matches!(k.processes.read(&2).state, State::Ready),
                k.parallel_candidate(false)
            );
            if k.processes.read(&2).cpu.pc == 0x4030 {
                break;
            }
            assert!(
                Instant::now() < deadline,
                "worker ACK/lock handshake timed out"
            );
        }
        assert_eq!(k.processes.read(&2).cpu.pc, 0x4030);
        assert_eq!(k.processes.read(&2).cpu.x(0), 0);
        assert!(k.processes.read(&1).flock_wait.is_none());
        assert_eq!(k.processes.read(&1).cpu.x(0), 1);
        assert_eq!(
            k.processes.get_mut(&1).unwrap().linux.vfs.flock(a, 6),
            Ok(())
        );
    }

    #[test]
    fn solo_cpu_adopts_related_flock_waiter_but_not_unrelated_waiter() {
        let mut k = kernel();
        let mut cpu = process();
        let a = cpu.linux.vfs.open_at(-100, b"/lock", 0x42, 0o600).unwrap();
        let b = cpu.linux.vfs.open_at(-100, b"/lock", 2, 0).unwrap();
        cpu.linux.vfs.flock(a, 6).unwrap();
        let mut waiter = cpu.fork();
        waiter.vm_id += 1;
        waiter.flock_wait = Some(waiter.linux.vfs.retain_flock(b, 2).unwrap());
        waiter.state = State::Blocked(32, [b as u64, 2, 0, 0, 0, 0]);
        k.processes.insert(1, cpu);
        k.processes.insert(2, waiter);
        assert!(k.parallel_candidate(false));
        k.processes.insert(1, process());
        assert!(!k.parallel_candidate(false));
    }

    #[test]
    fn flock_wait_is_retained_by_stop_but_released_by_caught_signal_and_exit() {
        for restart in [false, true] {
            let mut k = kernel();
            let mut p = process();
            let a = p.linux.vfs.open_at(-100, b"/lock", 0x42, 0o600).unwrap();
            p.flock_wait = Some(p.linux.vfs.retain_flock(a, 2).unwrap());
            p.state = State::Blocked(32, [a as u64, 2, 0, 0, 0, 0]);
            Kernel::queue_one(1, &mut p, 19, 0);
            assert_eq!(k.deliver(1, &mut p), Ok(true));
            assert!(p.stopped() && p.flock_wait.is_some());
            Kernel::queue_one(1, &mut p, 18, 0);
            assert!(!p.stopped());
            let original_pc = p.cpu.pc;
            p.signals.actions.set(
                10,
                Action {
                    handler: 0x5000,
                    flags: if restart { 0x10000000 } else { 0 },
                    ..Action::default()
                },
            );
            Kernel::queue_one(1, &mut p, 10, 0);
            assert_eq!(k.deliver(1, &mut p), Ok(true));
            assert!(p.flock_wait.is_none());
            // Signal frame restores either EINTR or the original SVC for restart.
            assert!(k
                .syscall(
                    1,
                    &mut p,
                    139,
                    [0; 6],
                    &mut trames_linux::CapturedOutput::default()
                )
                .is_ok());
            assert_eq!(
                p.cpu.pc,
                if restart {
                    original_pc - 4
                } else {
                    original_pc
                }
            );
            if !restart {
                assert_eq!(p.cpu.x(0), error(Errno(4)));
            }
            p.flock_wait = Some(p.linux.vfs.retain_flock(a, 2).unwrap());
            k.exit_one(1, &mut p, 0);
            assert!(p.flock_wait.is_none());
        }
    }

    #[test]
    fn solo_gpu_completion_still_uses_worker_handoff_without_an_io_peer() {
        let mut k = kernel();
        let mut gpu = process();
        gpu.state = State::Gpu {
            retired: true,
            peer_instructions: 0,
            job: 1,
            pc: 0,
            operation: 1,
            instructions: 0,
            began: Instant::now(),
        };
        k.processes.insert(1, gpu);
        assert!(k.parallel_candidate(false));
    }
    #[test]
    fn affinity_assignment_keeps_flexible_tasks_fair_and_relocates_for_pinned_peers() {
        assert_eq!(
            assign_cpus([(1, 3), (2, 1), (3, 2)], 2),
            vec![(1, 1), (2, 0)]
        );
        assert_eq!(
            assign_cpus([(3, 2), (1, 3), (2, 1)], 2),
            vec![(3, 1), (1, 0)]
        );
        assert_eq!(
            assign_cpus([(1, 1), (2, 1), (3, 2)], 2),
            vec![(1, 0), (3, 1)]
        );
        assert_eq!(assign_cpus([(1, 3), (2, 3)], 2), vec![(1, 0), (2, 1)]);
    }
    #[test]
    fn owner_adopted_child_wait_cannot_be_replayed_as_an_io_retry() {
        use trames_engine::Cpu as _;
        for number in [95, 260] {
            let mut parent = process();
            parent.signals.io.scheduling.set_affinity(3);
            parent.state = State::Blocked(
                number,
                if number == 260 {
                    [42, 0x1000, 0, 0, 0, 0]
                } else {
                    [1, 42, 0x1000, 4, 0, 0]
                },
            );
            parent.cpu.set_x(8, number as u64);
            parent.cpu.set_x(19, u64::MAX);
            for (i, word) in [
                0xaa0003f3u32,
                0xd2800540,
                0xd2801368,
                0xd4000001,
                0x14000000,
            ]
            .into_iter()
            .enumerate()
            {
                parent
                    .memory
                    .write_array(0x4000 + i as u64 * 4, word.to_le_bytes())
                    .unwrap();
            }
            parent
                .memory
                .protect(0x4000, PAGE_SIZE, Permissions::RX)
                .unwrap();
            let mut peer = parent.fork();
            peer.tgid = 2;
            peer.family.set_parent(1);
            peer.cpu.set_pc(0x4010);
            let mut child = parent.fork();
            child.tgid = 42;
            child.family.set_parent(1);
            let mut kernel = kernel();
            kernel.cpu_count = 2;
            kernel.workers = crate::workers::Pool::new(2);
            kernel.per_cpu = vec![Duration::ZERO; 2];
            kernel.processes.insert(1, parent);
            kernel.processes.insert(2, peer);
            kernel.publish_io_tasks(Some((42, &child)));
            kernel.exit_one(42, &mut child, 23 << 8);
            kernel.processes.insert(42, child);
            let expected = if number == 260 { 42 } else { 0 };
            for _ in 0..8 {
                let limit = kernel.instructions + 100_000;
                assert!(kernel
                    .parallel_epoch(&mut trames_linux::CapturedOutput::default(), limit, true)
                    .unwrap());
                if kernel.processes.read(&1).cpu.x(19) == expected
                    && kernel.processes.read(&1).cpu.x(0) == 0u64.wrapping_sub(3)
                {
                    break;
                }
            }
            assert_eq!(kernel.processes.read(&1).cpu.x(19), expected);
            assert_eq!(
                kernel.processes.read(&1).cpu.x(0),
                0u64.wrapping_sub(3),
                "owner getpgid must see reaping immediately"
            );
            assert!(!kernel.processes.contains_key(&42));
            assert_eq!(kernel.service_requests, 0);
            assert!(!kernel.cohort_return_syscalls.contains_key(&number));
        }
    }
    #[test]
    fn complete_process_handoff_forks_original_memory_and_linux_resources() {
        let mut parent = process();
        parent
            .memory
            .write_array(0x1000, 17u64.to_le_bytes())
            .unwrap();
        let [reader, writer] = parent.linux.vfs.pipe(0).unwrap();
        let original = parent
            .linux
            .vfs
            .retain_uring_fd(writer)
            .unwrap()
            .ofd_identity();
        let presence = parent.signals.presence.clone();
        let mut parent = std::thread::spawn(move || {
            assert_eq!(parent.cpu.pc, 0x4000);
            let mut child = parent.fork();
            child
                .memory
                .write_array(0x1000, 23u64.to_le_bytes())
                .unwrap();
            assert_eq!(parent.memory.read_u64(0x1000).unwrap(), 17);
            assert!(
                child
                    .linux
                    .vfs
                    .retain_uring_fd(writer)
                    .unwrap()
                    .ofd_identity()
                    == original
            );
            child.linux.vfs.write(writer, b"child").unwrap();
            child.linux.vfs.close(writer).unwrap();
            parent.linux.vfs.write(writer, b"parent").unwrap();
            parent
        })
        .join()
        .unwrap();
        assert!(Arc::ptr_eq(&presence, &parent.signals.presence));
        assert_eq!(parent.linux.vfs.read(reader, 32).unwrap(), b"childparent");
        assert_eq!(parent.memory.read_u64(0x1000).unwrap(), 17);
    }
    pub(super) fn process() -> Box<Process> {
        process_with_presence(Default::default())
    }
    #[test]
    fn one_runnable_actor_admits_an_original_record_wait_and_releases_it_on_source() {
        use trames_engine::Cpu as _;
        let mut k = kernel();
        k.cpu_count = 4;
        k.workers = crate::workers::Pool::new(1);
        k.per_cpu = vec![Duration::ZERO; 4];
        k.profile_syscalls = true;
        let mut root = process();
        root.linux.vfs.set_lock_owner(1);
        let fd = root
            .linux
            .vfs
            .open_at(-100, b"/cold-record", 0x42, 0o600)
            .unwrap();
        let locked = root.linux.vfs.normalize_lock(fd, 1, 0, 0, 8).unwrap();
        root.linux.vfs.record_lock_set(fd, locked).unwrap();
        let wait = [
            0xd2860000, 0xd2801001, 0xd2800002, 0xd2800003, 0xd2800c48, 0xd4000001, 0x14000000,
        ];
        let mut release = vec![
            0xd2800000 | (fd << 5),
            0xd28000c1,
            0xd2830002,
            0xd2800328,
            0xd4000001,
        ];
        release.extend([0xd2850000, 0xd2800021, 0xb9000001]);
        release.extend(wait);
        let mut acquired = vec![0xaa0003f4, 0xd2850000, 0xd2800021, 0xb9000001];
        acquired.extend(wait);
        for (at, code) in [(0x4000, release), (0x5000, acquired)] {
            root.memory
                .write(
                    at,
                    &code
                        .iter()
                        .flat_map(|w| w.to_le_bytes())
                        .collect::<Vec<_>>(),
                )
                .unwrap();
            root.memory.protect(at, PAGE_SIZE, Permissions::RX).unwrap();
        }
        let mut unlock = [0; 32];
        unlock[..2].copy_from_slice(&2u16.to_le_bytes());
        unlock[16..24].copy_from_slice(&8u64.to_le_bytes());
        root.memory.write_array(0x1800, unlock).unwrap();
        let mut peer = root.fork();
        peer.vm_id = 2;
        peer.tgid = 2;
        peer.cpu.set_pc(0x5000);
        peer.linux.vfs.set_lock_owner(2);
        let mut requested = unlock;
        requested[..2].copy_from_slice(&1u16.to_le_bytes());
        peer.memory.write_array(0x1800, requested).unwrap();
        let args = [fd as u64, 7, 0x1800, 0, 0, 0];
        let request = peer
            .linux
            .prepare_record_lock(&mut peer.memory, args)
            .unwrap();
        assert_eq!(request.try_lock(), Err(Errno(11)));
        peer.record_wait = Some(request.wait().unwrap());
        peer.state = State::Blocked(25, args);
        k.processes.insert(1, root);
        k.processes.insert(2, peer);
        assert!(k.parallel_candidate(false));
        assert!(k
            .parallel_epoch(
                &mut trames_linux::CapturedOutput::default(),
                1_000_000,
                true
            )
            .unwrap());
        for id in [1, 2] {
            assert_eq!(
                k.processes
                    .get_mut(&id)
                    .unwrap()
                    .memory
                    .read_array::<4>(0x2800)
                    .unwrap(),
                1u32.to_le_bytes()
            );
        }
        assert_eq!(k.processes.get(&2).unwrap().cpu.x(20), 0);
        assert_eq!(k.parallel_rounds, 1);
        assert!(k.cohort_return_syscalls.is_empty());
        assert_eq!(k.service_requests, 0);
    }
    // Observe actual guest progress through the ordinary shared-page model.
    // Host cancellation must not race worker startup on a slow oracle.
    pub(super) fn progress_page(p: &mut Process) -> Arc<trames_memory::SharedPage> {
        let pages = trames_memory::SharedAnonymousPages::fixed_mapping(1);
        let bytes = pages[0].shared_page().unwrap();
        p.memory.unmap(0x1000, PAGE_SIZE).unwrap();
        p.memory
            .map_backed(0x1000, pages, true, Permissions::RW, false)
            .unwrap();
        bytes
    }
    pub(super) fn admitted_process(k: &Kernel) -> Box<Process> {
        process_with_presence(Arc::new(k.task_capacity.reserve().unwrap().into_presence()))
    }
    fn process_with_presence(presence: Arc<trames_kernel::task::Presence>) -> Box<Process> {
        let mut memory = Memory::default();
        memory.map(0x1000, 8 * PAGE_SIZE, Permissions::RW).unwrap();
        let linux = Linux::new(0xa000);
        let limits = trames_kernel::limits::Limits::new(&linux.vfs);
        let process = Box::new(Process {
            trace: Default::default(),
            pending_cpu: None,
            futex2: None,
            cpu: Cpu::new(0x4000, 0x9000),
            last_cpu: 0,
            memory,
            linux,
            family: Arc::default(),
            parentage: Arc::default(),
            initial_group: 1,
            initial_session: 1,
            state: State::Ready,
            signals: Signals {
                presence,
                ..Signals::default()
            },
            wait_event: Default::default(),
            children: Default::default(),
            poll_deadline: None,
            socket_deadline: None,
            uring_wait: None,
            retained_file: None,
            retained_aio: None,
            retained_binder: None,
            retained_message: None,
            file_checkpoint: None,
            file_entry: None,
            layout_wait: None,
            flock_wait: None,
            record_wait: None,
            byte_wait: None,
            retained_socket: None,
            retained_byte: None,
            tcp_liveness: None,
            retained_poll: None,
            pending_open: None,
            exec_pending: None,
            auto_reap: false,
            vfork: None,
            tgid: 1,
            started: Instant::now(),
            cpu_time: Duration::ZERO,
            vm_id: 1,
            space: Default::default(),
            #[cfg(all(test, trames_interpreter_conformance))]
            rekey: None,
            membarrier_registered: Arc::new(std::sync::atomic::AtomicU32::new(0)),
            limits,
            oom: Arc::new(trames_vfs::OomTask::default()),
            seccomp: seccomp::Seccomp::default(),
            seccomp_entry: None,
        });
        process.signals.io.scheduling.set_affinity(1);
        process.bind_signals();
        process
    }
    #[test]
    #[ignore = "manual fixed-cohort preparation benchmark; not Firefox acceptance"]
    fn cohort_preparation_profile() {
        use std::hint::black_box;
        const TASKS: u32 = 128;
        const ROUNDS: u64 = 4096;
        let mut k = kernel();
        k.cpu_count = 8;
        k.workers = crate::workers::Pool::new(8);
        k.per_cpu.resize(8, Duration::ZERO);
        let mut cpu = process();
        cpu.signals.io.scheduling.set_affinity(255);
        // One five-instruction loop per bounded round, with no guest byte effects.
        // getrusage(RUSAGE_SELF, NULL) returns EFAULT through the normal path.
        let code: Vec<_> = [
            0xd2800000u32,
            0xd2800001,
            0xd28014a8,
            0xd4000001,
            0x17fffffc,
        ]
        .into_iter()
        .flat_map(u32::to_le_bytes)
        .collect();
        cpu.memory.write(0x4000, &code).unwrap();
        cpu.memory
            .protect(0x4000, PAGE_SIZE, Permissions::RX)
            .unwrap();
        for id in 2..=TASKS {
            let mut peer = cpu.fork();
            peer.memory = cpu.memory.share();
            peer.signals.io.scheduling.set_affinity(255);
            peer.state = State::Futex {
                wait: k
                    .futexes
                    .wait((0, 1, 0x1000), id, u32::MAX, || Ok::<_, ()>(()))
                    .unwrap(),
                deadline: None,
            };
            k.processes.insert(id, peer);
        }
        k.processes.insert(1, cpu);
        let mut io = trames_linux::CapturedOutput::default();
        for _ in 0..16 {
            let end = k.instructions + 5;
            assert!(k.parallel_round(&mut io, end).unwrap());
        }
        let before = (k.instructions, k.syscalls, k.parallel_rounds);
        let began = Instant::now();
        for _ in 0..ROUNDS {
            let end = k.instructions + 5;
            assert!(black_box(&mut k).parallel_round(&mut io, end).unwrap());
        }
        let seconds = began.elapsed().as_secs_f64();
        assert_eq!(k.syscalls - before.1, ROUNDS);
        assert_eq!(k.parallel_rounds - before.2, ROUNDS);
        assert_eq!(k.instructions - before.0, ROUNDS * 5);
        assert_eq!(k.processes.len(), TASKS as usize);
        assert!(k
            .processes
            .iter()
            .filter(|(id, _)| *id != 1)
            .all(|(_, p)| matches!(p.state, State::Futex { ref wait, .. } if !wait.woken())));
        assert_eq!(k.processes.read(&1).memory.read_u64(0x1000).unwrap(), 0);
        println!(
            "cohort_preparation tasks={TASKS} rounds={ROUNDS} instructions={} seconds={seconds:.6}",
            k.instructions - before.0
        );
    }
    #[test]
    #[ignore = "manual scheduler metadata benchmark; not an end-to-end speed ratio"]
    fn process_table_churn_profile() {
        const TASKS: u32 = 128;
        const ROUNDS: u32 = 1024;
        // Reproduce the old value layout only here, with identical real task
        // state. No guest instructions, memory bytes, or syscall work is timed.
        let mut values: BTreeMap<_, _> = (1..=TASKS).map(|id| (id, *process())).collect();
        let began = Instant::now();
        for _ in 0..ROUNDS {
            for id in 1..=TASKS {
                let p = std::hint::black_box(values.remove(&id).unwrap());
                values.insert(id, p);
            }
        }
        let value_seconds = began.elapsed().as_secs_f64();
        assert_eq!(std::hint::black_box(&values).len(), TASKS as usize);
        drop(values);
        let mut pointers: BTreeMap<_, _> = (1..=TASKS).map(|id| (id, process())).collect();
        let began = Instant::now();
        for _ in 0..ROUNDS {
            for id in 1..=TASKS {
                let p = std::hint::black_box(pointers.remove(&id).unwrap());
                pointers.insert(id, p);
            }
        }
        let pointer_seconds = began.elapsed().as_secs_f64();
        assert_eq!(std::hint::black_box(&pointers).len(), TASKS as usize);
        println!(
            "process_table tasks={TASKS} rounds={ROUNDS} state_bytes={} value_seconds={value_seconds:.6} pointer_seconds={pointer_seconds:.6}",
            std::mem::size_of::<Process>()
        );
    }
    #[test]
    fn terminal_control_signals_use_kernel_authority_and_the_foreground_session() {
        let mut k = kernel();
        let mut sender = process();
        sender.linux.vfs.credentials = trames_vfs::Credentials::user(1000, 1000);
        let mut root_command = process();
        root_command.signals.io_directory = sender.signals.io_directory.clone();
        root_command.tgid = 3;
        root_command.set_session(9);
        root_command.set_group(3);
        assert!(!Kernel::may_signal(&sender, &root_command, 2));
        let mut another_session = root_command.fork();
        another_session.tgid = 4;
        another_session.set_session(10);
        k.processes.insert(3, root_command);
        k.processes.insert(4, another_session);
        k.publish_io_tasks(Some((1, &sender)));
        sender.linux.vfs.terminal_task().unwrap().signal(9, 3, 2);
        assert!(k.processes.read(&3).pending_bits() & (1 << 1) != 0);
        assert!(k.processes.read(&4).pending_bits() & (1 << 1) == 0);
        assert!(!sender.signals.io.inbox.contains_key(&2));
    }
    #[test]
    fn host_pty_keyboard_and_resize_signals_are_scoped_to_the_foreground_session() {
        let mut k = kernel();
        let mut root = process();
        k.refresh_proc(1, &mut root, None);
        let fd = root.linux.vfs.open_at(-100, b"/dev/ptmx", 2, 0).unwrap();
        let pair = root.linux.vfs.pty(fd).unwrap().unwrap().pair.clone();
        {
            let mut tty = pair.terminal.borrow_mut();
            tty.session = 9;
            tty.foreground = 3;
        }
        pair.resize_from_host(40, 120);
        pair.host_signals
            .store(1 << 1, std::sync::atomic::Ordering::Relaxed);
        let mut foreground = process();
        foreground.set_session(9);
        foreground.set_group(3);
        let mut other = foreground.fork();
        other.set_session(10);
        let mut background = foreground.fork();
        background.set_group(4);
        k.processes.insert(1, root);
        k.processes.insert(3, foreground);
        k.processes.insert(4, other);
        k.processes.insert(5, background);
        k.pump_guest_ptys();
        assert!(k.processes.read(&3).signals.io.inbox.contains_key(&2));
        assert!(k.processes.read(&3).signals.io.inbox.contains_key(&28));
        for id in [1, 4, 5] {
            assert!(!k.processes.read(&id).signals.io.inbox.contains_key(&2));
            assert!(!k.processes.read(&id).signals.io.inbox.contains_key(&28));
        }
        assert_eq!(
            pair.host_signals.load(std::sync::atomic::Ordering::Relaxed),
            0
        );
        assert!(!pair
            .host_resize_pending
            .load(std::sync::atomic::Ordering::Relaxed));
    }
    pub(super) fn kernel() -> Kernel {
        Kernel {
            host_launches: Default::default(),
            #[cfg(all(test, trames_interpreter_conformance))]
            byte_target: Arc::new(JoinedByteWake(std::thread::current())),
            exits: Default::default(),
            layout_work: Default::default(),
            families: Arc::default(),
            limit_directory: Default::default(),
            memory_limits: super::super::MemoryLimits::default(),
            cpu_count: 1,
            task_capacity: Arc::new(trames_kernel::task::Capacity::new(trames_vfs::MAX_TASKS)),
            backend_error: None,
            completed: None,
            source_completed: false,
            workers: crate::workers::Pool::new(1),
            futexes: Default::default(),
            #[cfg(all(test, trames_interpreter_conformance))]
            futex_ready: Vec::new(),
            parallel_memory: trames_memory::parallel::Registry::default(),
            parallel_rounds: 0,
            cohort_return_syscalls: BTreeMap::new(),
            cohort_return_native: BTreeMap::new(),
            vm_checkpoint_groups: 0,
            vm_checkpoint_spaces: 0,
            vm_checkpoint_calls: [0; 10],
            vm_checkpoint_time: [Duration::ZERO; 7],
            vm_checkpoint_wait_bins: [0; 8],
            vm_checkpoint_batch: [0; 3],
            vm_local_syscalls: 0,
            persistent_control_checks: 0,
            worker_slices: 0,
            worker_chunks: 0,
            worker_syscalls: 0,
            worker_direct_syscalls: 0,
            worker_futex_wakes: 0,
            worker_futex_woken: 0,
            worker_futex_requeues: 0,
            worker_futex_waits: 0,
            worker_task_resumes: 0,
            worker_task_yields: 0,
            worker_io_waits: 0,
            worker_service_waits: 0,
            worker_file_syscalls: 0,
            worker_socket_syscalls: 0,
            worker_timer_syscalls: 0,
            worker_poll_syscalls: 0,
            worker_uring_syscalls: 0,
            worker_fd_syscalls: 0,
            worker_gpu_calls: 0,
            worker_gpu_waits: 0,
            service_requests: 0,
            disk_reads: 0,
            peak_disk_reads: 0,
            disk_read_bytes: 0,
            #[cfg(all(test, trames_interpreter_conformance))]
            write_buffer: Vec::new(),
            serviced_syscalls: 0,
            service_wait: Duration::ZERO,
            parallel_memory_time: Duration::ZERO,
            parallel_dispatch_time: Duration::ZERO,
            parallel_stop_time: Duration::ZERO,
            next_parallel_pid: 0,
            per_cpu: vec![Duration::ZERO; 1],
            processes: tasks::Table::default(),
            task_ids: Default::default(),
            started: Instant::now(),
            instructions: 0,
            boot_time: std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap_or_default()
                .as_secs(),
            context_switches: 0,
            decode_lookups: 0,
            instructions_decoded: 0,
            decode_misses: 0,
            cpu_total: Duration::ZERO,
            syscall_total: Duration::ZERO,
            syscalls: 0,
            proc_refreshes: 0,
            proc_source: None,
            guest_shutdown: Default::default(),
            #[cfg(all(test, trames_interpreter_conformance))]
            proc_owner_waits: Vec::new(),
            host_wait: None,
            host_context: None,
            execution_epoch_for_test: None,
            profile_syscalls: false,
            idle: Duration::ZERO,
            load: Arc::default(),
            next_resource: Arc::new(std::sync::atomic::AtomicU64::new(2)),
            timers: Default::default(),
            native: trames_accel::native::Registry::default(),
            gpu_budget: trames_vulkan::Budget::default(),
            gpu_display: trames_vulkan::Display::default(),
            gpu_compiles: 0,
            gpu_peak_pending: 0,
            gpu_peer_instructions: 0,
            gpu_wait_time: Duration::ZERO,
            gpu_transfers: trames_vulkan::TransferMetrics::default(),
        }
    }
    #[test]
    fn prepared_stat_refreshes_new_proc_aliases_but_reuses_ordinary_results() {
        let mut k = kernel();
        let mut p = process();
        k.refresh_proc(1, &mut p, None);
        k.processes.insert(2, process());
        p.linux
            .vfs
            .symlink_at(b"/proc/2/status", -100, b"/alias")
            .unwrap();
        p.memory.write(0x1000, b"/alias\0").unwrap();
        let args = [(-100i64) as u64, 0x1000, 0x2000, 0, 0, 0];
        let mut output = trames_linux::CapturedOutput::default();
        let before = k.proc_refreshes;
        k.call(1, &mut p, 79, args, &mut output);
        assert_eq!(p.cpu.x(0), 0);
        assert!(k.proc_refreshes > before);
        assert_eq!(read_u32(&p.memory, 0x2010).unwrap() & 0o170000, 0o100000);

        let fd = p
            .linux
            .vfs
            .open_at(-100, b"/ordinary", 0x42, 0o600)
            .unwrap();
        p.linux.vfs.write(fd, b"hello").unwrap();
        p.memory.write(0x1000, b"/ordinary\0").unwrap();
        let before = k.proc_refreshes;
        k.call(1, &mut p, 79, args, &mut output);
        assert_eq!(p.cpu.x(0), 0);
        assert_eq!(read_u64(&p.memory, 0x2030).unwrap(), 5);
        assert_eq!(k.proc_refreshes, before);

        p.memory.write(0x1000, b"/missing\0").unwrap();
        p.memory.write(0x2000, &[0x5c; 128]).unwrap();
        k.call(1, &mut p, 79, args, &mut output);
        assert_eq!(p.cpu.x(0), error(Errno(2)));
        assert_eq!(p.memory.read_array::<128>(0x2000).unwrap(), [0x5c; 128]);
    }
    #[test]
    fn proc_maps_refresh_after_shared_protect_reserve_unmap_and_fork() {
        let k = kernel();
        let mut p = process();
        assert_eq!(
            k.process_maps(&p),
            b"00001000-00009000 rw-p 00000000 00:00 0 \n"
        );
        let mut peer = p.fork();
        peer.memory = p.memory.share();
        peer.memory
            .protect(0x2000, PAGE_SIZE, Permissions::R)
            .unwrap();
        let maps = k.process_maps(&p);
        assert!(String::from_utf8_lossy(&maps).contains("00002000-00003000 r--p"));
        assert_eq!(k.process_maps(&peer), maps);
        p.memory.reserve(0x100000, 2 * PAGE_SIZE, false).unwrap();
        let maps = String::from_utf8(k.process_maps(&p)).unwrap();
        assert!(maps.contains("00100000-00102000 ---p"));
        p.memory
            .protect(0x100000, PAGE_SIZE, Permissions::RW)
            .unwrap();
        let maps = String::from_utf8(k.process_maps(&peer)).unwrap();
        assert!(maps.contains("00100000-00101000 rw-p"));
        p.memory.unmap(0x100000, 2 * PAGE_SIZE).unwrap();
        assert!(!String::from_utf8(k.process_maps(&p))
            .unwrap()
            .contains("00100000-"));
        let mut child = p.fork();
        child.vm_id = 2;
        child
            .memory
            .protect(0x2000, PAGE_SIZE, Permissions::RW)
            .unwrap();
        assert_eq!(
            k.process_maps(&child),
            b"00001000-00009000 rw-p 00000000 00:00 0 \n"
        );
        assert_eq!(k.process_maps(&p), k.process_maps(&peer));
        assert_ne!(k.process_maps(&p), k.process_maps(&child));
        // An exited group leader has released its Memory while surviving
        // threads still share the old vm_id. It must not evict their maps.
        let mut leader = process();
        leader.vm_id = p.vm_id;
        leader.memory = Memory::default();
        assert!(k.process_maps(&leader).is_empty());
        assert_eq!(k.process_maps(&p), k.process_maps(&peer));
    }

    #[test]
    fn proc_mapping_cache_never_freezes_argv_fds_or_credentials_and_retires_dead_vms() {
        let k = kernel();
        let mut p = process();
        p.linux.arguments = vec![b"first".to_vec()];
        p.linux.environment = vec![b"LIVE=value".to_vec()];
        p.linux.auxiliary = vec![23; 32].into();
        p.linux.argument_pointers = vec![0x1000];
        p.memory.write(0x1000, b"first\0").unwrap();
        let before = k.process_info(
            1,
            &p,
            p.memory.resident_bytes(),
            trames_vfs::ProcRefresh::Full,
        );
        p.memory.write(0x1000, b"other\0").unwrap();
        let pipe = p.linux.vfs.pipe(0).unwrap();
        p.linux.vfs.credentials = trames_vfs::Credentials::user(1000, 1000);
        let after = k.process_info(
            1,
            &p,
            p.memory.resident_bytes(),
            trames_vfs::ProcRefresh::Full,
        );
        assert_eq!(before.maps, after.maps);
        assert_eq!(before.arguments, [b"first".to_vec()]);
        assert_eq!(after.arguments, [b"other".to_vec()]);
        assert!(!after.fds.is_empty());
        for demand in [
            trames_vfs::ProcRefresh::Metadata,
            trames_vfs::ProcRefresh::Residency,
        ] {
            let projected = k.process_info(1, &p, p.memory.resident_bytes(), demand);
            assert!(projected.arguments.is_empty());
            assert!(
                projected.fds.is_empty(),
                "unrelated proc reads must not enumerate descriptors"
            );
            assert!(
                projected.maps.is_empty(),
                "status and metadata reads must not build mapping text"
            );
            assert!(projected.environment.is_empty());
            assert!(projected.auxiliary.is_empty());
        }
        for demand in [
            trames_vfs::ProcRefresh::Mappings,
            trames_vfs::ProcRefresh::Environment,
            trames_vfs::ProcRefresh::Auxiliary,
        ] {
            let projected = k.process_info(1, &p, 0, demand);
            assert_eq!(projected.maps.is_empty(), !demand.mappings());
            assert_eq!(projected.environment.is_empty(), !demand.environment());
            assert_eq!(projected.auxiliary.is_empty(), !demand.auxiliary());
            assert!(projected.arguments.is_empty());
            assert!(projected.fds.is_empty());
        }
        let descriptors = k.process_info(1, &p, 0, trames_vfs::ProcRefresh::Descriptors);
        assert_eq!(descriptors.fds.len(), after.fds.len());
        assert!(descriptors.arguments.is_empty());
        assert_eq!(after.credentials.euid, 1000);
        assert_eq!(after.fds.len(), before.fds.len() + 2);
        assert!(after.fds.iter().any(|fd| fd.fd == pipe[0]));
        let mut old = p.fork();
        old.vm_id = 2;
        k.process_maps(&old);
        let old_report = old.memory.memory_report();
        drop(old);
        k.refresh_proc(1, &mut p, None);
        assert!(!old_report.alive());
    }

    #[test]
    fn proc_residency_queries_each_real_owner_once_and_refreshes_live_values() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        #[derive(Clone)]
        #[repr(align(4096))]
        struct AlignedPage([u8; 4096]);
        struct Range {
            pages: Vec<AlignedPage>,
            queries: AtomicUsize,
            argument_accesses: AtomicUsize,
            resident: AtomicUsize,
        }
        // SAFETY: stable initialized disjoint storage, no hardware actors or
        // byte mutations in this metadata-only test. Views retain the owner.
        unsafe impl trames_memory::HardwareStorage for Range {
            fn pointer(&self) -> *mut u8 {
                self.pages[0].0.as_ptr().cast_mut()
            }
            fn physical_address(&self) -> u64 {
                0x400000
            }
            fn begin_host_access(&self) {
                self.argument_accesses.fetch_add(1, Ordering::Relaxed);
            }
            fn end_host_access(&self) {}
        }
        // SAFETY: the complete aligned range is retained and initialized;
        // observations only read atomic host metadata and never guest bytes.
        unsafe impl trames_memory::HardwareRange for Range {
            fn len(&self) -> usize {
                1 << 21
            }
            fn resident_bytes(&self) -> usize {
                self.queries.fetch_add(1, Ordering::Relaxed);
                self.resident.load(Ordering::Relaxed)
            }
        }
        let mut pages = vec![AlignedPage([0; 4096]); 512];
        pages[0].0[..6].copy_from_slice(b"probe\0");
        let range = Arc::new(Range {
            pages,
            queries: AtomicUsize::new(0),
            argument_accesses: AtomicUsize::new(0),
            resident: AtomicUsize::new(3 * PAGE_SIZE as usize),
        });
        let mut p = process();
        p.memory = Memory::new(trames_memory::ADDRESS_LIMIT as usize);
        p.memory.map(0x200000, 1 << 21, Permissions::RW).unwrap();
        let mut registry = trames_memory::parallel::Registry::default();
        registry.use_hardware();
        p.memory.prepare_hardware().unwrap();
        let mut view = p.memory.parallel_view(&mut registry).unwrap();
        view.enable_hardware();
        // SAFETY: only this test's hardware-mode View can export the fresh range.
        unsafe { view.export_hardware_range(0x200000, || Ok(range.clone())) }
            .unwrap()
            .unwrap();
        drop(view);
        p.linux.arguments = vec![b"probe".to_vec()];
        p.linux.argument_pointers = vec![0x200000];
        let mut k = kernel();
        for id in 2..=13 {
            let mut peer = process();
            peer.memory = p.memory.share();
            peer.linux.arguments = p.linux.arguments.clone();
            peer.linux.argument_pointers = p.linux.argument_pointers.clone();
            k.processes.insert(id, peer);
        }
        // A dead leader may retain the old VM id with a different empty owner.
        // It must neither hide real peers' residency nor add to used memory.
        let mut zombie = process();
        zombie.state = State::Zombie(0);
        k.processes.insert(14, zombie);
        for (iteration, pages) in [(1, 3), (2, 5)] {
            range
                .resident
                .store(pages * PAGE_SIZE as usize, Ordering::Relaxed);
            k.refresh_proc(1, &mut p, None);
            assert_eq!(
                range.queries.load(Ordering::Relaxed),
                iteration,
                "one host observation per owner, independent of thread count"
            );
            for id in 1..=13 {
                let fd = p
                    .linux
                    .vfs
                    .open_at(-100, format!("/proc/{id}/statm").as_bytes(), 0, 0)
                    .unwrap();
                let text = String::from_utf8(p.linux.vfs.read(fd, 128).unwrap()).unwrap();
                assert_eq!(text.split_whitespace().nth(1).unwrap(), pages.to_string());
                p.linux.vfs.close(fd).unwrap();
            }
        }
        assert_eq!(k.other_memory(u64::MAX), 5 * PAGE_SIZE as usize);
        assert_eq!(
            range.queries.load(Ordering::Relaxed),
            3,
            "aggregate accounting also queries a shared mm only once"
        );
        p.memory.map(0x1000, PAGE_SIZE, Permissions::RW).unwrap();
        let before_arguments = range.argument_accesses.load(Ordering::Relaxed);
        let mut io = trames_linux::CapturedOutput::default();
        for path in [
            b"/proc/sys/kernel/random/uuid".as_slice(),
            b"/proc/sys/kernel/random/trames-absent",
            b"/proc/cpuinfo",
            b"/proc/self/maps",
        ] {
            let mut name = path.to_vec();
            name.push(0);
            p.memory.write(0x1000, &name).unwrap();
            k.call(
                1,
                &mut p,
                56,
                [(-100i64) as u64, 0x1000, 0, 0, 0, 0],
                &mut io,
            );
            let fd = p.cpu.x(0);
            if fd < 256 {
                k.call(1, &mut p, 63, [fd, 0x1100, 128, 0, 0, 0], &mut io);
                k.call(1, &mut p, 57, [fd, 0, 0, 0, 0, 0], &mut io);
            } else {
                assert_eq!(path, b"/proc/sys/kernel/random/trames-absent");
                assert_eq!(fd, error(Errno(2)));
            }
            assert_eq!(
                range.queries.load(Ordering::Relaxed),
                3,
                "independent endpoints and maps cannot observe unrelated residency"
            );
            assert_eq!(
                range.argument_accesses.load(Ordering::Relaxed),
                before_arguments,
                "proc metadata must not borrow every task's argv pages"
            );
        }
        p.memory.write(0x1000, b"/proc/self/statm\0").unwrap();
        range
            .resident
            .store(7 * PAGE_SIZE as usize, Ordering::Relaxed);
        k.call(
            1,
            &mut p,
            56,
            [(-100i64) as u64, 0x1000, 0, 0, 0, 0],
            &mut io,
        );
        let fd = p.cpu.x(0);
        assert!(fd < 256);
        k.call(1, &mut p, 63, [fd, 0x1100, 128, 0, 0, 0], &mut io);
        let len = p.cpu.x(0) as usize;
        let mut bytes = vec![0; len];
        p.memory.read(0x1100, &mut bytes).unwrap();
        assert_eq!(
            String::from_utf8(bytes)
                .unwrap()
                .split_whitespace()
                .nth(1)
                .unwrap(),
            "8",
            "a real memory observation refreshes live RSS, including the control page"
        );
        assert_eq!(range.queries.load(Ordering::Relaxed), 5);
    }

    #[test]
    fn unix_stream_recvmsg_accepts_a_large_receive_capacity() {
        let mut k = kernel();
        let mut p = process();
        let [sender, receiver] = p.linux.vfs.socketpair(1, 1, 0).unwrap();
        p.memory.map(0x10000, 2 << 20, Permissions::RW).unwrap();
        p.memory.write(0x2000, b"x").unwrap();
        let mut io = trames_linux::CapturedOutput::default();
        k.call(1, &mut p, 206, [sender as u64, 0x2000, 1, 0, 0, 0], &mut io);
        assert_eq!(p.cpu.x(0), 1);
        let mut header = [0; 56];
        header[16..24].copy_from_slice(&0x3100u64.to_le_bytes());
        header[24..32].copy_from_slice(&1u64.to_le_bytes());
        p.memory.write(0x3000, &header).unwrap();
        write_u64(&mut p.memory, 0x3100, 0x10000).unwrap();
        write_u64(&mut p.memory, 0x3108, 2 << 20).unwrap();
        k.call(
            1,
            &mut p,
            212,
            [receiver as u64, 0x3000, 0, 0, 0, 0],
            &mut io,
        );
        assert_eq!(
            p.cpu.x(0),
            1,
            "a receive capacity is not a packet size; stream reads may complete short"
        );
        assert_eq!(p.memory.read_array::<1>(0x10000).unwrap(), *b"x");
        k.call(1, &mut p, 206, [sender as u64, 0x2000, 1, 0, 0, 0], &mut io);
        assert_eq!(p.cpu.x(0), 1);
        write_u64(&mut p.memory, 0x3108, u64::MAX).unwrap();
        k.call(
            1,
            &mut p,
            212,
            [receiver as u64, 0x3000, 0, 0, 0, 0],
            &mut io,
        );
        assert_eq!(p.cpu.x(0), error(Errno(22)));
        write_u64(&mut p.memory, 0x3108, 2 << 20).unwrap();
        k.call(
            1,
            &mut p,
            212,
            [receiver as u64, 0x3000, 0, 0, 0, 0],
            &mut io,
        );
        assert_eq!(
            p.cpu.x(0),
            1,
            "invalid iovecs must not consume the queued byte"
        );
    }

    #[test]
    fn proc_image_bodies_read_original_live_spans_and_updated_environment() {
        let mut k = kernel();
        let mut p = process();
        p.memory.set_image_ranges(trames_memory::ImageRanges {
            executable: Default::default(),
            start_stack: 0,
            arguments: (0x2000, 0x2008),
            environment: (0x2008, 0x200e),
        });
        p.memory.write(0x2000, b"one\0two\0X=old\0").unwrap();
        p.linux.arguments = vec![b"stale host argv".to_vec()];
        p.linux.environment = vec![b"STALE=host vector".to_vec()];
        p.linux.argument_pointers = vec![0x3000];
        let mut io = trames_linux::CapturedOutput::default();
        let mut read = |p: &mut Process, path: &[u8], mutate: Option<(u64, &[u8])>| {
            let mut name = path.to_vec();
            name.push(0);
            p.memory.write(0x1000, &name).unwrap();
            k.call(1, p, 56, [(-100i64) as u64, 0x1000, 0, 0, 0, 0], &mut io);
            let fd = p.cpu.x(0);
            assert!(fd < 256);
            if let Some((at, bytes)) = mutate {
                p.memory.write(at, bytes).unwrap();
            }
            k.call(1, p, 63, [fd, 0x1100, 128, 0, 0, 0], &mut io);
            let count = p.cpu.x(0) as usize;
            assert!(count <= 128);
            let mut bytes = vec![0; count];
            p.memory.read(0x1100, &mut bytes).unwrap();
            k.call(1, p, 57, [fd, 0, 0, 0, 0, 0], &mut io);
            bytes
        };
        assert_eq!(read(&mut p, b"/proc/self/cmdline", None), b"one\0two\0");
        assert_eq!(
            read(&mut p, b"/proc/self/environ", Some((0x2008, b"X=new\0"))),
            b"X=new\0"
        );
        assert_eq!(
            read(
                &mut p,
                b"/proc/self/cmdline",
                Some((0x2000, b"long title\0"))
            ),
            b"long title\0"
        );
    }
    #[test]
    fn cmdline_observations_keep_live_bytes_through_aliases_and_unseen_pids() {
        fn read(
            k: &mut Kernel,
            p: &mut Process,
            path: &[u8],
            after_open: Option<&[u8]>,
        ) -> Vec<u8> {
            let mut name = path.to_vec();
            name.push(0);
            p.memory.write(0x1000, &name).unwrap();
            let mut io = trames_linux::CapturedOutput::default();
            k.call(1, p, 56, [(-100i64) as u64, 0x1000, 0, 0, 0, 0], &mut io);
            let fd = p.cpu.x(0);
            assert!(fd < 256, "proc open {path:?}: {fd}");
            if let Some(value) = after_open {
                p.memory.write(0x2000, value).unwrap();
            }
            k.call(1, p, 63, [fd, 0x1100, 128, 0, 0, 0], &mut io);
            let len = p.cpu.x(0) as usize;
            assert!(len <= 128);
            let mut bytes = vec![0; len];
            p.memory.read(0x1100, &mut bytes).unwrap();
            k.call(1, p, 57, [fd, 0, 0, 0, 0, 0], &mut io);
            bytes
        }
        let mut k = kernel();
        let mut p = process();
        p.linux.arguments = vec![b"before".to_vec()];
        p.linux.argument_pointers = vec![0x2000];
        p.memory.write(0x2000, b"before\0").unwrap();
        k.refresh_proc(1, &mut p, None);
        p.linux
            .vfs
            .symlink_at(b"/proc/self/cmdline", AT_FDCWD, b"/argv-alias")
            .unwrap();
        p.memory.write(0x2000, b"first\0").unwrap();
        assert_eq!(
            read(&mut k, &mut p, b"/proc/self/cmdline", None),
            b"first\0"
        );
        p.memory.write(0x2000, b"second\0").unwrap();
        assert_eq!(
            read(&mut k, &mut p, b"/argv-alias", Some(b"third\0")),
            b"third\0"
        );
        p.memory.write(0x1000, b"/proc/self/cmdline\0").unwrap();
        let mut io = trames_linux::CapturedOutput::default();
        k.call(
            1,
            &mut p,
            56,
            [(-100i64) as u64, 0x1000, 0, 0, 0, 0],
            &mut io,
        );
        let fd = p.cpu.x(0);
        assert!(fd < 256);
        p.memory.write(0x2000, b"fourth\0").unwrap();
        assert_eq!(
            read(
                &mut k,
                &mut p,
                format!("/proc/self/fd/{fd}").as_bytes(),
                None
            ),
            b"fourth\0"
        );
        k.call(1, &mut p, 57, [fd, 0, 0, 0, 0, 0], &mut io);
        let mut child = process();
        child.tgid = 2;
        child.linux.arguments = vec![b"before".to_vec()];
        child.linux.argument_pointers = vec![0x2000];
        child.memory.write(0x2000, b"child\0").unwrap();
        k.processes.insert(2, child);
        assert_eq!(read(&mut k, &mut p, b"/proc/2/cmdline", None), b"child\0");
    }

    #[test]
    fn private_epoch_admission_counts_real_vm_roots_and_external_aliases() {
        let mut k = kernel();
        let mut p = process();
        let mut peer = p.fork();
        peer.memory = p.memory.share();
        peer.state = State::Blocked(98, [0; 6]);
        k.processes.insert(1, p);
        k.processes.insert(2, peer);
        k.processes.insert(3, process());
        let prepare = |k: &mut Kernel, ids: &[u32]| {
            let chosen = ids
                .iter()
                .enumerate()
                .map(|(slot, &id)| (id, slot))
                .collect::<Vec<_>>();
            k.prepare_parallel_views(&chosen).unwrap()
        };
        let mut views = prepare(&mut k, &[1, 3]);
        k.admit_private_views(&mut views);
        assert!(views.iter().all(|(_, _, v)| v.exclusive_private_enabled()));
        drop(views);
        let mut views = prepare(&mut k, &[1, 2]);
        k.admit_private_views(&mut views);
        assert!(views.iter().all(|(_, _, v)| !v.exclusive_private_enabled()));
        assert!(views.iter().all(|(_, _, v)| v.readonly_private_enabled()));
        assert!(k.parallel_memory.metrics.cache_hits > 0);
        drop(views);
        // A safe host callback could retain this alias and access it during an
        // unrelated VM's output. Its presence must disable the private fast path.
        let external = k.processes.get_mut(&1).unwrap().memory.share();
        let mut views = prepare(&mut k, &[1, 2]);
        k.admit_private_views(&mut views);
        assert!(views.iter().all(|(_, _, v)| !v.readonly_private_enabled()));
        drop(views);
        // A zombie may retain vm_id while its memory has already been retired.
        // Counting only vm_id would accidentally substitute it for `external`.
        k.processes.get_mut(&2).unwrap().memory = Memory::default();
        let mut views = prepare(&mut k, &[1, 3]);
        k.admit_private_views(&mut views);
        assert!(!views[0].2.exclusive_private_enabled());
        assert!(views[1].2.exclusive_private_enabled());
        drop(views);
        drop(external);
        // Surviving external Views also block admission, even with no extra
        // coordinator Memory wrapper.
        let mut views = prepare(&mut k, &[1, 3]);
        let external = views[0].2.clone();
        k.admit_private_views(&mut views);
        assert!(!views[0].2.exclusive_private_enabled());
        drop(external);
        drop(views);
    }
    #[test]
    fn independent_fork_workers_use_private_memory_without_merging_writes() {
        let mut p = process();
        // ldaddal x1,x3,[x0]; subs x2,x2,#1; b.ne -8; exit(0).
        for (i, word) in [
            0xf8e10003u32,
            0xf1000442,
            0x54ffffc1,
            0xd2800020, // stdout
            0xd2900001, // counter address 0x8000
            0xd2800102, // eight bytes
            0xd2800808, // write
            0xd4000001,
            0xd2800ba8,
            0xd2800000,
            0xd4000001,
        ]
        .into_iter()
        .enumerate()
        {
            p.memory
                .write(0x4000 + i as u64 * 4, &word.to_le_bytes())
                .unwrap();
        }
        p.memory
            .protect(0x4000, PAGE_SIZE, Permissions::RX)
            .unwrap();
        p.cpu.set_x(0, 0x8000);
        p.cpu.set_x(1, 1);
        p.cpu.set_x(2, 50000);
        p.signals.io.scheduling.set_affinity(3);
        let mut peer = p.fork();
        peer.vm_id = 2;
        peer.tgid = 2;
        peer.family.set_parent(1);
        p.memory
            .protect(0x4000, PAGE_SIZE, Permissions::RW)
            .unwrap();
        for (i, word) in [
            0xd2800040u32,
            0xd2800001,
            0xd2800002,
            0xd2800003,
            0xd2802088,
            0xd4000001,
            0xd2800ba8,
            0xd2800000,
            0xd4000001,
        ]
        .into_iter()
        .enumerate()
        {
            p.memory
                .write_array(0x4020 + i as u64 * 4, word.to_le_bytes())
                .unwrap();
        }
        p.memory
            .protect(0x4000, PAGE_SIZE, Permissions::RX)
            .unwrap();
        let mut k = kernel();
        k.cpu_count = 2;
        k.workers = crate::workers::Pool::new(2);
        k.per_cpu = vec![Duration::ZERO; 2];
        k.task_ids = Arc::new(trames_kernel::task::Ids::from_next(3));
        k.processes.insert(1, p);
        k.processes.insert(2, peer);
        let mut output = trames_linux::CapturedOutput::default();
        let exit = k.drive(&mut output, 400000).unwrap();
        assert_eq!(exit.code, 0);
        assert_eq!(exit.instructions, 300022);
        assert_eq!(output.stdout.len(), 16);
        for bytes in output.stdout.snapshot().chunks_exact(8) {
            assert_eq!(u64::from_le_bytes(bytes.try_into().unwrap()), 50000);
        }
        assert_eq!(k.processes.read(&1).memory.read_u64(0x8000).unwrap(), 50000);
        assert!(k.parallel_memory.metrics.exclusive_private_views >= 2);
    }
    #[test]
    fn native_workers_execute_shared_atomic_guest_loops_and_account_the_budget() {
        let mut p = process();
        p.memory = Memory::default();
        p.memory
            .map(
                0x4000,
                trames_memory::PAGE_SIZE,
                trames_memory::Permissions::RW,
            )
            .unwrap();
        p.memory
            .map(
                0x8000,
                trames_memory::PAGE_SIZE,
                trames_memory::Permissions::RW,
            )
            .unwrap();
        // ldaddal x1,x3,[x0]; subs x2,x2,#1; b.ne -8; exit(0).
        let code = [
            0xf8e10003u32,
            0xf1000442,
            0x54ffffc1,
            0xd2800ba8,
            0xd2800000,
            0xd4000001,
        ];
        for (i, word) in code.iter().enumerate() {
            p.memory
                .write(0x4000 + i as u64 * 4, &word.to_le_bytes())
                .unwrap();
        }
        p.memory
            .protect(
                0x4000,
                trames_memory::PAGE_SIZE,
                trames_memory::Permissions::RX,
            )
            .unwrap();
        p.cpu = Cpu::new(0x4000, 0);
        p.cpu.set_x(0, 0x8000);
        p.cpu.set_x(1, 1);
        p.cpu.set_x(2, 50000);
        p.signals.io.scheduling.set_affinity(3);
        let mut k = kernel();
        k.cpu_count = 2;
        k.workers = crate::workers::Pool::new(2);
        k.per_cpu = vec![Duration::ZERO; 2];
        let mut output = trames_linux::CapturedOutput::default();
        k.syscall(1, &mut p, 220, [0x10b00, 0, 0, 0, 0, 0], &mut output)
            .unwrap();
        k.processes.get_mut(&2).unwrap().cpu.set_x(0, 0x8000);
        k.processes.insert(1, p);
        let exit = k
            .drive(&mut trames_linux::CapturedOutput::default(), 400000)
            .unwrap();
        assert_eq!(exit.code, 0);
        assert_eq!(
            k.processes.read(&1).memory.read_u64(0x8000).unwrap(),
            100000
        );
        assert_eq!(exit.instructions, 300006);
        assert!(k.parallel_rounds > 0);
        assert!(k.parallel_memory.metrics.readonly_private_views > 0);
        // Without a startup barrier the host may schedule these finite tasks
        // consecutively. Real SMP publication fixtures require overlapping work.
        assert!(k.workers.peak.load(std::sync::atomic::Ordering::Relaxed) > 0);
    }
    fn spinning_peers() -> Kernel {
        let mut p = process();
        // add x0,x0,#1; b -4. No guest syscall can bring these CPUs back.
        for (i, word) in [0x91000400u32, 0x17ffffff].into_iter().enumerate() {
            p.memory
                .write(0x4000 + i as u64 * 4, &word.to_le_bytes())
                .unwrap();
        }
        p.memory
            .protect(
                0x4000,
                trames_memory::PAGE_SIZE,
                trames_memory::Permissions::RX,
            )
            .unwrap();
        p.signals.io.scheduling.set_affinity(3);
        let mut peer = p.fork();
        peer.memory = p.memory.share();
        peer.family.set_parent(1);
        let mut k = kernel();
        k.cpu_count = 2;
        k.workers = crate::workers::Pool::new(2);
        k.per_cpu = vec![Duration::ZERO; 2];
        k.processes.insert(1, p);
        k.processes.insert(2, peer);
        k
    }
    fn captured_task(
        k: &mut Kernel,
        control: &Arc<crate::workers::Control>,
    ) -> Box<crate::run_queue::Job<Cpu>> {
        k.publish_io_tasks(None);
        let (_, _, view) = k.prepare_parallel_views(&[(1, 0)]).unwrap().pop().unwrap();
        k.capture_worker(
            1,
            view,
            control,
            &mut Default::default(),
            &mut Default::default(),
            &mut Default::default(),
        )
    }
    #[test]
    fn original_task_survives_projection_removal_without_locking_cpu_execution() {
        let mut k = spinning_peers();
        let original = k.processes.handle(&1).unwrap();
        let memory = original.read().memory.coordinator_ownership();
        let pointer = {
            let task = original.read();
            (&*task) as *const Process as usize
        };
        let control = Arc::new(crate::workers::Control::new(20_000));
        let job = captured_task(&mut k, &control);
        drop(k.processes.remove(&1));
        assert_eq!(original.read().memory.coordinator_ownership(), memory);
        // A real worker must finish its CPU/View budget while the original
        // body is locked elsewhere. No scheduler wait or timing guess is used.
        let custody = original.write();
        k.workers.ensure(0).unwrap();
        k.workers.dispatch(0, job.work).unwrap();
        let done = k
            .workers
            .complete_timeout(Duration::from_secs(2))
            .unwrap()
            .expect("CPU cannot wait for task-body custody");
        assert_eq!(done.instructions, 20_000);
        assert_eq!(done.cpu.x(0), 10_000);
        drop(custody);
        assert_eq!(
            (&*done.task.as_ref().unwrap().read()) as *const Process as usize,
            pointer
        );
        k.adopt_worker_return(done, true);
        assert_eq!(original.read().cpu.x(0), 10_000);
        assert_eq!(original.read().memory.coordinator_ownership(), memory);
        // Reinsertion retains the same task, not an extracted/reboxed copy.
        k.processes.insert(1, original.write());
        assert_eq!((&*k.processes.read(&1)) as *const Process as usize, pointer);
    }
    #[test]
    fn queued_task_retains_original_resources_through_checkpoint_and_cancellation() {
        for parked in [false, true] {
            let mut k = spinning_peers();
            let original = k.processes.handle(&1).unwrap();
            let memory = original.read().memory.coordinator_ownership();
            let [reader, writer] = original.write().linux.vfs.pipe(0).unwrap();
            let ofd = original
                .read()
                .linux
                .vfs
                .retain_uring_fd(writer)
                .unwrap()
                .ofd_identity();
            let control = Arc::new(crate::workers::Control::new(100));
            let epoch = crate::run_queue::Epoch::new(control.clone());
            let mut job = captured_task(&mut k, &control);
            if parked {
                job.waiting = Some(crate::run_queue::WaitState::Sleep {
                    deadline: Instant::now() + Duration::from_secs(60),
                    remaining: 0,
                });
            }
            epoch.add(job);
            drop(k.processes.remove(&1));
            if !parked {
                let mut job = epoch.take(0).unwrap();
                job.work.cpu.set_x(8, 220);
                epoch.checkpoint(job, SliceOutcome::Syscall { instructions: 1 });
                let checkpoint = epoch.take_checkpoint().unwrap();
                assert_eq!(checkpoint.jobs.len(), 1);
                epoch.restore_checkpoint(checkpoint, false);
            }
            epoch.stop();
            let mut done = epoch.drain();
            assert_eq!(done.len(), 1);
            let retained = done[0].task.as_ref().unwrap().clone();
            drop(original);
            // The queue owns the original body through both a parked wait and
            // a VM checkpoint. Cancellation returns it after dropping the View.
            assert!(retained.read().memory.parallel_views_quiescent());
            assert_eq!(retained.read().memory.coordinator_ownership(), memory);
            assert!(
                retained
                    .read()
                    .linux
                    .vfs
                    .retain_uring_fd(writer)
                    .unwrap()
                    .ofd_identity()
                    == ofd
            );
            retained
                .write()
                .linux
                .vfs
                .write(writer, b"retained")
                .unwrap();
            assert_eq!(
                retained.write().linux.vfs.read(reader, 8).unwrap(),
                b"retained"
            );
            k.adopt_worker_return(done.pop().unwrap(), true);
        }
    }
    #[test]
    fn original_birth_and_dispatch_feed_the_existing_queue_without_a_kernel() {
        let mut k = spinning_peers();
        k.publish_io_tasks(None);
        let birth = birth::Birth::capture(&k);
        let dispatch = dispatch::Dispatch::capture(&k);
        let directory = k.processes.directory();
        let parent = k.processes.handle(&1).unwrap();
        let mut registry = k.parallel_memory.share();
        // Keep the actual session executors alive while removing the Kernel
        // and its entire task table. No replacement resource service is made.
        let mut workers = std::mem::replace(&mut k.workers, crate::workers::Pool::new(0));
        let control = Arc::new(crate::workers::Control::new(20_000));
        let epoch = crate::run_queue::Epoch::with_events(control.clone(), workers.events(), true);
        drop(k);
        let (epoch, child_id, child) = std::thread::spawn(move || {
            let child = birth
                .clone_task(1, &mut parent.write(), [17, 0, 0, 0, 0, 0])
                .unwrap();
            let child_id = child.id;
            assert_eq!(child.publish(&directory), Some(child_id as u64));
            let child = directory.handle(&child_id).expect("source-published task");
            let (_, _, view) = dispatch::prepare_views(
                &directory,
                &mut registry,
                &[(child_id, 0)],
                true,
                &mut None,
            )
            .unwrap()
            .pop()
            .unwrap();
            let job = dispatch.job(
                (child_id, child.clone()),
                view,
                &control,
                &mut Default::default(),
                &mut Default::default(),
                &mut Default::default(),
            );
            epoch.add(job);
            (epoch, child_id, child)
        })
        .join()
        .unwrap();
        workers.ensure(0).unwrap();
        workers.launch(0, epoch.clone()).unwrap();
        assert!(matches!(
            workers.event_timeout(Duration::from_secs(2)).unwrap(),
            Some(crate::workers::Event::EpochStopped(0))
        ));
        let mut results = epoch.drain();
        assert_eq!(results.len(), 1);
        let done = results.pop().unwrap();
        assert_eq!(done.pid, child_id);
        assert_eq!(done.instructions, 20_000);
        assert_eq!(done.cpu.x(0), 10_000);
        assert!(child.read().memory.parallel_views_quiescent());
        assert_eq!(child.read().memory.coordinator_ownership().1, 1);
        assert!(Arc::ptr_eq(
            &child.read().signals.presence,
            &done.task.as_ref().unwrap().read().signals.presence
        ));
    }
    #[test]
    fn lifecycle_custody_parks_original_checkpoint_and_leaves_other_jobs_dispatchable() {
        for memory in [false, true] {
            for cancel in [false, true] {
                let mut k = spinning_peers();
                let foreign = k.processes.read(&1).fork();
                k.processes.insert(4, foreign);
                k.task_ids = Arc::new(trames_kernel::task::Ids::from_next(5));
                k.publish_io_tasks(None);
                let control = Arc::new(crate::workers::Control::new(100_000));
                let epoch =
                    crate::run_queue::Epoch::with_events(control.clone(), k.workers.events(), true);
                let views = k.prepare_parallel_views(&[(1, 0), (4, 0)]).unwrap();
                for (id, _, view) in views {
                    epoch.add(k.capture_worker(
                        id,
                        view,
                        &control,
                        &mut Default::default(),
                        &mut Default::default(),
                        &mut Default::default(),
                    ));
                }
                let mut caller = epoch.take(0).unwrap();
                assert_eq!(caller.work.pid, 1);
                caller.work.cpu.set_x(8, 220);
                for (index, value) in [17, 0, 0, 0, 0, 0].into_iter().enumerate() {
                    caller.work.cpu.set_x(index, value);
                }
                let original = caller.work.task.as_ref().unwrap().clone();
                let pointer = {
                    let task = original.read();
                    (&*task) as *const Process as usize
                };
                epoch.checkpoint(caller, SliceOutcome::Syscall { instructions: 0 });
                let checkpoint = epoch.take_checkpoint().unwrap();
                let blocker = k.processes.handle(&if memory { 2 } else { 1 }).unwrap();
                let (started, held) = std::sync::mpsc::channel();
                let (release, released) = std::sync::mpsc::channel();
                let holder = std::thread::spawn(move || {
                    if memory {
                        let permit = blocker.read().memory.try_admit().unwrap();
                        started.send(()).unwrap();
                        released.recv_timeout(Duration::from_secs(5)).unwrap();
                        drop(permit);
                    } else {
                        let permit = blocker.write();
                        started.send(()).unwrap();
                        released.recv_timeout(Duration::from_secs(5)).unwrap();
                        drop(permit);
                    }
                });
                held.recv_timeout(Duration::from_secs(5)).unwrap();
                assert!(k
                    .vm_checkpoint(
                        &epoch,
                        checkpoint,
                        &mut trames_linux::CapturedOutput::default(),
                        &mut Vec::new()
                    )
                    .unwrap());
                assert_eq!(
                    k.vm_checkpoint_groups, 0,
                    "busy custody performs no syscall effects"
                );
                assert!(
                    epoch.take_checkpoint().is_none(),
                    "no polling retry without a resource wake"
                );
                let foreign = epoch.take(0).unwrap();
                assert_eq!(
                    foreign.work.pid, 4,
                    "the same executor slot can dispatch unrelated work"
                );
                epoch.park(foreign, Some(crate::run_queue::WaitState::OwnerEvent));
                if cancel {
                    epoch.stop();
                    let done = epoch.drain();
                    assert_eq!(done.len(), 2);
                    assert!(done.iter().any(|done| done.pid == 1
                        && matches!(done.outcome, Some(SliceOutcome::Syscall { .. }))));
                }
                release.send(()).unwrap();
                holder.join().unwrap();
                if !cancel {
                    let checkpoint = epoch
                        .take_checkpoint()
                        .expect("original resource release wakes checkpoint");
                    assert_eq!(
                        (&*checkpoint.jobs[0].work.task.as_ref().unwrap().read()) as *const Process
                            as usize,
                        pointer
                    );
                    assert!(k
                        .vm_checkpoint(
                            &epoch,
                            checkpoint,
                            &mut trames_linux::CapturedOutput::default(),
                            &mut Vec::new()
                        )
                        .unwrap());
                    assert_eq!(k.vm_checkpoint_groups, 1);
                    assert_eq!(
                        epoch.member_ids().len(),
                        3,
                        "one child, never a replayed clone"
                    );
                    epoch.stop();
                    assert_eq!(epoch.drain().len(), 3);
                }
                assert!(original.read().memory.parallel_views_quiescent());
            }
        }
    }
    #[test]
    fn pure_queries_run_on_source_with_blocked_peers() {
        struct Polls(usize);
        impl GuestOutput for Polls {
            fn poll_host(&mut self, _: &trames_vfs::Vfs) -> std::io::Result<HostState> {
                self.0 += 1;
                Ok(HostState::Running)
            }
            fn source_console(&mut self) -> std::sync::Arc<dyn trames_vfs::ConsoleIo> {
                std::sync::Arc::new(trames_vfs::CapturedConsole::default())
            }

            fn write(&mut self, _: OutputFd, bytes: &[u8]) -> std::io::Result<usize> {
                Ok(bytes.len())
            }
        }
        let mut p = process();
        for (i, word) in [0xd4000001u32, 0x17ffffff].into_iter().enumerate() {
            p.memory
                .write_array(0x4000 + 4 * i as u64, word.to_le_bytes())
                .unwrap();
        }
        p.memory
            .protect(
                0x4000,
                trames_memory::PAGE_SIZE,
                trames_memory::Permissions::RX,
            )
            .unwrap();
        p.cpu = Cpu::new(0x4000, 0);
        p.cpu.set_x(8, 172);
        let mut peer = p.fork();
        peer.state = State::Sleep(Instant::now() + Duration::from_secs(86400), 0);
        let mut k = kernel();
        k.processes.insert(1, p);
        k.processes.insert(2, peer);
        let mut io = Polls(0);
        assert!(matches!(
            k.drive(&mut io, 1000),
            Err(RuntimeError::BudgetExceeded(1000))
        ));
        assert_eq!(k.instructions, 1000);
        assert_eq!(k.processes.read(&1).cpu.x(0), 1);
        assert_eq!(k.syscalls, 500);
        assert!(
            io.0 < 64,
            "pure queries repeatedly rescanned blocked peers: {}",
            io.0
        );
    }
    #[test]
    fn futex_ready_tickets_do_not_wake_a_reused_pid_or_timeout_a_woken_task() {
        let mut k = kernel();
        let mut p = process();
        let old = k
            .futexes
            .wait((0, 7, 0x1000), 1, 1, || Ok::<_, ()>(()))
            .unwrap();
        p.state = State::Futex {
            wait: old,
            deadline: None,
        };
        k.processes.insert(1, p);
        assert_eq!(k.futexes.wake((0, 7, 0x1000), 1, 1), 1);
        let new = k
            .futexes
            .wait((0, 7, 0x1000), 1, 1, || Ok::<_, ()>(()))
            .unwrap();
        k.processes.get_mut(&1).unwrap().state = State::Futex {
            wait: new.clone(),
            deadline: None,
        };
        assert!(!k.resume_futex_ready());
        assert!(matches!(k.processes.read(&1).state, State::Futex { .. }));
        assert!(!new.woken());
        assert_eq!(k.futexes.wake((0, 7, 0x1000), 1, 1), 1);
        let mut p = k.processes.remove(&1).unwrap();
        p.state = State::Futex {
            wait: new,
            deadline: Some(Instant::now()),
        };
        assert!(k.resume_event(&mut p));
        assert_eq!(p.cpu.x(0), 0); // completed wake wins over the later timeout
        k.processes.insert(1, p);
        assert!(!k.resume_futex_ready());
    }
    #[test]
    fn futex_signal_cancels_registration_and_stopped_exit_cannot_leave_a_waiter() {
        let mut k = kernel();
        let mut p = process();
        assert_eq!(
            k.event_call(1, &mut p, 98, [0x1000, 128, 0, 0, 0, 0]),
            Ok(None)
        );
        let checkpoint = p.state.clone();
        p.signals.actions.set_handler(10, 0x5000);
        Kernel::queue_one(1, &mut p, 10, 1);
        assert!(k.deliver(1, &mut p).unwrap());
        assert_eq!(k.futexes.wake((0, 1, 0x1000), 1, u32::MAX), 0);
        drop(checkpoint);
        let mut stopped = process();
        assert_eq!(
            k.event_call(2, &mut stopped, 98, [0x1000, 128, 0, 0, 0, 0]),
            Ok(None)
        );
        Kernel::queue_one(2, &mut stopped, 19, 1);
        assert!(k.deliver(2, &mut stopped).unwrap());
        assert!(stopped.stopped());
        let checkpoint = stopped.state.clone();
        k.exit_one(2, &mut stopped, 9);
        assert!(matches!(stopped.state, State::Zombie(9)));
        assert_eq!(k.futexes.wake((0, 1, 0x1000), 1, u32::MAX), 0);
        drop(checkpoint);
    }
    #[test]
    fn futex_requeue_retains_stopped_registration_and_deadline_until_continue() {
        let mut k = kernel();
        let mut waiter = process();
        let mut caller = process();
        let deadline = Instant::now() + Duration::from_secs(60);
        let wait = k
            .futexes
            .wait((0, 1, 0x1000), 2, 2, || Ok::<_, ()>(()))
            .unwrap();
        waiter.state = State::Futex {
            wait,
            deadline: Some(deadline),
        };
        Kernel::queue_one(2, &mut waiter, 19, 1);
        assert!(k.deliver(2, &mut waiter).unwrap());
        k.processes.insert(2, waiter);
        // CMP_REQUEUE moves the stopped task too; no process-wide scan.
        assert_eq!(
            k.event_call(1, &mut caller, 98, [0x1000, 132, 0, 1, 0x2000, 0]),
            Ok(Some(1))
        );
        assert_eq!(k.futexes.wake((0, 1, 0x1000), 1, 2), 0);
        assert_eq!(k.futexes.wake((0, 1, 0x2000), 1, 1), 0);
        assert_eq!(k.futexes.wake((0, 1, 0x2000), 1, 2), 1);
        assert!(!k.resume_futex_ready());
        let mut p = k.processes.remove(&2).unwrap();
        assert!(matches!(p.state, State::Futex { deadline: Some(d), .. } if d == deadline));
        Kernel::queue_one(2, &mut p, 18, 1);
        assert!(k.resume_event(&mut p));
        assert!(matches!(p.state, State::Ready));
        assert_eq!(p.cpu.x(0), 0);
    }
    #[test]
    fn continuous_peers_cancel_at_control_checkpoints_and_commit_the_exact_budget() {
        struct CancelAfterProgress(Option<Arc<trames_memory::SharedPage>>, Instant);
        impl GuestOutput for CancelAfterProgress {
            fn host_interest(&mut self, wait: &mut trames_linux::HostWait) -> std::io::Result<()> {
                wait.until(if self.0.is_some() {
                    Instant::now() + Duration::from_millis(1)
                } else {
                    self.1
                });
                Ok(())
            }
            fn poll_host(&mut self, _: &trames_vfs::Vfs) -> std::io::Result<HostState> {
                let progressed = self.0.as_ref().is_some_and(|page| {
                    page.with_read(0, 8, |bytes| {
                        u64::from_le_bytes(bytes.try_into().unwrap()) != 0
                    })
                });
                Ok(HostState::from_cancelled(
                    progressed || Instant::now() >= self.1,
                ))
            }
            fn source_console(&mut self) -> std::sync::Arc<dyn trames_vfs::ConsoleIo> {
                std::sync::Arc::new(trames_vfs::CapturedConsole::default())
            }

            fn write(&mut self, _: OutputFd, bytes: &[u8]) -> std::io::Result<usize> {
                Ok(bytes.len())
            }
        }
        let mut k = spinning_peers();
        let progress = {
            let mut p = k.processes.get_mut(&1).unwrap();
            let progress = progress_page(&mut p);
            p.memory
                .protect(0x4000, PAGE_SIZE, Permissions::RW)
                .unwrap();
            for (i, word) in [0x91000400u32, 0xf9000020, 0x17fffffe]
                .into_iter()
                .enumerate()
            {
                p.memory
                    .write_array(0x4000 + i as u64 * 4, word.to_le_bytes())
                    .unwrap();
            }
            p.memory
                .protect(0x4000, PAGE_SIZE, Permissions::RX)
                .unwrap();
            progress
        };
        for pid in [1, 2] {
            k.processes.get_mut(&pid).unwrap().cpu.set_x(1, 0x1000);
        }
        assert!(matches!(
            k.drive(
                &mut CancelAfterProgress(Some(progress), Instant::now() + Duration::from_secs(5)),
                u64::MAX
            ),
            Err(RuntimeError::Cancelled)
        ));
        assert!(k.instructions > 0);
        assert!(k.worker_chunks > 0);
        for limit in [1, 17, 65_539] {
            eprintln!("checking continuous source budget {limit}");
            let mut k = spinning_peers();
            let began = Instant::now();
            let watchdog = began + Duration::from_secs(5);
            assert!(
                matches!(k.drive(&mut CancelAfterProgress(None, watchdog), limit), Err(RuntimeError::BudgetExceeded(n)) if n == limit)
            );
            assert!(
                Instant::now() < watchdog,
                "budget {limit} missed its completion wake"
            );
            assert_eq!(k.instructions, limit);
            assert_eq!(
                k.processes.values().map(|p| p.cpu.x(0)).sum::<u64>(),
                limit.div_ceil(2)
            );
        }
    }
    #[test]
    fn continuous_deadlines_include_sleep_and_do_not_spin_on_unread_expired_timerfd() {
        let k = spinning_peers();
        let mut custody = k.processes.get_mut(&1).unwrap();
        let p = &mut *custody;
        let fd = p.linux.vfs.timerfd(1, 0).unwrap();
        p.linux
            .vfs
            .timerfd_set(fd, Duration::ZERO, Some(Instant::now()))
            .unwrap();
        p.poll_deadline = Some(Instant::now());
        drop(custody);
        assert_eq!(k.parallel_timeout(), Duration::from_millis(10));
        k.processes.get_mut(&1).unwrap().state = State::Blocked(63, [0; 6]);
        assert_eq!(k.parallel_timeout(), Duration::from_millis(10));
        k.processes.get_mut(&1).unwrap().state = State::Blocked(22, [0; 6]);
        // Invalid epoll FD validation now belongs to this live source task;
        // the joined owner must not spin on its stale timeout metadata.
        assert_eq!(k.parallel_timeout(), Duration::from_millis(10));
        k.processes.get_mut(&1).unwrap().state =
            State::Sleep(Instant::now() + Duration::from_millis(1), 0);
        assert_eq!(k.parallel_timeout(), Duration::from_millis(10));
        k.processes.get_mut(&1).unwrap().linux.trace = true;
        assert_eq!(k.parallel_timeout(), Duration::from_millis(10));
        k.processes.get_mut(&1).unwrap().vm_id = 999;
        assert!(k.parallel_timeout() <= Duration::from_millis(1));
    }
    #[test]
    fn retained_futex_deadline_does_not_spin_the_live_cohort_owner() {
        let k = spinning_peers();
        let wait = k
            .futexes
            .wait((0, 1, 0x1000), 1, 1, || Ok::<_, ()>(()))
            .unwrap();
        k.processes.get_mut(&1).unwrap().state = State::Futex {
            wait,
            deadline: Some(Instant::now()),
        };
        assert_eq!(k.parallel_timeout(), Duration::from_millis(10));
        k.processes.get_mut(&1).unwrap().vm_id = 999;
        assert_eq!(k.parallel_timeout(), Duration::ZERO);
        k.processes.get_mut(&1).unwrap().vm_id = k.processes.read(&2).vm_id;
        k.processes.get_mut(&1).unwrap().state = State::Sigwait {
            mask: 0,
            info: 0,
            deadline: Some(Instant::now()),
        };
        assert_eq!(k.parallel_timeout(), Duration::ZERO);
    }
    #[test]
    fn worker_poll_deadlines_do_not_force_unrelated_cpus_to_checkpoint() {
        let k = spinning_peers();
        let mut custody = k.processes.get_mut(&1).unwrap();
        let p = &mut *custody;
        let fd = p.linux.vfs.timerfd(1, 0).unwrap();
        p.linux
            .vfs
            .timerfd_set(
                fd,
                Duration::ZERO,
                Some(Instant::now() + Duration::from_millis(1)),
            )
            .unwrap();
        p.poll_deadline = Some(Instant::now());
        p.state = State::Blocked(73, [0, 0, 0, 0, 0, 0]);
        drop(custody);
        assert_eq!(k.parallel_timeout(), Duration::from_millis(10));
        // Pselect is now source-owned too. Only a genuinely missing original
        // provider retains its saved owner-side deadline: legacy host stdin,
        // without an embedding console, inside an otherwise valid epoll.
        k.processes.get_mut(&1).unwrap().state = State::Blocked(72, [0; 6]);
        assert_eq!(k.parallel_timeout(), Duration::from_millis(10));
        {
            let mut p = k.processes.get_mut(&1).unwrap();
            let ep = p.linux.vfs.epoll_create(0).unwrap();
            p.linux.vfs.epoll_ctl(ep, 1, 0, 1, 0).unwrap();
            assert!(p.linux.vfs.direct_descriptors().epoll(ep).is_none());
            p.state = State::Blocked(22, [ep as u64, 0x1000, 1, u64::MAX, 0, 0]);
        }
        assert_eq!(k.parallel_timeout(), Duration::ZERO);
    }
    #[test]
    fn socket_timeout_wakes_continuous_peers_but_not_stopped_or_runnable_tasks() {
        let k = spinning_peers();
        k.processes.get_mut(&1).unwrap().socket_deadline = Some(Instant::now());
        assert_eq!(k.parallel_timeout(), Duration::from_millis(10));
        k.processes.get_mut(&1).unwrap().state = State::Blocked(212, [0; 6]);
        assert_eq!(k.parallel_timeout(), Duration::ZERO);
        let mut custody = k.processes.get_mut(&1).unwrap();
        let p = &mut *custody;
        p.signals.io.lifecycle().register(&p.signals.io, 1);
        p.signals.io.lifecycle().consume_stop(19, || true);
        drop(custody);
        assert_eq!(k.parallel_timeout(), Duration::from_millis(10));
    }
    #[test]
    fn worker_tcp_waits_do_not_keep_owner_socket_polling_or_reset_deadlines() {
        use std::net::{Ipv4Addr, TcpListener};
        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
        let k = spinning_peers();
        let mut custody = k.processes.get_mut(&1).unwrap();
        let p = &mut *custody;
        p.linux
            .vfs
            .configure_network(trames_vfs::NetworkMode::Loopback)
            .unwrap();
        let fd = p.linux.vfs.socket(2, 1, 0).unwrap();
        let socket = p.linux.vfs.socket_fd(fd).unwrap();
        assert!(matches!(
            socket.connect(listener.local_addr().unwrap()),
            Ok(()) | Err(trames_net::NetError(115))
        ));
        let _peer = listener.accept().unwrap().0;
        assert_eq!(socket.connect_complete(), Ok(true));
        p.state = State::Blocked(63, [fd as u64, 0x1000, 1, 0, 0, 0]);
        p.socket_deadline = Some(Instant::now());
        assert!(p.worker_io_candidate(1));
        drop(custody);
        assert_eq!(k.parallel_timeout(), Duration::from_millis(10));
        // Message ABI is still owner-side, including its timer/poll boundary.
        let mut custody = k.processes.get_mut(&1).unwrap();
        let p = &mut *custody;
        p.state = State::Blocked(207, [fd as u64, 0x1000, 1, 0, 0, 0]);
        assert!(!p.worker_io_candidate(1));
        drop(custody);
        assert_eq!(k.parallel_timeout(), Duration::ZERO);
        k.processes.get_mut(&1).unwrap().socket_deadline = None;
        assert_eq!(k.parallel_timeout(), Duration::from_millis(1));
    }
    #[test]
    fn prctl_seccomp_modes_translate_to_syscall_operations() {
        let mut k = kernel();
        let mut p = process();
        let mut io = trames_linux::CapturedOutput::default();
        assert_eq!(
            k.syscall(1, &mut p, 167, [22, 0, 0, 0, 0, 0], &mut io),
            Err(Errno(22))
        );
        assert_eq!(
            k.syscall(1, &mut p, 167, [22, 1, 0xffff, 0, 0, 0], &mut io),
            Ok(Some(0))
        );
        assert_eq!(p.seccomp.mode(), 1);
        let mut p = process();
        p.memory.write(0x1000, &[1, 0, 0, 0, 0, 0, 0, 0]).unwrap();
        write_u64(&mut p.memory, 0x1008, 0x1100).unwrap();
        p.memory
            .write(0x1100, &[6, 0, 0, 0, 0, 0, 0xff, 0x7f])
            .unwrap();
        assert_eq!(
            k.syscall(1, &mut p, 167, [22, 2, 0x1000, 0, 0, 0], &mut io),
            Ok(Some(0))
        );
        assert_eq!(p.seccomp.mode(), 2);
        assert_eq!(p.seccomp.count(), 1);
    }
    #[test]
    fn gpu_wait_defers_caught_handlers_but_preserves_stop_continue() {
        let mut p = process();
        let mut k = kernel();
        p.state = State::Gpu {
            retired: false,
            peer_instructions: 0,
            job: 1,
            pc: 0x4000,
            operation: 27,
            instructions: 0,
            began: Instant::now(),
        };
        p.signals.actions.set_handler(10, 0x5000);
        Kernel::queue_one(1, &mut p, 10, 1);
        assert!(!k.deliver(1, &mut p).unwrap());
        assert!(p.signals.io.inbox.contains_key(&10));
        Kernel::queue_one(1, &mut p, 19, 1);
        assert!(!k.deliver(1, &mut p).unwrap());
        assert!(!p.stopped());
        assert!(matches!(p.state, State::Gpu { job: 1, .. }));
        assert!(k.resume_gpu(1, &mut p));
        assert!(k.deliver(1, &mut p).unwrap()); // earlier SIGUSR1 enters once work completes
        assert_eq!(p.signals.frames, 1);
        assert!(k.deliver(1, &mut p).unwrap()); // SIGSTOP now reaches its boundary
        assert!(p.stopped() && matches!(p.state, State::Ready));
        assert!(!p.signals.io.inbox.contains_key(&10));
        Kernel::queue_one(1, &mut p, 18, 1);
        assert!(!p.stopped() && p.runnable());
    }
    #[test]
    fn unrelated_headless_execution_does_not_wait_for_a_busy_native_address_space() {
        let (published, context) = std::sync::mpsc::channel();
        let (start, go) = std::sync::mpsc::channel();
        let (finished, done) = std::sync::mpsc::channel();
        let worker = std::thread::spawn(move || {
            let mut root = process();
            let mut k = kernel();
            for (i, word) in [0xd2800ba8u32, 0xd2800000, 0xd4000001]
                .into_iter()
                .enumerate()
            {
                root.memory
                    .write_array(0x4000 + i as u64 * 4, word.to_le_bytes())
                    .unwrap();
            }
            root.memory
                .protect(0x4000, PAGE_SIZE, Permissions::RX)
                .unwrap();
            let mut device_owner = root.fork();
            device_owner.tgid = 2;
            device_owner.family.set_parent(1);
            device_owner.state = State::Sleep(Instant::now() + Duration::from_secs(60), 0);
            published.send(k.gpu_context(&device_owner)).unwrap();
            k.processes.insert(1, root);
            k.processes.insert(2, device_owner);
            go.recv().unwrap();
            let result = k
                .drive(&mut trames_linux::CapturedOutput::default(), 100000)
                .map(|r| r.code);
            finished.send(result).unwrap();
        });
        let context = context.recv_timeout(Duration::from_secs(5)).unwrap();
        let lease = context.try_lock().unwrap();
        start.send(()).unwrap();
        let result = done.recv_timeout(Duration::from_secs(1));
        drop(lease);
        worker.join().unwrap();
        assert!(
            matches!(result, Ok(Ok(0))),
            "unrelated headless execution waited behind native maintenance: {result:?}"
        );
    }
    #[test]
    fn source_exit_projection_never_replays_native_cleanup() {
        let (published, context) = std::sync::mpsc::channel();
        let (start, go) = std::sync::mpsc::channel();
        let (finished, done) = std::sync::mpsc::channel();
        let worker = std::thread::spawn(move || {
            let mut root = process();
            let mut k = kernel();
            let memory = root.memory.share();
            let mut peer = root.fork_with_memory(memory);
            peer.tgid = 1;
            peer.family = root.family.clone();
            peer.share_process_context(&root);
            root.signals.io.lifecycle().register(&root.signals.io, 1);
            peer.signals.io.lifecycle().register(&peer.signals.io, 2);
            let context = k.gpu_context(&root);
            // The CPU completed its pending GPU operation and exited while
            // the owner still retains the old GPU scheduling projection.
            peer.state = State::Gpu {
                retired: true,
                peer_instructions: 0,
                job: 1,
                pc: 0x4000,
                operation: 27,
                instructions: 0,
                began: Instant::now(),
            };
            assert!(peer.signals.io.try_exit_nonlast(2, 23 << 8));
            peer.linux.vfs.file_table_owner().retire(1);
            peer.space.retire();
            peer.signals.io.finish_exit(2);
            published.send(context).unwrap();
            k.processes.insert(1, root);
            go.recv().unwrap();
            k.collect_source_exit(2, &mut peer, 23 << 8);
            finished.send(peer.auto_reap).unwrap();
        });
        let context = context.recv_timeout(Duration::from_secs(5)).unwrap();
        let lease = context.try_lock().unwrap();
        start.send(()).unwrap();
        let result = done.recv_timeout(Duration::from_secs(1));
        drop(lease);
        worker.join().unwrap();
        assert!(
            matches!(result, Ok(true)),
            "projection replayed native cleanup"
        );
    }
    #[test]
    fn vfork_parent_resumes_from_source_retirement_while_peer_cpu_keeps_running() {
        use std::sync::mpsc;
        use trames_engine::Cpu as _;
        struct Wake(mpsc::Sender<()>);
        impl trames_vfs::IoWake for Wake {
            fn wake_io(&self, _: &Arc<trames_vfs::IoSignal>) {
                let _ = self.0.send(());
            }
        }
        struct Output {
            entered: Arc<std::sync::Mutex<Option<mpsc::Sender<()>>>>,
            resume: Arc<std::sync::Mutex<mpsc::Receiver<()>>>,
        }
        impl GuestOutput for Output {
            fn source_console(&mut self) -> Arc<dyn trames_vfs::ConsoleIo> {
                let entered = self.entered.clone();
                let resume = self.resume.clone();
                Arc::new(
                    trames_vfs::ConsoleCallbacks::new(
                        |_| Ok(Vec::new()),
                        move |_, bytes| {
                            if let Some(sender) = entered.lock().unwrap().take() {
                                sender.send(()).unwrap();
                                resume
                                    .lock()
                                    .unwrap()
                                    .recv_timeout(Duration::from_secs(5))
                                    .unwrap();
                            }
                            Ok(bytes.len())
                        },
                        |_, events| (events & 5, [0; 2]),
                    )
                    .host(),
                )
            }

            fn poll_host(
                &mut self,
                _: &trames_vfs::Vfs,
            ) -> std::io::Result<trames_linux::HostState> {
                Ok(trames_linux::HostState::Running)
            }
            fn write(&mut self, _: OutputFd, bytes: &[u8]) -> std::io::Result<usize> {
                if let Some(entered) = self.entered.lock().unwrap().take() {
                    entered.send(()).unwrap();
                    self.resume
                        .lock()
                        .unwrap()
                        .recv_timeout(Duration::from_secs(5))
                        .unwrap();
                }
                Ok(bytes.len())
            }
        }
        for (owner_control, owner_busy) in [(false, false), (true, false), (true, true)] {
            let (entered, owner_entered) = mpsc::channel();
            let (resume_owner, owner_resume) = mpsc::channel();
            let (publish, handles) = mpsc::channel();
            let (start, go) = mpsc::channel();
            let (finished, done) = mpsc::channel();
            let worker = std::thread::spawn(move || {
                let mut k = kernel();
                k.cpu_count = 2;
                k.workers = crate::workers::Pool::new(2);
                k.per_cpu = vec![Duration::ZERO; 2];
                let mut root = process();
                root.signals.io.scheduling.set_affinity(3);
                let [reader, writer] = root.linux.vfs.pipe(0).unwrap();
                let [resume, _] = root.linux.vfs.pipe(0).unwrap();
                let [child_gate, release_child] = root.linux.vfs.pipe(0).unwrap();
                let release_child = root
                    .linux
                    .vfs
                    .shared_files()
                    .lookup(release_child)
                    .unwrap()
                    .unwrap()
                    .direct_byte()
                    .unwrap();
                let observed = root
                    .linux
                    .vfs
                    .shared_files()
                    .lookup(reader)
                    .unwrap()
                    .unwrap()
                    .direct_byte()
                    .unwrap();
                root.memory.write(0x1100, b"P").unwrap();
                let mov = |reg: u32, value: u32| 0xd2800000 | value << 5 | reg;
                for (base, words) in [
                    (
                        0x4000,
                        vec![
                            mov(0, writer),
                            mov(1, 0x1100),
                            mov(2, 1),
                            mov(8, 64),
                            0xd4000001,
                            mov(0, resume),
                            mov(1, 0x1200),
                            mov(2, 1),
                            mov(8, 63),
                            0xd4000001,
                            0x14000000,
                        ],
                    ),
                    (
                        0x4100,
                        vec![
                            mov(0, child_gate),
                            mov(1, 0x1300),
                            mov(2, 1),
                            mov(8, 63),
                            0xd4000001,
                            mov(0, 23),
                            mov(8, 93),
                            0xd4000001,
                        ],
                    ),
                    (
                        0x4300,
                        vec![
                            mov(0, 1),
                            mov(1, 0x1100),
                            mov(2, 1),
                            mov(8, 64),
                            0xd4000001,
                            0x14000000,
                        ],
                    ),
                    (0x4200, vec![0x14000000]),
                ] {
                    for (i, word) in words.into_iter().enumerate() {
                        root.memory
                            .write_array(base + i as u64 * 4, word.to_le_bytes())
                            .unwrap();
                    }
                }
                root.memory
                    .protect(0x4000, PAGE_SIZE, Permissions::RX)
                    .unwrap();
                k.syscall(
                    1,
                    &mut root,
                    220,
                    [0x4111, 0, 0, 0, 0, 0],
                    &mut trames_linux::CapturedOutput::default(),
                )
                .unwrap();
                let task = root.signals.io.clone();
                k.processes.insert(1, root);
                let mut child = k.processes.remove(&2).unwrap();
                child.cpu.set_pc(0x4100);
                k.syscall(
                    2,
                    &mut child,
                    220,
                    [0x10b00, 0, 0, 0, 0, 0],
                    &mut trames_linux::CapturedOutput::default(),
                )
                .unwrap();
                k.processes.get_mut(&3).unwrap().cpu.set_pc(0x4200);
                if owner_busy {
                    k.syscall(
                        2,
                        &mut child,
                        220,
                        [0x10b00, 0, 0, 0, 0, 0],
                        &mut trames_linux::CapturedOutput::default(),
                    )
                    .unwrap();
                    k.processes.get_mut(&4).unwrap().cpu.set_pc(0x4300);
                }
                if owner_control {
                    child.linux.vfs.epoll_create(0).unwrap();
                }
                k.processes.insert(2, child);
                publish.send((observed, task, release_child)).unwrap();
                go.recv().unwrap();
                let mut output = Output {
                    entered: Arc::new(std::sync::Mutex::new(owner_busy.then_some(entered))),
                    resume: Arc::new(std::sync::Mutex::new(owner_resume)),
                };
                let result = k.parallel_epoch(&mut output, u64::MAX / 2, true);
                finished
                    .send((
                        result.is_ok(),
                        matches!(k.processes.read(&2).state, State::Zombie(status) if status == 23 << 8),
                        k.cohort_return_syscalls.get(&93).copied().unwrap_or(0),
                    ))
                    .unwrap();
            });
            let (observed, task, release_child) =
                handles.recv_timeout(Duration::from_secs(5)).unwrap();
            let (wake, readable) = mpsc::channel();
            let target: Arc<dyn trames_vfs::IoWake> = Arc::new(Wake(wake));
            let signal = trames_vfs::IoSignal::new(0, Arc::downgrade(&target));
            let _subscription = observed.subscribe(&signal);
            start.send(()).unwrap();
            let owner_blocked =
                !owner_busy || owner_entered.recv_timeout(Duration::from_secs(1)).is_ok();
            assert_eq!(release_child.write(b"R"), Ok(1));
            let notification = readable.recv_timeout(Duration::from_secs(1));
            let bytes = observed.read(1);
            let still_running = matches!(done.try_recv(), Err(mpsc::TryRecvError::Empty));
            // Release the harness even when a regression strands the parent.
            let _ = resume_owner.send(());
            task.job_signal(9, false, Info::default(), true).unwrap();
            let result = done.recv_timeout(Duration::from_secs(5));
            worker.join().unwrap();
            assert!(
                owner_blocked && notification.is_ok() && bytes == Ok(b"P".to_vec()) && still_running,
                "vfork parent waited for cohort return: owner={owner_control} busy={owner_busy} blocked={owner_blocked} bytes={bytes:?}"
            );
            assert!(matches!(result, Ok((true, true, 0))));
        }
    }
    #[test]
    fn released_vfork_acknowledges_stop_without_running_guest_code() {
        let mut k = kernel();
        let mut parent = process();
        let release = Arc::new(trames_kernel::vfork::Release::default());
        parent.state = State::Completion(release.clone());
        k.publish_io_tasks(Some((1, &parent)));
        let group = parent.signals.io.lifecycle().clone();
        let lease = group.enter(&parent.signals.io, 1);
        assert!(group.consume_stop(19, || true));
        lease.finish(Some(true));
        assert!(!k.resume_event(&mut parent));
        assert_eq!(parent.wait_event.pending(), None);
        release.finish();
        assert!(k.resume_event(&mut parent));
        assert!(
            !parent.runnable(),
            "release must preserve the original stop"
        );
        parent.publish_stop_hold(1);
        assert_eq!(parent.wait_event.pending(), Some((19 << 8) | 0x7f));
    }
    #[test]
    fn original_group_completion_uses_final_thread_or_first_group_exit_status() {
        for group_exit in [false, true] {
            let mut k = kernel();
            let mut root = process();
            let mut output = trames_linux::CapturedOutput::default();
            k.syscall(1, &mut root, 220, [17, 0, 0, 0, 0, 0], &mut output)
                .unwrap();
            k.processes.insert(1, root);
            let mut child = k.processes.remove(&2).unwrap();
            k.syscall(2, &mut child, 220, [0x10f00, 0, 0, 0, 0, 0], &mut output)
                .unwrap();
            let status = Arc::new(std::sync::atomic::AtomicI32::new(-1));
            child.family.bind_host_status(status.clone());
            k.publish_io_tasks(Some((2, &child)));
            k.exit_one(2, &mut child, 11 << 8);
            assert!(!child.auto_reap);
            assert_eq!(child.wait_event.pending(), None);
            assert_eq!(status.load(std::sync::atomic::Ordering::Relaxed), -1);
            let event = child.wait_event.clone();
            k.processes.insert(2, child);
            let mut peer = k.processes.remove(&3).unwrap();
            // Owner custody temporarily removes a live caller from ProcessMap.
            // A structural refresh must consult the original group completion.
            k.publish_task(2, &k.processes.read(&2));
            assert_eq!(event.pending(), None);
            if group_exit {
                k.exit(3, &mut peer, 31 << 8);
            } else {
                k.exit_one(3, &mut peer, 37 << 8);
            }
            let expected = if group_exit { 31 } else { 37 } << 8;
            assert_eq!(event.pending(), Some(expected));
            assert_eq!(status.load(std::sync::atomic::Ordering::Relaxed), expected);
            assert!(matches!(k.processes.read(&2).state, State::Zombie(s) if s == expected));
        }
    }
    #[test]
    fn native_mm_contexts_follow_original_memory_across_clone_and_stale_exit_snapshots() {
        let mut parent = process();
        let k = kernel();
        let accepted = k.gpu_context(&parent);
        let original = accepted.downgrade();
        drop(accepted);
        let memory = parent.memory.share();
        let peer = parent.fork_with_memory(memory);
        let saved = parent.space.clone();
        let context = k.gpu_context(&peer);
        let shared = context.downgrade();
        drop(context);
        parent.space.retire();
        assert!(original.upgrade().is_some());
        let fork = peer.fork();
        let own = k.gpu_context(&fork);
        let independent = own.downgrade();
        drop(own);
        peer.space.retire();
        assert!(original.upgrade().is_none());
        assert!(shared.upgrade().is_none());
        assert!(saved
            .with(|_| panic!("late exit snapshot cannot recreate an mm context"))
            .is_none());
        assert!(independent.upgrade().is_some());
        fork.space.retire();
        assert!(independent.upgrade().is_none());
    }
    #[test]
    fn a_removed_gpu_context_completes_once_without_reexecuting_the_stub() {
        let mut p = process();
        let mut k = kernel();
        k.instructions = 123;
        p.state = State::Gpu {
            retired: false,
            peer_instructions: 0,
            job: 1,
            pc: 0x4000,
            operation: 27,
            instructions: 10,
            began: Instant::now(),
        };
        assert!(k.resume_gpu(1, &mut p));
        assert!(matches!(p.state, State::Ready));
        assert_eq!(p.cpu.pc, 0x4004);
        assert_eq!(p.cpu.x(0), (-4i64) as u64);
        assert_eq!(k.gpu_peer_instructions, 113);
        assert_eq!(k.instructions, 124);
        assert!(!k.resume_gpu(1, &mut p));
        assert_eq!(k.instructions, 124);
    }
    #[test]
    fn worker_gpu_completion_preserves_accepted_retirement_and_uses_local_deadlines() {
        let mut p = process();
        let mut k = kernel();
        k.instructions = 123;
        p.state = State::Gpu {
            retired: true,
            peer_instructions: 0,
            job: 1,
            pc: 0x4000,
            operation: 27,
            instructions: 10,
            began: Instant::now(),
        };
        assert!(k.resume_gpu(1, &mut p));
        assert_eq!(k.instructions, 123);
        assert_eq!(p.cpu.pc, 0x4004);
        let k = spinning_peers();
        k.processes.get_mut(&1).unwrap().state = State::Gpu {
            retired: true,
            peer_instructions: 0,
            job: 1,
            pc: 0x4000,
            operation: 27,
            instructions: 0,
            began: Instant::now(),
        };
        assert_eq!(k.parallel_timeout(), Duration::from_millis(10));
    }
    #[test]
    fn session_leader_fifo_open_waits_before_terminal_inspection_and_is_interruptible() {
        let mut p = process();
        let mut k = kernel();
        let mut io = trames_linux::CapturedOutput::default();
        p.linux.vfs.mknod_at(-100, b"/fifo", 0o10600, 0).unwrap();
        p.memory.write(0x1000, b"/fifo\0").unwrap();
        let args = [(-100i64) as u64, 0x1000, 0, 0, 0, 0];
        let hidden = p.linux.vfs.open_at(-100, b"/dev/null", 0, 0).unwrap();
        p.linux.vfs.close(hidden).unwrap();
        k.call(1, &mut p, 56, args, &mut io);
        assert!(matches!(p.state, State::Blocked(56, _)));
        assert!(p.linux.vfs.fd_kind(hidden).is_err());
        p.signals.actions.set_handler(10, 0x4000);
        Kernel::queue_one(1, &mut p, 10, 1);
        assert!(k.deliver(1, &mut p).unwrap());
        assert!(p.linux.vfs.fifo_open_ready(hidden).is_err());
        // Interrupted source opens release the reserved lowest descriptor,
        // regardless of which original-resource continuation owns the wait.
        let reused = p.linux.vfs.open_at(-100, b"/dev/null", 0, 0).unwrap();
        assert_eq!(reused, hidden);
        p.linux.vfs.close(reused).unwrap();
        // The handler's saved ucontext contains EINTR, not a reserved fd/EBADF.
        let mut result = [0; 8];
        p.memory.read(p.cpu.sp() + 312, &mut result).unwrap();
        assert_eq!(u64::from_le_bytes(result), error(Errno(4)));
    }
    #[test]
    fn failed_blocked_epoll_clears_deadline_and_restores_its_temporary_signal_mask() {
        let mut p = process();
        let mut k = kernel();
        p.poll_deadline = Some(Instant::now());
        p.signals.wait_mask = Some(0x200);
        p.signals.set_mask(0x400);
        let a = [999, 0x4800, 1, u64::MAX, 0, 8];
        p.state = State::Blocked(22, a);
        k.call(
            1,
            &mut p,
            22,
            a,
            &mut trames_linux::CapturedOutput::default(),
        );
        assert!(matches!(p.state, State::Ready));
        assert_eq!(p.cpu.x(0), error(Errno(9)));
        assert!(p.poll_deadline.is_none());
        assert!(p.signals.wait_mask.is_none());
        assert_eq!(p.signals.mask, 0x200);
    }
    #[test]
    fn indefinite_poll_waits_keep_host_stdin_as_an_external_source() {
        struct Input(Arc<std::sync::atomic::AtomicBool>);
        impl GuestOutput for Input {
            fn source_console(&mut self) -> Arc<dyn trames_vfs::ConsoleIo> {
                let ready = self.0.clone();
                Arc::new(trames_vfs::ConsoleCallbacks::new(
                    |_| Ok(Vec::new()),
                    |_, bytes| Ok(bytes.len()),
                    move |stream, events| {
                        let ready = if stream == trames_vfs::ConsoleStream::Input {
                            u16::from(ready.load(std::sync::atomic::Ordering::Relaxed))
                        } else {
                            4
                        };
                        (events & ready, [0; 2])
                    },
                ))
            }

            fn write(&mut self, _: OutputFd, bytes: &[u8]) -> std::io::Result<usize> {
                Ok(bytes.len())
            }
            fn stdin_ready(&mut self) -> std::io::Result<bool> {
                Ok(self.0.load(std::sync::atomic::Ordering::Relaxed))
            }
        }
        for number in [73, 72, 22, 441] {
            let mut k = kernel();
            let mut p = process();
            let a = if number == 73 {
                write_u64(&mut p.memory, 0x1000, 1u64 << 32).unwrap();
                [0x1000, 1, 0, 0, 0, 0]
            } else if number == 72 {
                write_u64(&mut p.memory, 0x1000, 1).unwrap();
                [1, 0x1000, 0, 0, 0, 0]
            } else {
                let epoll = p.linux.vfs.epoll_create(0).unwrap();
                p.linux.vfs.epoll_ctl(epoll, 1, 0, 1, 42).unwrap();
                [
                    epoll as u64,
                    0x1000,
                    1,
                    if number == 22 { u64::MAX } else { 0 },
                    0,
                    8,
                ]
            };
            let mut input = Input(Arc::new(std::sync::atomic::AtomicBool::new(false)));
            k.call(1, &mut p, number, a, &mut input);
            assert!(matches!(p.state, State::Blocked(n, _) if n == number));
            assert_eq!(p.linux.vfs.live_sockets(), 0);
            assert!(p.poll_deadline.is_none());
            assert!(Kernel::waits_for_host_stdin(&p), "syscall={number}");
            if number == 73 {
                // Mutation of the guest array cannot retarget an accepted wait.
                write_u64(&mut p.memory, 0x1000, u32::MAX as u64).unwrap();
                assert!(Kernel::waits_for_host_stdin(&p));
            }
            input.0.store(true, std::sync::atomic::Ordering::Relaxed);
            k.call(1, &mut p, number, a, &mut input);
            assert!(matches!(p.state, State::Ready));
            assert_eq!(p.cpu.x(0), 1);
            assert!(!Kernel::waits_for_host_stdin(&p));
        }
        let mut k = kernel();
        let mut p = process();
        let [reader, _writer] = p.linux.vfs.pipe(0).unwrap();
        write_u64(&mut p.memory, 0x1000, reader as u64 | (1u64 << 32)).unwrap();
        k.call(
            1,
            &mut p,
            73,
            [0x1000, 1, 0, 0, 0, 0],
            &mut Input(Arc::new(std::sync::atomic::AtomicBool::new(false))),
        );
        assert!(matches!(p.state, State::Blocked(73, _)));
        assert!(!Kernel::waits_for_host_stdin(&p));
    }
    #[test]
    fn stdio_eagain_blocks_only_without_nonblocking_flag() {
        struct Pending;
        impl GuestOutput for Pending {
            fn source_console(&mut self) -> Arc<dyn trames_vfs::ConsoleIo> {
                Arc::new(
                    trames_vfs::ConsoleCallbacks::new(
                        |_| Err(Errno(11)),
                        |_, _| Err(Errno(11)),
                        |_, _| (0, [0; 2]),
                    )
                    .readiness(Arc::default()),
                )
            }

            fn write(&mut self, _: OutputFd, _: &[u8]) -> std::io::Result<usize> {
                Err(std::io::ErrorKind::WouldBlock.into())
            }
            fn poll_stdin(&mut self, _: &mut [u8]) -> std::io::Result<usize> {
                Err(std::io::ErrorKind::WouldBlock.into())
            }
        }
        let mut k = kernel();
        let mut p = process();
        p.memory.write(0x1000, b"a").unwrap();
        let mut io = Pending;
        for (number, fd, flags) in [(64, 1, 1), (63, 0, 0)] {
            let args = [fd, 0x1000, 1, 0, 0, 0];
            k.call(1, &mut p, number, args, &mut io);
            assert!(matches!(p.state, State::Blocked(n, _) if n == number));
            p.linux
                .vfs
                .set_status_flags(fd as u32, flags | O_NONBLOCK)
                .unwrap();
            k.call(1, &mut p, number, args, &mut io);
            assert!(matches!(p.state, State::Ready));
            assert_eq!(p.cpu.x(0), error(Errno(11)));
        }
    }

    #[test]
    fn splice_blocks_on_backpressure_and_respects_output_nonblocking() {
        let mut k = kernel();
        let mut p = process();
        let mut io = trames_linux::CapturedOutput::default();
        let [r, w] = p.linux.vfs.pipe(0).unwrap();
        let [r2, w2] = p.linux.vfs.pipe(0).unwrap();
        p.linux.vfs.write(w, b"abc").unwrap();
        while p.linux.vfs.write(w2, &[0; 4096]).is_ok() {}
        let a = [r as u64, 0, w2 as u64, 0, 3, 0];
        k.call(1, &mut p, 76, a, &mut io);
        assert!(matches!(p.state, State::Blocked(76, _)));
        p.linux.vfs.set_status_flags(w2, 1 | O_NONBLOCK).unwrap();
        // F_SETFL is metadata, not a pipe readiness edge. An existing
        // blocked operation observes its live flags on the next source retry.
        p.byte_wait.as_ref().unwrap().signal.notify();
        k.call(1, &mut p, 76, a, &mut io);
        assert!(matches!(p.state, State::Ready));
        assert_eq!(p.cpu.x(0), error(Errno(11)));
        p.linux.vfs.read(r2, 3).unwrap();
        k.call(1, &mut p, 76, a, &mut io);
        assert!(matches!(p.state, State::Ready));
        assert_eq!(p.cpu.x(0), 3);
        assert_eq!(p.linux.vfs.read(r, 3), Err(Errno(11)));
    }
    #[test]
    fn caught_signal_cancels_resource_transfer_wait_without_deferring_as_disk_io() {
        let mut k = kernel();
        let mut p = process();
        let mut io = trames_linux::CapturedOutput::default();
        let [r, _w] = p.linux.vfs.pipe(0).unwrap();
        let [_r2, w2] = p.linux.vfs.pipe(0).unwrap();
        p.signals.actions.set_handler(10, 0x5000);
        k.call(1, &mut p, 76, [r as u64, 0, w2 as u64, 0, 3, 0], &mut io);
        assert!(matches!(p.state, State::Blocked(76, _)));
        assert!(p
            .byte_wait
            .as_ref()
            .unwrap()
            .file_pending()
            .unwrap()
            .interruptible());
        Kernel::queue_one(1, &mut p, 10, 1);
        assert_eq!(k.deliver(1, &mut p), Ok(true));
        assert_eq!(p.cpu.pc, 0x5000);
        assert!(p.file_entry.is_none());
        assert!(p.byte_wait.is_none());
    }
    #[test]
    fn close_range_unshare_detaches_only_callers_shared_table() {
        let mut k = kernel();
        let mut p = process();
        let mut io = trames_linux::CapturedOutput::default();
        let fd = p.linux.vfs.open_at(-100, b"/file", 0x42, 0o600).unwrap();
        k.processes.insert(
            2,
            p.fork_state(p.memory.clone(), true, true, true, Default::default()),
        );
        assert_eq!(
            k.syscall(
                1,
                &mut p,
                436,
                [fd as u64, u32::MAX as u64, 8, 0, 0, 0],
                &mut io
            ),
            Err(Errno(22))
        );
        assert!(p
            .linux
            .vfs
            .shares_descriptors_with(&k.processes.read(&2).linux.vfs));
        assert_eq!(
            k.syscall(
                1,
                &mut p,
                436,
                [fd as u64, u32::MAX as u64, 2, 0, 0, 0],
                &mut io
            ),
            Ok(Some(0))
        );
        assert!(!p
            .linux
            .vfs
            .shares_descriptors_with(&k.processes.read(&2).linux.vfs));
        assert_eq!(p.linux.vfs.fd_kind(fd), Err(Errno(9)));
        assert!(k.processes.read(&2).linux.vfs.fd_kind(fd).is_ok());
        let fd = p.linux.vfs.open_at(-100, b"/file", 0, 0).unwrap();
        assert_eq!(
            k.syscall(1, &mut p, 436, [fd as u64, fd as u64, 4, 0, 0, 0], &mut io),
            Ok(Some(0))
        );
        assert!(p.linux.vfs.fd_kind(fd).is_ok());
        p.linux.vfs.close_exec();
        assert_eq!(p.linux.vfs.fd_kind(fd), Err(Errno(9)));
    }

    #[test]
    fn clone_files_controls_live_descriptor_bits_independently_of_clone_vm() {
        use trames_linux::CapturedOutput;
        for flags in [0, 0x100, 0x400, 0x500] {
            let mut k = kernel();
            let mut p = process();
            let [fd, _] = p.linux.vfs.pipe(0).unwrap();
            let id = k
                .syscall(
                    1,
                    &mut p,
                    220,
                    [flags | 17, 0, 0, 0, 0, 0],
                    &mut CapturedOutput::default(),
                )
                .unwrap()
                .unwrap() as u32;
            let child = &k.processes.read(&id);
            let bits = child.linux.vfs.fd_flags_snapshot();
            bits.fcntl(fd, 2, 1).unwrap();
            assert_eq!(
                p.linux.vfs.flags(fd).unwrap() & trames_vfs::O_CLOEXEC != 0,
                flags & 0x400 != 0,
                "clone flags {flags:x}"
            );
        }
    }
    #[test]
    fn metadata_unshare_range_and_fs_only_unshare_preserve_table_domains() {
        let mut k = kernel();
        let mut p = process();
        let [fd, _] = p.linux.vfs.pipe(0).unwrap();
        let memory = p.memory.share();
        let peer = p.fork_with_memory(memory);
        k.processes.insert(2, peer);
        let old = p.linux.vfs.fd_flags_snapshot();
        let mut io = trames_linux::CapturedOutput::default();
        assert_eq!(
            k.syscall(1, &mut p, 97, [0x200, 0, 0, 0, 0, 0], &mut io),
            Ok(Some(0))
        );
        assert!(!p
            .linux
            .vfs
            .shares_context_with(&k.processes.read(&2).linux.vfs));
        p.linux.vfs.set_umask(0o077);
        assert_eq!(k.processes.read(&2).linux.vfs.umask(), 0o022);
        old.fcntl(fd, 2, 1).unwrap();
        assert_ne!(p.linux.vfs.flags(fd).unwrap() & trames_vfs::O_CLOEXEC, 0);
        assert_ne!(
            k.processes.read(&2).linux.vfs.flags(fd).unwrap() & trames_vfs::O_CLOEXEC,
            0
        );
        old.fcntl(fd, 2, 0).unwrap();
        assert_eq!(
            k.syscall(1, &mut p, 436, [fd as u64, fd as u64, 6, 0, 0, 0], &mut io),
            Ok(Some(0))
        );
        assert_ne!(p.linux.vfs.flags(fd).unwrap() & trames_vfs::O_CLOEXEC, 0);
        assert_eq!(
            k.processes.read(&2).linux.vfs.flags(fd).unwrap() & trames_vfs::O_CLOEXEC,
            0
        );
    }
    #[test]
    fn unsupported_instruction_log_survives_child_exit() {
        let mut k = kernel();
        let parent = process();
        let mut child = parent.fork();
        k.synchronous_fault(
            2,
            &mut child,
            &trames_cpu::CpuFault::Instruction {
                pc: 0x4560,
                instruction: 0x2518e3e0,
            },
        );
        let text = String::from_utf8(parent.linux.vfs.syslog(3, 4096).unwrap()).unwrap();
        assert!(text.contains("pid=2"));
        assert!(text.contains("0x2518e3e0"));
        assert!(text.contains("0x4560"));
    }
    #[test]
    fn thread_directed_stop_and_continue_change_the_entire_group() {
        let mut k = kernel();
        let leader = process();
        let mut thread = leader.fork();
        thread.share_process_context(&leader);
        k.processes.insert(1, leader);
        Kernel::queue_one(2, &mut thread, 19, 1);
        assert!(k.deliver(2, &mut thread).unwrap());
        assert!(thread.stopped());
        assert!(k.processes.read(&1).stopped());
        k.processes.insert(2, thread);
        let mut caller = process();
        caller.tgid = 3;
        caller.signals.io_directory = k.processes.read(&1).signals.io_directory.clone();
        assert_eq!(k.thread_signal(3, &mut caller, 2, Some(1), 18), Ok(0));
        assert!(!k.processes.read(&1).stopped() && !k.processes.read(&2).stopped());
        assert!(matches!(k.processes.read(&1).state, State::Ready));
        assert!(matches!(k.processes.read(&2).state, State::Ready));
        assert_eq!(k.processes.read(&1).wait_event.pending(), Some(0xffff));
    }
    #[test]
    fn process_signals_are_single_delivery_and_thread_signals_check_identity_and_permissions() {
        let mut p = process();
        let mut k = kernel();
        let mut thread = p.fork();
        thread.tgid = 1;
        k.processes.insert(2, thread);
        assert_eq!(k.signal(1, &mut p, 0, 10), Ok(0));
        assert!(p.signals.io.process().contains_key(&10));
        assert!(k.processes.read(&2).signals.io.inbox.is_empty());
        assert_eq!(k.thread_signal(1, &mut p, 2, Some(3), 10), Err(Errno(3)));
        assert_eq!(k.thread_signal(1, &mut p, 2, Some(1), 10), Ok(0));
        assert_eq!(
            k.processes.read(&2).signals.io.inbox.peek(10).unwrap().code,
            -6
        );
        p.linux.vfs.credentials = trames_vfs::Credentials::user(1000, 0);
        assert_eq!(k.thread_signal(1, &mut p, 2, None, 0), Err(Errno(1)));
        assert_eq!(k.thread_signal(1, &mut p, 2, None, 18), Ok(0));
        assert_eq!(k.thread_signal(1, &mut p, 0, None, 10), Err(Errno(22)));
    }
    #[test]
    fn signal_frame_restores_integer_vector_fp_state_and_accepts_guest_context_edits() {
        let mut p = process();
        let mut k = kernel();
        p.cpu.set_x(5, 55);
        p.cpu.fpsr = 17;
        p.cpu.fpcr = 1 << 22;
        p.cpu.set_vector(8, 0x0123456789abcdef0011223344556677);
        p.signals.set_mask(1 << 11);
        p.signals.actions.set(
            10,
            Action {
                handler: 0x5000,
                flags: 4,
                ..Action::default()
            },
        );
        Kernel::queue_one(1, &mut p, 10, 2);
        assert!(k.deliver(1, &mut p).unwrap());
        let sp = p.cpu.sp();
        assert_eq!(p.cpu.x(0), 10);
        assert_eq!(p.cpu.x(1), sp);
        assert_eq!(p.cpu.x(2), sp + 128);
        assert_eq!(p.cpu.x(30), 0x7fff_ffd0_0000);
        assert_ne!(p.signals.mask & (1 << 9), 0);
        write_u64(&mut p.memory, sp + 312 + 5 * 8, 77).unwrap();
        p.cpu.set_vector(8, 0);
        p.cpu.fpcr = 0;
        p.cpu.fpsr = 0;
        Kernel::sigreturn(&mut p).unwrap();
        assert_eq!(p.cpu.x(5), 77);
        assert_eq!(p.cpu.sp(), 0x9000);
        assert_eq!(p.cpu.pc, 0x4000);
        assert_eq!(p.cpu.vector(8), 0x0123456789abcdef0011223344556677);
        assert_eq!(p.cpu.fpcr, 1 << 22);
        assert_eq!(p.cpu.fpsr, 17);
        assert_eq!(p.signals.mask, 1 << 11);
    }
    #[test]
    fn signal_return_restores_interrupted_leaf_stack_without_call_boundary_alignment() {
        let mut p = process();
        let mut k = kernel();
        p.cpu.set_sp(p.cpu.sp().wrapping_sub(8));
        let old_sp = p.cpu.sp();
        p.signals.actions.set(
            10,
            Action {
                handler: 0x5000,
                ..Action::default()
            },
        );
        Kernel::queue_one(1, &mut p, 10, 2);
        assert!(k.deliver(1, &mut p).unwrap());
        assert_eq!(p.cpu.sp() & 15, 0); // The handler's new frame is aligned.
        Kernel::sigreturn(&mut p).unwrap();
        assert_eq!(p.cpu.sp(), old_sp); // The interrupted leaf's SP need not be.
        assert_eq!(p.cpu.pc, 0x4000);
        assert_eq!(p.signals.frames, 0);
    }
    #[test]
    fn malformed_signal_frame_keeps_restored_registers_before_forcing_sigsegv() {
        let mut p = process();
        let mut k = kernel();
        p.signals.actions.set(
            10,
            Action {
                handler: 0x5000,
                ..Action::default()
            },
        );
        Kernel::queue_one(1, &mut p, 10, 2);
        k.deliver(1, &mut p).unwrap();
        let sp = p.cpu.sp();
        p.memory.write(sp + 592, &[0; 4]).unwrap();
        assert_eq!(Kernel::sigreturn(&mut p), Err(Errno(22)));
        assert_eq!(p.cpu.pc, 0x4000);
        assert_eq!(p.cpu.sp(), 0x9000);
        assert_eq!(p.cpu.x(0), 0);
        assert_eq!(p.signals.frames, 1);
        assert_eq!(p.signals.io.inbox.peek(11).unwrap().fault, Some(0x9000));
    }
    #[test]
    fn stop_continue_preserves_a_blocked_timer() {
        let mut p = process();
        let mut k = kernel();
        let deadline = Instant::now() + Duration::from_secs(1);
        p.state = State::Sleep(deadline, 0);
        Kernel::queue_one(1, &mut p, 19, 1);
        k.deliver(1, &mut p).unwrap();
        assert!(p.stopped());
        Kernel::queue_one(1, &mut p, 18, 1);
        assert!(matches!(p.state,State::Sleep(d,_) if d==deadline));
    }
    #[test]
    fn restart_rewinds_the_syscall_and_eintr_does_not() {
        for restart in [false, true] {
            let mut p = process();
            let mut k = kernel();
            p.cpu.pc = 0x4004;
            p.state = State::Blocked(63, [3, 0x1000, 7, 0, 0, 0]);
            p.signals.actions.set(
                10,
                Action {
                    handler: 0x5000,
                    flags: if restart { 0x10000000 } else { 0 },
                    ..Action::default()
                },
            );
            Kernel::queue_one(1, &mut p, 10, 2);
            k.deliver(1, &mut p).unwrap();
            Kernel::sigreturn(&mut p).unwrap();
            assert_eq!(p.cpu.pc, if restart { 0x4000 } else { 0x4004 });
            assert_eq!(p.cpu.x(0), if restart { 3 } else { error(Errno(4)) });
        }
    }
