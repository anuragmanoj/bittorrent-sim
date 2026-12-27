use std::collections::{BTreeMap, BTreeSet};

use bittorrent_sim::peer::{Message, Peer};
use bittorrent_sim::piece::{Bitfield, PieceTracker};
use bittorrent_sim::prng::Xorshift64Star;
use bittorrent_sim::sim::{Swarm, SwarmConfig, TorrentMeta};

#[test]
fn availability_tracker_is_idempotent_on_duplicate_bitfield_and_have() {
    let mut tracker = PieceTracker::new(8, &[0, 1, 2], 0);

    let mut bf1 = Bitfield::new(8);
    bf1.set(0);
    bf1.set(3);
    assert!(tracker.on_bitfield(1, bf1.clone()));
    assert_eq!(tracker.availability(), &[1, 0, 0, 1, 0, 0, 0, 0]);

    // Repeating the same Bitfield or redundant Have must not double-count.
    assert!(tracker.on_bitfield(1, bf1));
    assert!(tracker.on_have(1, 3));
    assert_eq!(tracker.availability(), &[1, 0, 0, 1, 0, 0, 0, 0]);

    // Second neighbor announcing piece 3 raises availability to 2.
    assert!(tracker.on_have(2, 3));
    assert!(tracker.on_have(2, 5));
    assert_eq!(tracker.availability(), &[1, 0, 0, 2, 0, 1, 0, 0]);

    // Replacing bitfield with fewer pieces decrements cleared indices.
    let mut bf1_reduced = Bitfield::new(8);
    bf1_reduced.set(3);
    assert!(tracker.on_bitfield(1, bf1_reduced));
    assert_eq!(tracker.availability(), &[0, 0, 0, 2, 0, 1, 0, 0]);

    // Unknown neighbor or mismatched length rejected cleanly.
    assert!(!tracker.on_bitfield(99, Bitfield::new(8)));
    assert!(!tracker.on_bitfield(1, Bitfield::new(4)));
    assert!(!tracker.on_have(1, 8));
}

#[test]
fn rarest_first_selects_strictly_lowest_availability_and_breaks_ties_uniformly() {
    let mut tracker = PieceTracker::new(4, &[0, 1, 2, 3], 0);
    // Availability: piece 0 -> 3, piece 1 -> 1 (unique rarest), piece 2 -> 2, piece 3 -> 2.
    for nb in [1u32, 2, 3] {
        assert!(tracker.on_have(nb, 0));
    }
    assert!(tracker.on_have(1, 1));
    for nb in [1u32, 2] {
        assert!(tracker.on_have(nb, 2));
        assert!(tracker.on_have(nb, 3));
    }

    let local = Bitfield::new(4);
    let mut in_flight = BTreeMap::new();
    // An empty peer set in `in_flight` must still be treated as unrequested.
    in_flight.insert(1u32, BTreeSet::new());
    let mut rng = Xorshift64Star::new(77);
    assert_eq!(
        tracker.select_rarest_for_neighbor(&local, 1, &in_flight, &mut rng),
        Some(1)
    );

    // Once piece 1 is in flight, pieces 2 and 3 tie at availability 2.
    let mut in_flight_tied = BTreeMap::new();
    in_flight_tied.insert(1u32, BTreeSet::from([1u32]));
    let mut counts = [0usize; 4];
    for trial in 0..400u64 {
        let mut trial_rng = Xorshift64Star::new(1000 + trial);
        let picked = tracker
            .select_rarest_for_neighbor(&local, 1, &in_flight_tied, &mut trial_rng)
            .expect("tied piece");
        counts[picked as usize] += 1;
    }
    assert_eq!(counts[0], 0);
    assert_eq!(counts[1], 0);
    assert!(counts[2] > 140 && counts[3] > 140, "counts={counts:?}");
}

#[test]
fn endgame_broadcasts_duplicates_and_emits_cancel_on_first_verified_receipt() {
    let meta = TorrentMeta::generate(4, 256, 21).expect("meta");
    let mut leecher = Peer::new_leecher(0, 21, 4, &[0, 1, 2]);
    let full_bf = Bitfield::full(4);
    let _ = leecher.handle_bitfield(1, full_bf.clone());
    let _ = leecher.handle_bitfield(2, full_bf);
    leecher.handle_unchoke(1);
    leecher.handle_unchoke(2);

    // Deliver pieces 0 and 1 so 2 pieces remain missing.
    for idx in 0..2u32 {
        let data = meta.piece_bytes(idx as usize).expect("piece").to_vec();
        let _ = leecher.handle_piece(1, idx, data, &meta, 100);
    }
    assert!(!leecher.is_endgame());

    // With max_pipeline=2 across 2 unchoked peers, Peer 1 takes both remaining pieces (2, 3),
    // triggering Endgame (remaining 2 <= in_flight 2), and Peer 2 duplicates both within its
    // pipeline cap of 2.
    let mut rng = Xorshift64Star::new(21);
    let reqs = leecher.fill_requests(2, &mut rng);
    assert!(leecher.is_endgame());
    assert_eq!(leecher.endgame_activations, 1);
    assert_eq!(reqs.len(), 4);
    assert_eq!(leecher.peer_in_flight.get(&1).map(BTreeSet::len), Some(2));
    assert_eq!(leecher.peer_in_flight.get(&2).map(BTreeSet::len), Some(2));
    assert_eq!(leecher.in_flight.get(&2).map(BTreeSet::len), Some(2));
    assert_eq!(leecher.in_flight.get(&3).map(BTreeSet::len), Some(2));

    // Peer 1 delivers piece 2 first -> leecher must emit Cancel(2) to Peer 2.
    let piece2 = meta.piece_bytes(2).expect("piece 2").to_vec();
    let out = leecher.handle_piece(1, 2, piece2.clone(), &meta, 500);
    assert_eq!(leecher.cancels_sent, 1);
    assert!(out
        .iter()
        .any(|o| o.to == 2 && o.msg == Message::Cancel { piece: 2 }));
    assert!(!leecher.in_flight.contains_key(&2));

    // Late duplicate piece 2 from Peer 2 is safely ignored without double-counting.
    let dup_out = leecher.handle_piece(2, 2, piece2, &meta, 520);
    assert!(dup_out.is_empty());
    assert_eq!(leecher.duplicate_pieces_ignored, 1);
    assert_eq!(leecher.pieces_verified, 3);

    // Completing final piece 3 exits Endgame mode.
    let piece3 = meta.piece_bytes(3).expect("piece 3").to_vec();
    let _ = leecher.handle_piece(2, 3, piece3, &meta, 600);
    assert!(leecher.is_seeder());
    assert!(!leecher.is_endgame());
}

#[test]
fn endgame_respects_max_pipeline_per_peer_and_duplicates_when_slot_opens() {
    let meta = TorrentMeta::generate(4, 256, 33).expect("meta");
    let mut leecher = Peer::new_leecher(0, 33, 4, &[0, 1, 2]);
    let full_bf = Bitfield::full(4);
    let _ = leecher.handle_bitfield(1, full_bf.clone());
    let _ = leecher.handle_bitfield(2, full_bf);
    leecher.handle_unchoke(1);
    leecher.handle_unchoke(2);

    for idx in 0..2u32 {
        let data = meta.piece_bytes(idx as usize).expect("piece").to_vec();
        let _ = leecher.handle_piece(1, idx, data, &meta, 100);
    }

    // With pipeline depth 1 and 2 missing pieces across 2 neighbors, each neighbor gets 1 piece
    // and Endgame must not exceed pipeline depth 1 on either neighbor.
    let mut rng = Xorshift64Star::new(33);
    let reqs = leecher.fill_requests(1, &mut rng);
    assert!(leecher.is_endgame());
    assert_eq!(reqs.len(), 2);
    assert_eq!(leecher.peer_in_flight.get(&1).map(BTreeSet::len), Some(1));
    assert_eq!(leecher.peer_in_flight.get(&2).map(BTreeSet::len), Some(1));

    // Once Peer 1 delivers its piece, its slot frees and Endgame duplicates the final piece to Peer 1.
    let p1_piece = *leecher.peer_in_flight[&1].iter().next().expect("p1 piece");
    let p2_piece = *leecher.peer_in_flight[&2].iter().next().expect("p2 piece");
    let data = meta.piece_bytes(p1_piece as usize).expect("data").to_vec();
    let _ = leecher.handle_piece(1, p1_piece, data, &meta, 300);
    let follow = leecher.fill_requests(1, &mut rng);
    assert_eq!(follow.len(), 1);
    assert_eq!(follow[0].to, 1);
    assert_eq!(follow[0].msg, Message::Request { piece: p2_piece });
    assert_eq!(leecher.in_flight.get(&p2_piece).map(BTreeSet::len), Some(2));
    assert_eq!(leecher.peer_in_flight.get(&1).map(BTreeSet::len), Some(1));
    assert_eq!(leecher.peer_in_flight.get(&2).map(BTreeSet::len), Some(1));

    // Zero pipeline depth emits no further requests.
    assert!(leecher.fill_requests(0, &mut rng).is_empty());
}

#[test]
fn non_endgame_never_duplicates_in_flight_requests_and_swarm_cancels_in_endgame() {
    let mut leecher = Peer::new_leecher(0, 5, 10, &[0, 1, 2]);
    let full = Bitfield::full(10);
    let _ = leecher.handle_bitfield(1, full.clone());
    let _ = leecher.handle_bitfield(2, full);
    leecher.handle_unchoke(1);
    leecher.handle_unchoke(2);

    let mut rng = Xorshift64Star::new(5);
    let _ = leecher.fill_requests(2, &mut rng);
    assert!(!leecher.is_endgame());
    assert_eq!(leecher.in_flight.len(), 4);
    for peers in leecher.in_flight.values() {
        assert_eq!(peers.len(), 1);
    }

    let cfg = SwarmConfig {
        peer_count: 20,
        piece_count: 64,
        piece_len: 4096,
        seed: 42,
        ..SwarmConfig::default()
    };
    let s1 = Swarm::new(cfg.clone()).expect("s1").run().expect("run 1");
    let s2 = Swarm::new(cfg).expect("s2").run().expect("run 2");
    assert_eq!(s1, s2);
    assert!(s1.all_complete);
    assert_eq!(s1.pieces_verified, 19 * 64);
    assert!(
        s1.cancels_sent > 0,
        "expected Endgame Cancel traffic in 20-peer swarm"
    );
}
