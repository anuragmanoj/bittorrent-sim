use std::collections::BTreeSet;

use bittorrent_sim::peer::{Message, Peer};
use bittorrent_sim::prng::Xorshift64Star;
use bittorrent_sim::sim::{Swarm, SwarmConfig, TorrentMeta};

#[test]
fn tampered_piece_is_rejected_without_bitfield_or_rx_credit() {
    let meta = TorrentMeta::generate(4, 256, 11).expect("meta");
    let mut peer = Peer::new_leecher(1, 11, 4, &[0, 1, 2]);
    let mut bad_bytes = meta.piece_bytes(0).expect("piece 0").to_vec();
    bad_bytes[13] ^= 0x55;

    let out = peer.handle_piece(0, 0, bad_bytes, &meta, 500);
    assert!(out.is_empty());
    assert!(!peer.bitfield.get(0));
    assert_eq!(peer.pieces_verified, 0);
    assert_eq!(peer.pieces_rejected, 1);
    assert_eq!(peer.rx_bytes_window.get(&0).copied().unwrap_or(0), 0);
    assert_eq!(peer.rx_bytes_total, 0);

    // Mismatched larger metadata must reject out-of-range index without panicking.
    let larger_meta = TorrentMeta::generate(8, 256, 11).expect("larger meta");
    let valid_oob = larger_meta.piece_bytes(6).expect("piece 6").to_vec();
    let out_oob = peer.handle_piece(0, 6, valid_oob, &larger_meta, 600);
    assert!(out_oob.is_empty());
    assert_eq!(peer.pieces_rejected, 2);
}

#[test]
fn tit_for_tat_anti_leeching_chokes_freeloader_and_resets_window() {
    let meta = TorrentMeta::generate(8, 256, 7).expect("meta");
    let neighbors = [0, 1, 2, 3, 4, 5];
    let mut leecher = Peer::new_leecher(0, 7, 8, &neighbors);

    for p in 1..=5 {
        let _ = leecher.handle_interested(p, 4);
    }

    // Peers 2, 3, 4, 5 deliver valid pieces; peer 1 freeloads (0 bytes uploaded).
    for (idx, sender) in [2u32, 3, 4, 5].into_iter().enumerate() {
        let data = meta.piece_bytes(idx).expect("piece").to_vec();
        let _ = leecher.handle_piece(sender, idx as u32, data, &meta, 1000);
    }

    let mut rng = Xorshift64Star::new(42);
    let actions = leecher.run_unchoke_round(4, &mut rng);

    let expected_unchoked: BTreeSet<u32> = [2, 3, 4, 5].into_iter().collect();
    assert_eq!(leecher.unchoked_peers, expected_unchoked);
    assert!(!leecher.is_peer_unchoked(1));
    assert!(actions.iter().any(|o| o.to == 1 && o.msg == Message::Choke));
    assert!(actions
        .iter()
        .any(|o| o.to == 5 && o.msg == Message::Unchoke));
    assert!(leecher.rx_bytes_window.is_empty());
}

#[test]
fn seeder_tit_for_tat_ranks_by_tx_bytes_window() {
    let meta = TorrentMeta::generate(4, 256, 19).expect("meta");
    let neighbors = [0, 1, 2, 3];
    let mut seeder = Peer::new_seeder(0, 19, &meta, &neighbors);

    for p in 1..=3 {
        let _ = seeder.handle_interested(p, 2);
    }
    seeder.record_tx_bytes(2, 4096);
    seeder.record_tx_bytes(3, 8192);

    let mut rng = Xorshift64Star::new(9);
    let _ = seeder.run_unchoke_round(2, &mut rng);

    let expected: BTreeSet<u32> = [2, 3].into_iter().collect();
    assert_eq!(seeder.unchoked_peers, expected);
    assert!(seeder.tx_bytes_window.is_empty());
}

#[test]
fn optimistic_unchoke_samples_choked_interested_peer_and_rotates() {
    let neighbors = [0, 1, 2, 3, 4];
    let mut peer = Peer::new_leecher(0, 5, 4, &neighbors);
    for p in 1..=4 {
        let _ = peer.handle_interested(p, 2);
    }
    // Peers 1 and 2 hold regular slots; peers 3 and 4 are choked and interested.
    assert_eq!(peer.unchoked_peers.len(), 2);

    let mut rng = Xorshift64Star::new(101);
    let out1 = peer.run_opt_unchoke_round(&mut rng);
    let first_opt = peer.opt_unchoke.expect("optimistic slot assigned");
    assert!(first_opt == 3 || first_opt == 4);
    assert_eq!(out1.len(), 1);
    assert_eq!(out1[0].to, first_opt);
    assert_eq!(out1[0].msg, Message::Unchoke);

    // Next rotation must pick the remaining choked interested peer and choke `first_opt`.
    let out2 = peer.run_opt_unchoke_round(&mut rng);
    let second_opt = peer.opt_unchoke.expect("rotated slot assigned");
    assert_ne!(second_opt, first_opt);
    assert!(second_opt == 3 || second_opt == 4);
    assert!(out2
        .iter()
        .any(|o| o.to == first_opt && o.msg == Message::Choke));
    assert!(out2
        .iter()
        .any(|o| o.to == second_opt && o.msg == Message::Unchoke));
}

#[test]
fn choke_clears_in_flight_and_purges_queued_uploads() {
    let meta = TorrentMeta::generate(4, 256, 3).expect("meta");
    let mut sender = Peer::new_seeder(0, 3, &meta, &[0, 1, 2]);
    let _ = sender.handle_interested(1, 1);
    assert!(sender.handle_request(1, 0));
    assert_eq!(sender.upload_queue_len(), 1);

    let _ = sender.handle_not_interested(1, 1);
    assert_eq!(sender.upload_queue_len(), 0);

    let mut receiver = Peer::new_leecher(1, 3, 4, &[0, 1]);
    let _ = receiver.handle_bitfield(0, sender.bitfield.clone());
    receiver.handle_unchoke(0);
    let mut rng = Xorshift64Star::new(3);
    let reqs = receiver.fill_requests(2, &mut rng);
    assert_eq!(reqs.len(), 2);
    assert_eq!(receiver.in_flight.len(), 2);

    receiver.handle_choke(0);
    assert!(receiver.in_flight.is_empty());
    assert!(receiver.peer_in_flight.is_empty());
}

#[test]
fn swarm_with_tit_for_tat_completes_all_20_peers_deterministically() {
    let cfg = SwarmConfig {
        peer_count: 20,
        piece_count: 64,
        piece_len: 4096,
        seed: 42,
        ..SwarmConfig::default()
    };

    let mut swarm1 = Swarm::new(cfg.clone()).expect("s1");
    let s1 = swarm1.run().expect("run 1");
    let s1_repeat = swarm1.run().expect("idempotent second run");
    let s2 = Swarm::new(cfg).expect("s2").run().expect("run 2");

    assert_eq!(s1, s1_repeat);
    assert_eq!(s1, s2);
    assert!(s1.all_complete);
    assert_eq!(s1.completed_peers, 20);
    assert_eq!(s1.pieces_verified, 19 * 64);
    assert_eq!(s1.pieces_rejected, 0);
    assert!(s1.unchoke_rounds > 0);
    assert!(s1.opt_unchoke_rounds > 0);
}
