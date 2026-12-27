use bittorrent_sim::sim::{
    delivery_latency_ms, reserve_transfer, transfer_time_ms, EventQueue, LinkState, SimClock,
    SimError, Swarm, SwarmConfig, TorrentMeta,
};

#[test]
fn clock_rejects_backward_time_jumps() {
    let mut clock = SimClock::new();
    assert_eq!(clock.now_ms(), 0);
    assert!(clock.advance_to(100).is_ok());
    assert!(clock.advance_to(100).is_ok());
    assert_eq!(
        clock.advance_to(99),
        Err(SimError::ClockMovedBackwards {
            current_ms: 100,
            target_ms: 99,
        })
    );
}

#[test]
fn event_queue_breaks_ties_deterministically_by_seq_id() {
    let mut q = EventQueue::new();
    q.push(50, "c").expect("push c");
    q.push(10, "a1").expect("push a1");
    q.push(10, "a2").expect("push a2");
    q.push(10, "a3").expect("push a3");
    q.push(25, "b").expect("push b");

    let mut order = Vec::new();
    while let Some(ev) = q.pop() {
        order.push((ev.time_ms, ev.seq_id, ev.payload));
    }
    assert_eq!(
        order,
        vec![
            (10, 1, "a1"),
            (10, 2, "a2"),
            (10, 3, "a3"),
            (25, 4, "b"),
            (50, 0, "c"),
        ]
    );
}

#[test]
fn link_model_formula_and_disjoint_bandwidth_reservations() {
    // 4096 bytes at min(64 kbps, 256 kbps) = 64,000 bps -> 4096 * 8000 / 64000 = 512 ms.
    assert_eq!(transfer_time_ms(4096, 64, 256), Ok(512));
    assert_eq!(delivery_latency_ms(4096, 64, 256, 40), Ok(532));

    let cfg = SwarmConfig {
        up_kbps: 64,
        down_kbps: 256,
        rtt_ms: 40,
        ..SwarmConfig::default()
    };
    let mut sender = LinkState::default();
    let mut r1 = LinkState::default();
    let mut r2 = LinkState::default();

    let s1 = reserve_transfer(10, 4096, &mut sender, &mut r1, &cfg).expect("s1");
    let s2 = reserve_transfer(10, 4096, &mut sender, &mut r2, &cfg).expect("s2");

    // Sender uplink slots must be strictly non-overlapping.
    assert_eq!(s1.start_ms, 10);
    assert_eq!(s1.finish_ms, 522);
    assert_eq!(s1.deliver_ms, 542);
    assert!(s2.start_ms >= s1.finish_ms);
    assert_eq!(s2.start_ms, 522);
    assert_eq!(s2.finish_ms, 1034);
    assert_eq!(s2.deliver_ms, 1054);
}

#[test]
fn swarm_bootstrap_completes_and_replays_deterministically() {
    let cfg = SwarmConfig {
        peer_count: 8,
        piece_count: 16,
        piece_len: 1024,
        seed: 99,
        ..SwarmConfig::default()
    };

    let s1 = Swarm::new(cfg.clone())
        .expect("swarm 1")
        .run()
        .expect("run 1");
    let s2 = Swarm::new(cfg).expect("swarm 2").run().expect("run 2");

    assert_eq!(s1, s2);
    assert!(s1.all_complete);
    assert_eq!(s1.completed_peers, 8);
    assert_eq!(s1.pieces_verified, 7 * 16);
    assert_eq!(s1.pieces_rejected, 0);
    assert_eq!(s1.completion_order[0], 0);
    assert_eq!(s1.completion_ticks_ms[0], 0);
    assert!(s1.completion_ms > 0);
}

#[test]
fn torrent_meta_rejects_tampered_piece_payloads() {
    let meta = TorrentMeta::generate(4, 256, 7).expect("meta");
    let mut bytes = meta.piece_bytes(2).expect("piece 2").to_vec();
    assert!(meta.verify_piece(2, &bytes));
    bytes[0] ^= 0xff;
    assert!(!meta.verify_piece(2, &bytes));
}

#[test]
fn config_validation_rejects_invalid_bounds() {
    let bad_peers = SwarmConfig {
        peer_count: 1,
        ..SwarmConfig::default()
    };
    assert!(bad_peers.validate().is_err());

    let bad_bw = SwarmConfig {
        up_kbps: 0,
        ..SwarmConfig::default()
    };
    assert!(bad_bw.validate().is_err());

    assert!(TorrentMeta::generate(usize::MAX, 1, 42).is_err());
    assert!(TorrentMeta::generate(1, usize::MAX, 42).is_err());
    assert!(TorrentMeta::generate(268_435_456, 1, 42).is_err());
}

#[test]
fn sub_millisecond_and_fractional_transfers_round_up_for_bandwidth_conservation() {
    // 1 byte at 64 kbps = 8000 / 64000 = 0.125 ms -> rounds up to 1 ms.
    assert_eq!(transfer_time_ms(1, 64, 256), Ok(1));
    // 0 bytes consumes 0 ms.
    assert_eq!(transfer_time_ms(0, 64, 256), Ok(0));
    // 9 bytes at 64 kbps = 72000 / 64000 = 1.125 ms -> rounds up to 2 ms.
    assert_eq!(transfer_time_ms(9, 64, 256), Ok(2));
    // Extreme high bandwidth stays overflow-free and still takes >= 1 ms for non-empty payload.
    assert_eq!(transfer_time_ms(1, u64::MAX, u64::MAX), Ok(1));

    let cfg = SwarmConfig {
        up_kbps: 64,
        down_kbps: 256,
        rtt_ms: 40,
        ..SwarmConfig::default()
    };
    let mut sender = LinkState::default();
    let mut receiver = LinkState::default();
    let t1 = reserve_transfer(0, 1, &mut sender, &mut receiver, &cfg).expect("t1");
    let t2 = reserve_transfer(0, 1, &mut sender, &mut receiver, &cfg).expect("t2");
    assert_eq!(t1.finish_ms, 1);
    assert_eq!(t2.start_ms, 1);
    assert_eq!(t2.finish_ms, 2);
}
