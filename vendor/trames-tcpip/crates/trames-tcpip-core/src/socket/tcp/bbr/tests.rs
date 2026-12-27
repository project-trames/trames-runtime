use super::*;
fn ms(n: u64) -> Instant {
    Instant::from_millis(n)
}

fn deliver(model: &mut Model, cwnd: &mut usize, at: u64, pipe: usize, limited: bool, n: usize) {
    let end = (at as u32).wrapping_mul(50_000);
    model.send(ms(at - 20), end.wrapping_sub(n as u32), n, pipe, limited);
    let d = Delivery {
        bytes: n,
        rtt: Some(20),
        latest: Some((end, ms(at - 20))),
    };
    model.ack(ms(at), end, pipe, 1000, &d, cwnd);
}

#[test]
fn plateau_drains_cycles_and_refreshes_rtt_without_an_idle_timer() {
    let mut m = Model::default();
    let mut cwnd = 10_000;
    for at in [20, 40, 60] {
        deliver(&mut m, &mut cwnd, at, 0, false, 10000);
        assert_eq!(m.info.phase, BbrPhase::Startup);
    }
    deliver(&mut m, &mut cwnd, 80, 30_000, false, 10_000);
    assert_eq!(m.info.bandwidth_bytes_per_second, 500_000);
    assert_eq!(m.info.phase, BbrPhase::Drain);
    assert_eq!(m.rate(cwnd, 20), 173_500);
    deliver(&mut m, &mut cwnd, 100, 5_000, false, 10_000);
    assert_eq!(m.info.phase, BbrPhase::ProbeBw);
    let mut observed = [false; GAINS.len()];
    for at in (120..=360).step_by(20) {
        observed[m.cycle] = true;
        deliver(&mut m, &mut cwnd, at, 10_000, false, 10_000);
    }
    assert!(observed.iter().all(|b| *b));
    let saved = cwnd;
    deliver(&mut m, &mut cwnd, 10_021, 1000, false, 10_000);
    assert_eq!(m.info.phase, BbrPhase::ProbeRtt);
    assert_eq!(cwnd, 4000);
    deliver(&mut m, &mut cwnd, 10_220, 1000, true, 1000);
    assert_eq!(m.info.phase, BbrPhase::ProbeRtt);
    deliver(&mut m, &mut cwnd, 10_241, 1000, true, 1000);
    assert_eq!(m.info.phase, BbrPhase::ProbeBw);
    assert_eq!(cwnd, saved);
    deliver(&mut m, &mut cwnd, 25_000, 0, true, 500);
    assert_eq!(m.info.phase, BbrPhase::ProbeBw);
    assert_eq!(m.info.bandwidth_bytes_per_second, 500_000);
}
#[test]
fn application_pauses_and_compressed_acks_do_not_replace_estimate() {
    let mut m = Model::default();
    let mut cwnd = 10000;
    deliver(&mut m, &mut cwnd, 20, 0, false, 10_000);
    for at in (200..=4000).step_by(100) {
        deliver(&mut m, &mut cwnd, at, 0, true, 1000);
    }
    m.observe(sampler::Sample {
        interval_ms: 5,
        rate: 10_000_000,
        limited: false,
        round_start: true,
    });
    assert_eq!(m.info.bandwidth_bytes_per_second, 500_000);
    assert_eq!(m.info.phase, BbrPhase::Startup);
    for at in (4100..=5200).step_by(100) {
        deliver(&mut m, &mut cwnd, at, 0, false, 1000);
    }
    assert_eq!(m.info.bandwidth_bytes_per_second, 50_000);
    assert_eq!(m.loss(5000, 1000, cwnd, true), 1000);
    deliver(&mut m, &mut cwnd, 5500, 0, false, 8000);
    assert_eq!(m.info.bandwidth_bytes_per_second, 400_000);
}
#[test]
fn selective_partial_delivery_across_wrap_counts_each_byte_once() {
    let mut s = Sampler::default();
    s.send(ms(0), u32::MAX - 999, 2000, 0, false);
    s.send(ms(1), 1000, 1000, 2000, false);
    let mut d = Delivery {
        bytes: 500,
        rtt: Some(10),
        latest: Some((1500, ms(1))),
    };
    let first = s.acknowledge(ms(11), u32::MAX - 999, &d).unwrap();
    assert!(first.round_start);
    assert_eq!(first.rate, 500_000 / 11);
    d.latest = Some((2000, ms(1)));
    d.bytes = 2500;
    let rest = s.acknowledge(ms(12), 2000, &d).unwrap();
    assert!(!rest.round_start);
    assert_eq!(rest.rate, 250_000);
    assert!(s.acknowledge(ms(13), 2000, &Delivery::default()).is_none());
    s.send(ms(2000), 2000, 1000, 0, true);
    d.latest = Some((3000, ms(2000)));
    d.bytes = 1000;
    let after_idle = s.acknowledge(ms(2010), 3000, &d).unwrap();
    assert!(after_idle.round_start && after_idle.limited);
    assert_eq!(after_idle.rate, 100000);
}

#[test]
fn tiny_first_message_does_not_rate_limit_following_bulk_data() {
    let mut m = Model::default();
    let mut cwnd = 14_600;
    let initial = m.rate(cwnd, 20);
    m.transmitting(Some(initial));
    deliver(&mut m, &mut cwnd, 20, 0, true, 1);
    assert_eq!(m.info.bandwidth_bytes_per_second, 50);
    assert_eq!(m.rate(cwnd, 25), initial);
}
