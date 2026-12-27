// SPDX-License-Identifier: GPL-3.0-or-later
//! Separate OS process / real Wire baseline. Native TCP control is outside data timing.
use super::*;
use std::io::{BufRead, BufReader};
use std::process::{Child, Command, Stdio};

#[cfg(not(any(feature = "wire-queues", feature = "tcp-counters")))]
fn report(_: &Context, _: &str) {}

#[cfg(any(feature = "wire-queues", feature = "tcp-counters"))]
fn report(ctx: &Context, side: &str) {
    if std::env::var_os("TRAMES_BENCH_WIRE_STATS").is_none() {
        return;
    }
    #[cfg(feature = "wire-queues")]
    {
        let stats = ctx._fabrics[0].wire_queue_stats();
        eprintln!(
            "wire-queues {side} peak={} activations={} tx={} rx={} dropped={} waits={} wait_ns={}",
            stats.peak_queues,
            stats.activations,
            stats.tx_packets,
            stats.rx_packets,
            stats.dropped,
            stats.write_waits,
            stats.write_wait_ns,
        );
    }
    #[cfg(feature = "tcp-counters")]
    if let Some((tcp, _)) = ctx.networks[0].transport_counters() {
        eprintln!(
            "wire-tcp {side} tx={} rx={} retrans={} fabric_dropped={}",
            tcp.out_segs,
            tcp.in_segs,
            tcp.retrans_segs,
            ctx._fabrics[0].stats().dropped,
        );
    }
}

fn context(directory: &std::path::Path, id: u8, nat: bool) -> Arc<Context> {
    let wake: Arc<dyn IoWake> = Arc::new(NoWake);
    let signal = IoSignal::new(1, Arc::downgrade(&wake));
    let fabric = Fabric::new().unwrap();
    if nat {
        fabric
            .map_host_ip("198.18.0.1".parse().unwrap(), "127.0.0.1".parse().unwrap())
            .unwrap();
    } else {
        #[cfg(feature = "wire-queues")]
        if let Ok(n) = std::env::var("TRAMES_BENCH_WIRE_QUEUES") {
            fabric
                .attach_with_queues(directory, id, false, None, n.parse().unwrap())
                .unwrap();
        } else {
            fabric.attach(directory, id, false).unwrap();
        }
        #[cfg(not(feature = "wire-queues"))]
        fabric.attach(directory, id, false).unwrap();
    }
    let network = Network::virtual_network(&fabric, id, NetworkMode::Outbound).unwrap();
    Arc::new(Context {
        path: if nat { Path::Gateway } else { Path::Process },
        drivers: vec![network.protocol()],
        networks: vec![network],
        signal,
        _wake: wake,
        _fabrics: vec![fabric],
        directory: None,
        concurrent: AtomicBool::new(false),
    })
}
fn pair(ctx: &Arc<Context>, endpoint: Arc<Socket>, protocol: Protocol) -> Pair {
    Pair {
        a: Endpoint::Runtime(endpoint.clone()),
        b: Endpoint::Runtime(endpoint),
        ctx: ctx.clone(),
        protocol,
    }
}
fn line(control: &mut BufReader<TcpStream>, ctx: &Context) -> String {
    let deadline = Instant::now() + Duration::from_secs(30);
    let mut result = String::new();
    loop {
        match control.read_line(&mut result) {
            Ok(0) => panic!("benchmark control EOF"),
            Ok(_) if result.ends_with('\n') => return result.trim().to_owned(),
            Ok(_) => (),
            Err(e)
                if matches!(
                    e.kind(),
                    io::ErrorKind::WouldBlock | io::ErrorKind::TimedOut
                ) =>
            {
                ctx.retry(deadline)
            }
            Err(e) => panic!("benchmark control: {e}"),
        }
    }
}
fn signal(control: &mut BufReader<TcpStream>, text: &str) {
    writeln!(control.get_mut(), "{text}").unwrap();
}
fn server(args: &[String]) {
    let address = &args[0];
    let directory = PathBuf::from(&args[1]);
    let protocol = if args[2] == "tcp" {
        Protocol::Tcp
    } else {
        Protocol::Udp
    };
    let rtt = args[3] == "rtt";
    let mixed = args[3] == "mixed";
    let size: usize = args[4].parse().unwrap();
    let flows: usize = args[5].parse().unwrap();
    let iterations: usize = args[6].parse().unwrap();
    let nat = args[7] == "nat";
    if nat {
        native_server(address, flows, size);
        return;
    }
    let ctx = context(&directory, 3, false);
    let listeners: Vec<_> = (0..flows + usize::from(mixed))
        .map(|i| {
            let s = ctx.networks[0]
                .socket(
                    2,
                    if matches!(protocol, Protocol::Tcp) {
                        1
                    } else {
                        2
                    },
                    0,
                )
                .unwrap();
            s.set_option(1, 7, 262144).unwrap();
            s.set_option(1, 8, 262144).unwrap();
            s.bind(format!("10.0.0.3:{}", 34000 + i).parse().unwrap())
                .unwrap();
            if matches!(protocol, Protocol::Tcp) {
                s.listen(8).unwrap();
            }
            s
        })
        .collect();
    let mut control = BufReader::new(TcpStream::connect(address).unwrap());
    control
        .get_mut()
        .set_read_timeout(Some(Duration::from_millis(1)))
        .unwrap();
    signal(&mut control, "READY");
    let pairs: Vec<_> = listeners
        .into_iter()
        .enumerate()
        .map(|(i, s)| {
            if matches!(protocol, Protocol::Tcp) {
                let end = Instant::now() + Duration::from_secs(30);
                loop {
                    match s.accept() {
                        Ok((s, _)) => {
                            s.set_option(6, 1, 1).unwrap();
                            break pair(&ctx, s, protocol);
                        }
                        Err(NetError(11)) => ctx.retry(end),
                        Err(e) => panic!("accept {e}"),
                    }
                }
            } else {
                s.connect(format!("10.0.0.2:{}", 35000 + i).parse().unwrap())
                    .unwrap();
                pair(&ctx, s, protocol)
            }
        })
        .collect();
    let done = Arc::new(AtomicBool::new(false));
    let mut handles = Vec::new();
    let ready = Arc::new(Barrier::new(pairs.len() + 1));
    for (i, p) in pairs.into_iter().enumerate() {
        let done = done.clone();
        let ready = ready.clone();
        handles.push(std::thread::spawn(move || {
            let echo = mixed && i == flows;
            let mut buf = vec![0; if echo { 64 } else { size }];
            let mut bytes = 0u64;
            let mut units = 0u64;
            ready.wait();
            let mut last = Instant::now();
            let end = last + Duration::from_secs(30);
            if rtt {
                let data = vec![0x5a; size];
                for _ in 0..64 + iterations {
                    p.exact_recv(&p.a, &mut buf, end);
                    p.exact_send(&p.a, &data, end);
                }
            } else {
                loop {
                    match p.a.recv(&mut buf) {
                        Ok(0) => break,
                        Ok(n) if echo => {
                            // Runtime recv verifies the pattern in-place and
                            // returns the length without copying into buf.
                            p.exact_send(&p.a, &[0x5a; 64][..n], end);
                        }
                        Ok(n) => {
                            bytes += n as u64;
                            units += 1;
                            last = Instant::now();
                            if matches!(protocol, Protocol::Udp) {
                                assert_eq!(n, size);
                            }
                        }
                        Err(e) if e.kind() == io::ErrorKind::WouldBlock => {
                            if matches!(protocol, Protocol::Udp)
                                && done.load(Ordering::Acquire)
                                && last.elapsed() > Duration::from_millis(30)
                            {
                                break;
                            }
                            p.ctx.retry(end);
                        }
                        Err(e) => panic!("process receive {e}"),
                    }
                }
                if matches!(protocol, Protocol::Tcp) {
                    p.exact_send(&p.a, &[0x5a; 64], end);
                }
            }
            (bytes, units)
        }));
    }
    assert_eq!(line(&mut control, &ctx), "GO");
    ready.wait();
    signal(&mut control, "STARTED");
    // While workers drain data, retain and drive the fabric until the parent has
    // consumed every final ACK; closing immediately can strand Wire's tail.
    assert_eq!(line(&mut control, &ctx), "END");
    done.store(true, Ordering::Release);
    let counts: Vec<_> = handles.into_iter().map(|h| h.join().unwrap()).collect();
    report(&ctx, "server");
    signal(
        &mut control,
        &format!(
            "SUMMARY {} {}",
            counts.iter().map(|x| x.0).sum::<u64>(),
            counts.iter().map(|x| x.1).sum::<u64>()
        ),
    );
    assert_eq!(line(&mut control, &ctx), "FINISHED");
}
fn native_server(address: &str, flows: usize, size: usize) {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    socket2::SockRef::from(&listener).listen(512).unwrap();
    let mut control = BufReader::new(TcpStream::connect(address).unwrap());
    signal(
        &mut control,
        &format!("PORT {}", listener.local_addr().unwrap().port()),
    );
    let mut peers: Vec<_> = (0..flows).map(|_| listener.accept().unwrap().0).collect();
    let mut text = String::new();
    control.read_line(&mut text).unwrap();
    assert_eq!(text.trim(), "GO");
    let go = Arc::new(Barrier::new(flows + 1));
    let handles: Vec<_> = peers
        .drain(..)
        .map(|mut peer| {
            let go = go.clone();
            std::thread::spawn(move || {
                peer.set_read_timeout(Some(Duration::from_secs(30)))
                    .unwrap();
                peer.set_nodelay(true).unwrap();
                let mut buf = vec![0; size];
                let mut bytes = 0;
                let mut units = 0;
                go.wait();
                loop {
                    let n = peer.read(&mut buf).unwrap();
                    if n == 0 {
                        break;
                    }
                    assert!(buf[..n].iter().all(|b| *b == 0x5a));
                    bytes += n as u64;
                    units += 1;
                }
                peer.write_all(&[0x5a; 64]).unwrap();
                (bytes, units)
            })
        })
        .collect();
    go.wait();
    signal(&mut control, "STARTED");
    text.clear();
    control.read_line(&mut text).unwrap();
    assert_eq!(text.trim(), "END");
    let counts: Vec<_> = handles.into_iter().map(|h| h.join().unwrap()).collect();
    signal(
        &mut control,
        &format!(
            "SUMMARY {} {}",
            counts.iter().map(|x| x.0).sum::<u64>(),
            counts.iter().map(|x| x.1).sum::<u64>()
        ),
    );
    text.clear();
    control.read_line(&mut text).unwrap();
    assert_eq!(text.trim(), "FINISHED");
}
struct OwnedChild(Child);
impl Drop for OwnedChild {
    fn drop(&mut self) {
        if self.0.try_wait().unwrap().is_none() {
            let _ = self.0.kill();
            let _ = self.0.wait();
        }
    }
}
pub(super) fn child(args: &[String]) {
    server(args);
}
pub(super) fn row(
    case: Case,
    sample: usize,
    seconds: f64,
    iterations: usize,
    serial: u64,
    nat: bool,
) {
    let directory = std::env::temp_dir().join(format!("tnproc-{}-{serial}", std::process::id()));
    std::fs::create_dir(&directory).unwrap();
    let cleanup = Directory(directory.clone());
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    // The same fixture can be linked to two Runtime revisions to check
    // mixed-version Wire sessions in either direction.
    let peer = (!nat)
        .then(|| std::env::var_os("TRAMES_BENCH_WIRE_PEER"))
        .flatten()
        .map(PathBuf::from)
        .unwrap_or_else(|| std::env::current_exe().unwrap());
    let mut child = OwnedChild(
        Command::new(peer)
            .args([
                "--wire-child",
                &listener.local_addr().unwrap().to_string(),
                directory.to_str().unwrap(),
                case.protocol.name(),
                case.kind,
                &case.size.to_string(),
                &case.flows.to_string(),
                &iterations.to_string(),
                if nat { "nat" } else { "wire" },
            ])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .spawn()
            .unwrap(),
    );
    let ctx = context(&directory, 2, nat);
    let mut control = BufReader::new(listener.accept().unwrap().0);
    control
        .get_mut()
        .set_read_timeout(Some(Duration::from_millis(1)))
        .unwrap();
    let ready = line(&mut control, &ctx);
    let port: u16 = if nat {
        ready.strip_prefix("PORT ").unwrap().parse().unwrap()
    } else {
        assert_eq!(ready, "READY");
        34000
    };
    // The extra stream shares the two processes, interfaces and start
    // barrier. Only the bulk streams contribute to byte and call counts.
    let mixed = case.kind == "mixed";
    let pairs: Vec<_> = (0..case.flows + usize::from(mixed))
        .map(|i| {
            let s = ctx.networks[0]
                .socket(
                    2,
                    if matches!(case.protocol, Protocol::Tcp) {
                        1
                    } else {
                        2
                    },
                    0,
                )
                .unwrap();
            s.set_option(1, 7, 262144).unwrap();
            s.set_option(1, 8, 262144).unwrap();
            if !nat {
                s.bind(format!("10.0.0.2:{}", 35000 + i).parse().unwrap())
                    .unwrap();
            }
            let target: SocketAddr = if nat {
                format!("198.18.0.1:{port}")
            } else {
                format!("10.0.0.3:{}", port as usize + i)
            }
            .parse()
            .unwrap();
            match s.connect(target) {
                Ok(()) | Err(NetError(115)) => (),
                Err(e) => panic!("connect {e}"),
            }
            if matches!(case.protocol, Protocol::Tcp) {
                let end = Instant::now() + Duration::from_secs(30);
                while !s.connect_complete().unwrap() {
                    ctx.retry(end);
                }
                s.set_option(6, 1, 1).unwrap();
            }
            pair(&ctx, s, case.protocol)
        })
        .collect();
    if nat {
        assert_eq!(ctx._fabrics[0].stats().native_flows, case.flows);
    }
    signal(&mut control, "GO");
    assert_eq!(line(&mut control, &ctx), "STARTED");
    let start = Instant::now();
    let (sent, sent_units, times) = if case.kind == "rtt" {
        let p = &pairs[0];
        let data = vec![0x5a; case.size];
        let mut buf = vec![0; case.size];
        let end = start + Duration::from_secs(30);
        for _ in 0..64 {
            p.exact_send(&p.a, &data, end);
            p.exact_recv(&p.a, &mut buf, end);
        }
        let mut times = Vec::with_capacity(iterations);
        for _ in 0..iterations {
            let now = Instant::now();
            p.exact_send(&p.a, &data, end);
            p.exact_recv(&p.a, &mut buf, end);
            times.push(now.elapsed().as_nanos());
        }
        (
            (case.size * iterations * 2) as u64,
            (iterations * 2) as u64,
            times,
        )
    } else {
        let barrier = Arc::new(Barrier::new(pairs.len()));
        let started = Arc::new(OnceLock::new());
        let counts: Vec<_> = std::thread::scope(|scope| {
            let handles: Vec<_> = pairs
                .into_iter()
                .enumerate()
                .map(|(i, p)| {
                    let barrier = barrier.clone();
                    let started = started.clone();
                    scope.spawn(move || {
                        let data = vec![0x5a; case.size];
                        let mut bytes = 0;
                        let mut units = 0;
                        let mut echoes = Vec::new();
                        barrier.wait();
                        let start = *started.get_or_init(Instant::now);
                        let end = start + Duration::from_secs_f64(seconds);
                        while Instant::now() < end {
                            if mixed && i == case.flows {
                                let now = Instant::now();
                                let deadline = end + Duration::from_secs(30);
                                p.exact_send(&p.a, &data[..64], deadline);
                                p.exact_recv(&p.a, &mut [0; 64], deadline);
                                echoes.push(now.elapsed().as_nanos());
                                continue;
                            }
                            match p.a.send(&data) {
                                Ok(n) => {
                                    assert!(n != 0);
                                    bytes += n as u64;
                                    units += 1;
                                }
                                Err(e) if e.kind() == io::ErrorKind::WouldBlock => {
                                    p.ctx.retry(end + Duration::from_secs(30))
                                }
                                Err(e) => panic!("send {e}"),
                            }
                        }
                        if let Endpoint::Runtime(s) = &p.a
                            && matches!(p.protocol, Protocol::Tcp)
                        {
                            s.shutdown(1).unwrap();
                        }
                        if matches!(p.protocol, Protocol::Tcp) {
                            p.exact_recv(&p.a, &mut [0; 64], end + Duration::from_secs(30));
                        }
                        (bytes, units, echoes)
                    })
                })
                .collect();
            handles.into_iter().map(|h| h.join().unwrap()).collect()
        });
        (
            counts.iter().map(|x| x.0).sum(),
            counts.iter().map(|x| x.1).sum(),
            counts.into_iter().flat_map(|x| x.2).collect(),
        )
    };
    let elapsed = start.elapsed().as_secs_f64();
    signal(&mut control, "END");
    let summary = line(&mut control, &ctx);
    let parts: Vec<_> = summary.split_whitespace().collect();
    assert_eq!(parts[0], "SUMMARY");
    let received: u64 = if case.kind == "rtt" {
        sent
    } else {
        parts[1].parse().unwrap()
    };
    let received_units: u64 = if case.kind == "rtt" {
        sent_units
    } else {
        parts[2].parse().unwrap()
    };
    signal(&mut control, "FINISHED");
    assert!(child.0.wait().unwrap().success());
    if mixed {
        assert!(!times.is_empty());
        eprintln!("wire-echo samples={}", times.len());
    }
    report(&ctx, "client");
    if matches!(case.protocol, Protocol::Tcp) {
        assert_eq!(sent, received);
    }
    let mut times = times;
    times.sort_unstable();
    let percentile = |p: usize| {
        if times.is_empty() {
            0.
        } else {
            times[(times.len() * p / 100).min(times.len() - 1)] as f64 / 1000.
        }
    };
    println!(
        "{},{},{},{},{},{},{elapsed:.6},{sent},{received},{sent_units},{received_units},{:.3},{:.3},ok",
        ctx.path.name(),
        case.protocol.name(),
        case.kind,
        case.size,
        case.flows,
        sample,
        percentile(50),
        percentile(99)
    );
    drop(ctx);
    drop(cleanup);
}
struct Directory(PathBuf);
impl Drop for Directory {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}
