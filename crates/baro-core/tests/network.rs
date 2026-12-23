use baro_core::lens::{evaluate, evaluate_subsystems};
use baro_core::network::{Direction, InterfaceInterval, InterfaceKind, NetworkTracker};
use baro_core::protocol::{
    DeltaDecoder, DeltaEncoder, ProtocolError, check_protocol_version, read_frame, write_frame,
};
use baro_core::sim::SimCollector;
use baro_core::types::{HealthState, Lens, NetworkMetrics};

fn traffic(
    name: &str,
    kind: InterfaceKind,
    direction: Direction,
    packets: u64,
    drops: u64,
) -> InterfaceInterval {
    InterfaceInterval {
        interface: name.into(),
        kind,
        direction,
        packets,
        drops,
        errors: 0,
    }
}

#[test]
fn sustained_interface_degradation_requires_volume_duration_and_known_link() {
    let mut tracker = NetworkTracker::default();
    for _ in 0..6 {
        let samples = [
            traffic(
                "fast",
                InterfaceKind::Ethernet,
                Direction::Receive,
                100_000,
                5,
            ),
            traffic("idle", InterfaceKind::Ethernet, Direction::Receive, 10, 5),
            traffic(
                "virtual",
                InterfaceKind::Unknown,
                Direction::Receive,
                200,
                30,
            ),
        ];
        let evidence = tracker.observe(samples, 1000).expect("observation");
        assert_eq!(evidence.health, HealthState::Notice);
    }
    let high = traffic("wifi", InterfaceKind::Wireless, Direction::Transmit, 200, 8);
    let busy = traffic(
        "ethernet",
        InterfaceKind::Ethernet,
        Direction::Transmit,
        100_000,
        0,
    );
    for _ in 0..2 {
        assert_eq!(
            tracker
                .observe([high.clone(), busy.clone()], 1000)
                .expect("pending")
                .health,
            HealthState::Notice
        );
    }
    let evidence = tracker
        .observe([high.clone(), busy], 1000)
        .expect("confirmed");
    assert_eq!(evidence.health, HealthState::Pressured);
    assert_eq!(evidence.interval.interface, "wifi");
    assert_eq!(evidence.interval.direction, Direction::Transmit);
    assert_eq!(evidence.interval.packets, 200);
    assert_eq!(evidence.sustained_ms, 3000);
    assert!(evidence.detail().contains("3.8%"));
    // A quiet interval alone cannot drop a confirmed warning.
    let quiet = traffic("wifi", InterfaceKind::Wireless, Direction::Transmit, 200, 0);
    for _ in 0..2 {
        let recovery = tracker.observe([quiet.clone()], 1000).expect("recovering");
        assert_eq!(recovery.health, HealthState::Pressured);
        assert!(recovery.recovering);
    }
    assert_eq!(
        tracker.observe([quiet], 1000).expect("recovered").health,
        HealthState::Healthy
    );
    assert_eq!(
        tracker.observe([high], 1000).expect("pending").health,
        HealthState::Notice
    );
}

#[test]
fn gaps_and_direction_changes_do_not_confirm_degradation() {
    let mut tracker = NetworkTracker::default();
    for i in 0..6 {
        let direction = if i % 2 == 0 {
            Direction::Receive
        } else {
            Direction::Transmit
        };
        let sample = traffic("en0", InterfaceKind::Physical, direction, 200, 15);
        assert_eq!(
            tracker.observe([sample], 1000).expect("observation").health,
            HealthState::Notice
        );
    }
    let sample = traffic("en0", InterfaceKind::Physical, Direction::Receive, 200, 15);
    for _ in 0..8 {
        assert_eq!(
            tracker
                .observe([sample.clone()], 100)
                .expect("short")
                .health,
            HealthState::Notice
        );
    }
    assert_eq!(
        tracker
            .observe([sample.clone()], 15_000)
            .expect("gap")
            .health,
        HealthState::Notice
    );
    assert_eq!(
        tracker
            .observe([sample.clone()], 1000)
            .expect("pending")
            .health,
        HealthState::Notice
    );
    assert!(tracker.observe([], 1000).is_none());
    assert_eq!(
        tracker.observe([sample], 1000).expect("pending").health,
        HealthState::Notice
    );
}

#[test]
fn network_evidence_round_trips_and_is_used_for_deterministic_replay() {
    let mut tracker = NetworkTracker::default();
    let sample = traffic("eth0", InterfaceKind::Physical, Direction::Receive, 100, 30);
    let mut frames = SimCollector::new(1).preseed_history(2);
    let original = frames.remove(0);
    let mut current = frames.remove(0);
    current.network.drops_per_sec = 30;
    for _ in 0..3 {
        current.network.evidence = tracker.observe([sample.clone()], 1000);
    }
    assert_eq!(
        evaluate_subsystems(&current).network,
        HealthState::Pressured
    );
    let view = evaluate(&current, Lens::General);
    assert_eq!(
        view.pressure_context.domain,
        baro_core::workloads::PressureDomain::None
    );
    assert!(
        view.anomaly
            .expect("network warning")
            .detail
            .contains("eth0")
    );
    let mut encoder = DeltaEncoder::new();
    let mut decoder = DeltaDecoder::new();
    for snapshot in [original, current] {
        let mut bytes = Vec::new();
        write_frame(&mut bytes, &encoder.encode(&snapshot)).expect("encode");
        let replayed = decoder
            .decode(
                read_frame(&mut bytes.as_slice())
                    .expect("decode")
                    .expect("frame"),
            )
            .expect("snapshot");
        assert_eq!(replayed.network, snapshot.network);
        assert_eq!(
            evaluate_subsystems(&replayed).network,
            evaluate_subsystems(&snapshot).network
        );
    }
    assert!(matches!(
        check_protocol_version(2),
        Err(ProtocolError::VersionMismatch {
            server: 3,
            client: 2
        })
    ));
    let metrics: NetworkMetrics = serde_json::from_str(
        r#"{"recv_bytes_per_sec":1,"send_bytes_per_sec":2,"drops_per_sec":3,"errs_per_sec":0}"#,
    )
    .expect("legacy JSON");
    assert!(metrics.evidence.is_none());
}

#[test]
fn peak_selection_finds_the_strongest_confirmed_interval_before_recovery() {
    let mut tracker = NetworkTracker::default();
    let mut history = baro_core::history::HistoryStore::default_five_minutes();
    let mut sample = SimCollector::new(1).preseed_history(1).remove(0);
    for drops in [8, 8, 60, 8, 1] {
        sample.timestamp_ms += 1000;
        sample.network.drops_per_sec = drops;
        let packets = if drops == 1 { 0 } else { 200 };
        let interval = traffic(
            "eth0",
            InterfaceKind::Ethernet,
            Direction::Receive,
            packets,
            drops,
        );
        sample.network.evidence = tracker.observe([interval], 1000);
        history.push(sample.clone());
    }
    assert_eq!(history.find_peak_spike_index(), Some(2));
}

#[test]
fn network_rate_thresholds_support_fast_and_slow_sampling() {
    let high_fast = traffic("eth0", InterfaceKind::Ethernet, Direction::Receive, 50, 2);
    let mut tracker = NetworkTracker::default();
    for _ in 0..59 {
        let pending = tracker.observe([high_fast.clone()], 50).expect("50 ms");
        assert_eq!(pending.health, HealthState::Notice);
    }
    let confirmed = tracker.observe([high_fast], 50).expect("three seconds");
    assert_eq!(confirmed.health, HealthState::Pressured);
    assert_eq!(confirmed.sustained_ms, 3000);

    let high_slow = traffic(
        "eth0",
        InterfaceKind::Ethernet,
        Direction::Receive,
        4_000,
        600,
    );
    let mut tracker = NetworkTracker::default();
    for _ in 0..2 {
        let pending = tracker.observe([high_slow.clone()], 20_000).expect("20 s");
        assert_eq!(pending.health, HealthState::Notice);
    }
    let confirmed = tracker
        .observe([high_slow.clone()], 20_000)
        .expect("three intervals");
    assert_eq!(confirmed.health, HealthState::Pressured);
    assert_eq!(confirmed.sustained_ms, 60_000);
    let gap = tracker.observe([high_slow], 90_000).expect("gap");
    assert_eq!(gap.health, HealthState::Notice);
    assert_eq!(gap.sustained_ms, 0);
}

#[test]
fn held_warnings_do_not_claim_unbroken_pressure_or_outrank_current_evidence() {
    let first = traffic("eth0", InterfaceKind::Ethernet, Direction::Receive, 200, 8);
    let second = traffic("eth1", InterfaceKind::Ethernet, Direction::Receive, 200, 8);
    let mut tracker = NetworkTracker::default();
    for _ in 0..3 {
        let _ = tracker.observe([first.clone(), second.clone()], 1_000);
    }
    let low_volume = traffic("eth0", InterfaceKind::Ethernet, Direction::Receive, 0, 1);
    let evidence = tracker
        .observe([low_volume.clone(), second], 1_000)
        .expect("current pressure");
    assert_eq!(evidence.interval.interface, "eth1");
    assert!(!evidence.recovering);
    let held = tracker.observe([low_volume], 1_000).expect("held warning");
    assert_eq!(held.health, HealthState::Pressured);
    assert!(held.recovering);
    assert_eq!(held.sustained_ms, 0);
    assert!(held.detail().contains("warning held"));
    assert!(!held.detail().contains("sustained"));

    let midrange = traffic(
        "eth0",
        InterfaceKind::Ethernet,
        Direction::Receive,
        1_000,
        10,
    );
    for _ in 0..4 {
        let held = tracker
            .observe([midrange.clone()], 1_000)
            .expect("midrange");
        assert_eq!(held.health, HealthState::Pressured);
        assert!(held.recovering);
        assert_eq!(held.sustained_ms, 0);
    }
    let returned = tracker.observe([first], 1_000).expect("renewed pressure");
    assert_eq!(returned.health, HealthState::Pressured);
    assert!(!returned.recovering);
    assert_eq!(returned.sustained_ms, 1_000);
}

#[test]
fn discrete_subsecond_events_confirm_and_recover_on_complete_observations() {
    let mut tracker = NetworkTracker::default();
    let mut history = baro_core::history::HistoryStore::default_five_minutes();
    let mut frame = SimCollector::new(1).preseed_history(1).remove(0);
    for i in 0..60 {
        let sample = traffic(
            "wifi",
            InterfaceKind::Wireless,
            Direction::Receive,
            10,
            i % 2,
        );
        let evidence = tracker.observe([sample], 50).expect("observed");
        let expected = if i == 0 {
            HealthState::Healthy
        } else if i == 59 {
            HealthState::Pressured
        } else {
            HealthState::Notice
        };
        assert_eq!(evidence.health, expected, "tick {i}");
        if i == 59 {
            assert_eq!(evidence.interval.packets, 200);
            assert_eq!(evidence.interval.drops, 10);
            assert_eq!(evidence.interval_ms, 1000);
            assert_eq!(evidence.sustained_ms, 3000);
            assert_eq!(evidence.age_ms, 0);
            frame.network.evidence = Some(evidence);
            history.push(frame.clone());
        }
    }
    for i in 0..60 {
        let quiet = traffic("wifi", InterfaceKind::Wireless, Direction::Receive, 10, 0);
        let evidence = tracker.observe([quiet], 50).expect("recovery");
        assert_eq!(
            evidence.health,
            if i == 59 {
                HealthState::Healthy
            } else {
                HealthState::Pressured
            },
            "recovery tick {i}",
        );
        assert_eq!(evidence.age_ms, ((i + 1) % 20) * 50);
        assert_eq!(evidence.interval_ms, 1000);
        if i < 19 {
            assert_eq!(evidence.interval.drops, 10);
            assert!(!evidence.recovering);
        }
        if (19..59).contains(&i) {
            assert!(evidence.recovering);
            assert_eq!(evidence.interval.drops, 0);
            assert_eq!(evidence.sustained_ms, 0);
        }
        frame.timestamp_ms += 50;
        frame.network.evidence = Some(evidence);
        history.push(frame.clone());
    }
    assert_eq!(history.find_peak_spike_index(), Some(0));
}

#[test]
fn a_gap_discards_partial_counter_observations() {
    let mut tracker = NetworkTracker::default();
    let sample = traffic("eth0", InterfaceKind::Ethernet, Direction::Receive, 10, 1);
    for _ in 0..59 {
        let _ = tracker.observe([sample.clone()], 50);
    }
    let gap = tracker.observe([sample.clone()], 3_000).expect("gap");
    assert_eq!(gap.health, HealthState::Notice);
    assert_eq!(gap.sustained_ms, 0);
    for _ in 0..59 {
        let evidence = tracker.observe([sample.clone()], 50).expect("fresh streak");
        assert_eq!(evidence.health, HealthState::Notice);
    }
    let confirmed = tracker.observe([sample], 50).expect("fresh three seconds");
    assert_eq!(confirmed.health, HealthState::Pressured);
    assert_eq!(confirmed.interval.packets, 200);
    assert_eq!(confirmed.interval.drops, 20);
    assert_eq!(confirmed.sustained_ms, 3000);
}
