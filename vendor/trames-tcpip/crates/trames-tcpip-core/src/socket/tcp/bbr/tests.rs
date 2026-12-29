use super::*;
fn ms(n: u64) -> Instant {
    Instant::from_millis(n)
}

#[test]
fn compressed_round_opener_does_not_pin_bandwidth_or_double_count_a_round() {
    let mut m = Model::default();
    m.info.minimum_rtt_us = Some(20_000);
    let mut observe = |interval_us, rate, round_start, limited| {
        let rotated = m.observe(
            sampler::Sample {
                rate,
                interval_us,
                limited,
                round_start,
            },
            1000,
        );
        (rotated, m.info.bandwidth_bytes_per_second)
    };
    assert_eq!(observe(20_000, 500_000, true, false), (true, 500_000));
    for _ in 0..WINDOW {
        assert_eq!(observe(20_000, 25_000, true, true), (false, 500_000));
    }
    for i in 1..=WINDOW {
        assert_eq!(observe(10_000, 900_000, true, false), (false, 500_000));
        let best = if i == WINDOW { 50_000 } else { 500_000 };
        assert_eq!(observe(20_000, 50_000, false, false), (true, best));
        assert_eq!(observe(20_000, 50_000, false, false), (false, best));
    }
}

#[test]
fn a_drained_queue_allows_bounded_reprobing_without_restoring_the_old_rate() {
    let mut m = Model {
        filled: true,
        ..Model::default()
    };
    m.probe_bw(ms(0), 0);
    m.info.minimum_rtt_us = Some(20_000);
    m.info.bandwidth_bytes_per_second = 200_000;
    m.reprobe.observe(1, 1_000_000, 200_000, false);
    assert!(!m.reprobe.begin(2, 200_000));
    m.reprobe.observe(2, 1_000_000, 200_000, true);
    assert!(m.reprobe.begin(3, 200_000));
    m.cycle = 0;
    assert_eq!(m.rate(65536, 20_000), 250_000);
    m.info.rounds = 4;
    m.advance(ms(20), 0, 0, 0, 1000);
    assert_eq!(m.cycle, 1);
    m.advance(ms(40), 0, 0, 0, 1000);
    assert_eq!(m.cycle, 0);
    m.info.bandwidth_bytes_per_second = 240_000;
    m.advance(ms(60), 0, 0, 0, 1000);
    assert_eq!(m.cycle, 0);
    m.info.rounds = 15;
    m.advance(ms(80), 0, 0, 0, 1000);
    assert!(!m.reprobe.active());
    assert!(!m.reprobe.begin(16, 240_000));
    m.reprobe.observe(16, 1_000_000, 200_000, true);
    assert!(m.reprobe.begin(17, 200_000));
    m.reduce(4000, 1000, 10000, CongestionEvent::Ecn);
    assert!(!m.reprobe.active());
}

fn deliver(model: &mut Model, cwnd: &mut usize, at: u64, pipe: usize, limited: bool, n: usize) {
    let end = (at as u32).wrapping_mul(50_000);
    if pipe == 0 {
        model.restart(ms(at - 20), end.wrapping_sub(n as u32), cwnd);
    }
    model.send(ms(at - 20), end.wrapping_sub(n as u32), n, pipe, limited);
    let d = Delivery {
        bytes: n,
        rtt_us: Some(20_000),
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
    assert_eq!(m.rate(cwnd, 20_000), 173_500);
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
    m.observe(
        sampler::Sample {
            interval_us: 5_000,
            rate: 10_000_000,
            limited: false,
            round_start: true,
        },
        1000,
    );
    assert_eq!(m.info.bandwidth_bytes_per_second, 500_000);
    assert_eq!(m.info.phase, BbrPhase::Startup);
    for at in (4100..=5200).step_by(100) {
        deliver(&mut m, &mut cwnd, at, 0, false, 1000);
    }
    assert_eq!(m.info.bandwidth_bytes_per_second, 50_000);
    assert_eq!(m.reduce(5000, 1000, cwnd, CongestionEvent::Timeout), 1000);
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
        rtt_us: Some(10_000),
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
fn pacing_window_can_finish_a_high_gain_probe_after_a_full_rtt() {
    let mut model = Model::default();
    model.info.phase = BbrPhase::ProbeBw;
    model.info.bandwidth_bytes_per_second = 10_000_000;
    model.info.minimum_rtt_us = Some(80_000);
    model.advance(ms(80), 0, 300_000, 301_000, 1000);
    assert_eq!(model.cycle, 0);
    model.cycle_start = ms(80);
    model.probe_limited();
    model.advance(ms(159), 0, 300_000, 301_000, 1000);
    assert_eq!(model.cycle, 0);
    model.advance(ms(160), 0, 300_000, 301_000, 1000);
    assert_eq!(model.cycle, 1);
    assert!(!model.probe_limited);
}

#[test]
fn tiny_first_message_does_not_rate_limit_following_bulk_data() {
    let mut m = Model::default();
    let mut cwnd = 14_600;
    let initial = m.rate(cwnd, 20_000);
    m.transmitting(Some(initial));
    deliver(&mut m, &mut cwnd, 20, 0, true, 1);
    assert_eq!(m.info.bandwidth_bytes_per_second, 50);
    assert_eq!(m.rate(cwnd, 25_000), initial);
}

#[test]
fn congestion_caps_a_plateau_until_new_delivery_rounds() {
    let mut model = Model::default();
    let mut cwnd = 10_000;
    deliver(&mut model, &mut cwnd, 20, 0, false, 10_000);
    assert_eq!(
        model.reduce(10_000, 1000, cwnd, CongestionEvent::Loss),
        9000
    );
    assert_eq!(model.info.phase, BbrPhase::Startup);
    deliver(&mut model, &mut cwnd, 40, 0, false, 10_000);
    assert_eq!(
        model.reduce(20_000, 1000, cwnd, CongestionEvent::Loss),
        19_000
    );
    assert_eq!(model.inflight_limit, None);
    assert_eq!(
        model.reduce(20_000, 1000, cwnd, CongestionEvent::Ecn),
        14_000
    );
    assert_eq!(model.info.phase, BbrPhase::Drain);
    for (limited, round_start) in [(true, true), (false, false)] {
        model.observe(
            sampler::Sample {
                interval_us: 20_000,
                rate: 500_000,
                limited,
                round_start,
            },
            1000,
        );
        assert_eq!(model.inflight_limit, Some(14_000));
    }
    deliver(&mut model, &mut cwnd, 60, 0, false, 10_000);
    assert_eq!(cwnd, 15_000);
    assert_eq!(model.info.bandwidth_bytes_per_second, 500_000);
}

#[test]
fn loss_requires_queueing_over_a_whole_delivery_round() {
    for low_sample in [true, false] {
        let mut m = Model::default();
        let mut cwnd = 10_000;
        deliver(&mut m, &mut cwnd, 20, 0, false, 10_000);
        // Two packets were in flight together. A delay spike on just
        // the later ACK must not count as a whole congested round.
        for seq in [1_000_000, 1_005_000] {
            m.send(ms(20), seq, 5000, 10_000, false);
        }
        for (ack, at) in [
            (1_005_000, if low_sample { 45 } else { 46 }),
            (1_010_000, 50),
        ] {
            let d = Delivery {
                bytes: 5000,
                rtt_us: Some((at - 20) * 1000),
                latest: Some((ack, ms(20))),
            };
            m.ack(ms(at), ack, 10_000, 1000, &d, &mut cwnd);
        }
        assert_eq!(m.queued_rtt_us, None);
        deliver(&mut m, &mut cwnd, 70, 0, false, 10_000);
        assert_eq!(m.queued_rtt_us.is_some(), !low_sample);
        let reduced = m.reduce(20_000, 1000, cwnd, CongestionEvent::Loss);
        if low_sample {
            assert_eq!(reduced, 19_000);
            assert_eq!(m.inflight_limit, None);
            assert_eq!(m.info.phase, BbrPhase::Startup);
        } else {
            assert_eq!(reduced, 14_000);
            assert_eq!(m.inflight_limit, Some(14_000));
            assert_eq!(m.info.phase, BbrPhase::Drain);
        }
        assert_eq!(m.reduce(20_000, 1000, cwnd, CongestionEvent::Timeout), 1000);
    }
}

#[test]
fn standing_delay_only_adjusts_the_window_and_respects_congestion_limits() {
    let mut m = Model::default();
    m.info.bandwidth_bytes_per_second = 1_000_000;
    m.info.minimum_rtt_us = Some(80_000);
    let pace = m.rate(100_000, 80_000);
    assert_eq!(m.target(CWND_GAIN, 1000), 163_000);
    m.queued_rtt_us = Some(160_000);
    assert_eq!(m.target(CWND_GAIN, 1000), 243_000);
    m.queued_rtt_us = Some(800_000);
    assert_eq!(m.target(CWND_GAIN, 1000), 323_000);
    assert_eq!(m.target(1000, 1000), 83_000);
    assert_eq!(m.rate(100_000, 80_000), pace);
    m.inflight_limit = Some(100_000);
    assert_eq!(m.bound(m.target(CWND_GAIN, 1000)), 100_000);
}
#[test]
fn ack_aggregation_ages_on_measured_rounds_and_respects_caps() {
    let mut a = aggregation::Aggregation::default();
    let bw = 1_000_000;
    for i in 0..100 {
        a.update(ms(i), bw, 1000, 100_000, 0);
    }
    assert_eq!(a.allowance(bw, 1000), 0);
    // Both ACKs arrive in one millisecond of the same epoch. The rate
    // model accounts for the 1000 bytes expected during that interval.
    a.update(ms(200), bw, 10_000, 15_000, 0);
    a.update(ms(201), bw, 4_000, 15_000, 0);
    assert_eq!(a.allowance(bw, 1000), 13_000);
    a.update(ms(201), bw, 25_000, 15_000, 0);
    assert_eq!(a.allowance(bw, 1000), 15_000);
    assert_eq!(a.allowance(50_000, 1000), 5000);
    for slot in 1..WINDOW {
        a.rotate(slot);
        assert_eq!(a.allowance(bw, 1000), 15_000);
    }
    a.rotate(0);
    assert_eq!(a.allowance(bw, 1000), 0);
    a.update(
        Instant::from_micros(u64::MAX),
        u64::MAX,
        usize::MAX,
        usize::MAX,
        0,
    );
    assert_eq!(a.allowance(u64::MAX, 1000), 0);
    assert_eq!(a.allowance(10_000_000_000, 1000), 1_000_000_000);
}

#[test]
fn ack_allowance_only_changes_probe_bw_window_and_resets_after_feedback() {
    let mut s = Socket::new(65536, 65536);
    assert_eq!(s.bbr_ack_allowance(), None);
    s.set_congestion_control(super::super::CongestionControl::Bbr);
    assert_eq!(s.bbr_ack_allowance(), Some(0));
    let m = s.path.bbr.as_mut().unwrap();
    m.info.minimum_rtt_us = Some(20_000);
    m.info.bandwidth_bytes_per_second = 1_000_000;
    m.filled = true;
    m.probe_bw(ms(0), 0);
    let old = m.target(CWND_GAIN, 1000);
    let rate = m.rate(60_000, 20_000);
    let drain = m.target(1000, 1000);
    let probe = m.target(GAINS[0], 1000);
    m.aggregation.update(ms(0), 1_000_000, 20_000, 60_000, 0);
    assert_eq!(m.rate(60_000, 20_000), rate);
    assert_eq!(m.target(1000, 1000), drain);
    assert_eq!(m.target(GAINS[0], 1000), probe);
    assert_eq!(m.target(CWND_GAIN, 1000), old + 20_000);
    m.inflight_limit = Some(18_000);
    assert_eq!(m.bound(m.target(CWND_GAIN, 1000)), 18_000);
    for phase in [BbrPhase::Startup, BbrPhase::Drain, BbrPhase::ProbeRtt] {
        m.info.phase = phase;
        assert_eq!(m.ack_allowance(1000), 0);
    }
    m.info.phase = BbrPhase::ProbeBw;
    assert_eq!(s.bbr_ack_allowance(), Some(20_000));
    let m = s.path.bbr.as_mut().unwrap();
    for event in [
        CongestionEvent::Ecn,
        CongestionEvent::Loss,
        CongestionEvent::Timeout,
    ] {
        m.aggregation.update(ms(1), 1_000_000, 20_000, 60_000, 0);
        m.reduce(60_000, 1000, 60_000, event);
        assert_eq!(m.ack_allowance(1000), 0);
    }
    m.aggregation.update(ms(1), 1_000_000, 20_000, 60_000, 0);
    m.last_delivery = Some(ms(1));
    let mut cwnd = 60_000;
    m.restart(ms(21), 0, &mut cwnd);
    m.send(ms(21), 0, 1000, 0, true);
    assert_eq!(m.ack_allowance(1000), 0);
    deliver(m, &mut cwnd, 51, 0, true, 20_000);
    assert_eq!(m.ack_allowance(1000), 0);
    s.set_congestion_control(super::super::CongestionControl::Cubic);
    assert_eq!(s.bbr_ack_allowance(), None);
}
#[test]
fn idle_restart_uses_the_model_rate_before_the_first_new_budget() {
    for phase in [BbrPhase::ProbeBw, BbrPhase::Drain, BbrPhase::ProbeRtt] {
        let mut m = Model {
            info: BbrInfo {
                phase,
                minimum_rtt_us: Some(20_000),
                minimum_rtt_ms: Some(20),
                bandwidth_bytes_per_second: 500_000,
                rounds: 12,
            },
            filled: true,
            last_delivery: Some(ms(30)),
            inflight_limit: Some(16_000),
            saved_cwnd: 23_000,
            probe: (phase == BbrPhase::ProbeRtt).then_some((ms(22), 11)),
            queued_rtt_us: Some(90_000),
            round_min_us: Some(60_000),
            ..Default::default()
        };
        m.rates[0] = 500_000;
        let mut cwnd = if phase == BbrPhase::ProbeRtt {
            4_000
        } else {
            16_000
        };
        m.restart(ms(49), 17, &mut cwnd);
        assert!(!m.idle_resume);
        assert_eq!(m.info.phase, phase);
        if phase == BbrPhase::ProbeRtt {
            m.restart(ms(229), 17, &mut cwnd);
            assert_eq!(m.info.phase, phase);
            assert_eq!(cwnd, 4_000);
        }
        m.restart(ms(20_030), 17, &mut cwnd);
        assert_eq!(m.info.phase, BbrPhase::ProbeBw);
        assert_eq!(cwnd, 16_000);
        assert_eq!(m.rate(cwnd, 20_000), 500_000);
        assert_eq!(m.cycle_start, ms(20_030));
        assert!(m.round_min_us.is_none() && m.queued_rtt_us.is_none());
        assert!(m.probe.is_none());
        assert_eq!(m.min_at, Instant::ZERO);
        m.send(ms(20_030), 17, 8_000, 0, true);
        let d = Delivery {
            bytes: 8_000,
            rtt_us: Some(22_000),
            latest: Some((8017, ms(20_030))),
        };
        m.ack(ms(20_052), 8017, 0, 1000, &d, &mut cwnd);
        assert!(!m.idle_resume);
        assert_eq!(m.info.phase, BbrPhase::ProbeBw);
        assert_eq!(m.info.minimum_rtt_us, Some(22_000));
        assert_eq!(m.min_at, ms(20_052));
        assert_eq!(m.info.bandwidth_bytes_per_second, 500_000);
        assert!(cwnd <= 16_000);
    }
}
