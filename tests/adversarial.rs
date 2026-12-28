use bittorrent_sim::dht::{DhtNetwork, KBucket, NodeId, ID_BITS, ID_BYTES, MAX_BUCKET_K};
use bittorrent_sim::peer::Peer;
use bittorrent_sim::piece::{Bitfield, MAX_BITFIELD_PIECES};
use bittorrent_sim::prng::{Xorshift64Star, FALLBACK_SEED};
use bittorrent_sim::sim::{
    delivery_latency_ms, reserve_transfer, LinkState, SimError, SwarmConfig, TorrentMeta,
    MAX_PEER_COUNT,
};
use std::process::Command;

fn bin_path() -> &'static str {
    env!("CARGO_BIN_EXE_bittorrent-sim")
}

#[test]
fn bitfield_boundaries_and_dirty_trailing_bits_are_strictly_masked() {
    for len in [0usize, 1, 63, 64, 65, 127, 128, 129] {
        let word_count = len.div_ceil(64);
        let dirty = Bitfield::from_words(vec![u64::MAX; word_count], len)
            .expect("from_words with matching word count");
        let full = Bitfield::full(len);
        let try_full = Bitfield::try_full(len).expect("try_full");
        let empty = Bitfield::try_new(len).expect("try_new");

        assert_eq!(dirty, full);
        assert_eq!(dirty, try_full);
        assert_eq!(dirty.count(), len);
        assert!(dirty.is_complete());
        assert_eq!(empty.count(), 0);
        assert_eq!(empty.is_empty(), len == 0);
        assert!(!dirty.get(len));
        assert!(!dirty.get(usize::MAX));

        let mut probe = dirty.clone();
        assert!(!probe.set(len));
        assert!(!probe.clear(len));
        assert_eq!(probe.count(), len);
        assert_eq!(empty.has_interesting(&dirty), len > 0);
        assert_eq!(empty.missing_from(&dirty).len(), len);
        assert!(!dirty.has_interesting(&empty));
        assert!(dirty.missing_from(&empty).is_empty());
    }

    // Mismatched word counts and usize::MAX-adjacent lengths fail cleanly without OOM.
    assert!(Bitfield::from_words(vec![0u64], 0).is_err());
    assert!(Bitfield::from_words(vec![], 1).is_err());
    assert!(Bitfield::from_words(vec![u64::MAX], 65).is_err());
    assert!(Bitfield::from_words(vec![], usize::MAX).is_err());
    assert!(Bitfield::from_words(vec![0u64], usize::MAX - 1).is_err());
    assert!(Bitfield::try_new(MAX_BITFIELD_PIECES + 1).is_err());
    assert!(Bitfield::try_full(usize::MAX).is_err());

    // Exact MAX_BITFIELD_PIECES succeeds while MAX_BITFIELD_PIECES + 1 is rejected even with matching word count.
    let max_words = MAX_BITFIELD_PIECES.div_ceil(64);
    let max_bf = Bitfield::from_words(vec![0u64; max_words], MAX_BITFIELD_PIECES)
        .expect("from_words at MAX_BITFIELD_PIECES");
    assert_eq!(max_bf.len(), MAX_BITFIELD_PIECES);
    let over_words = (MAX_BITFIELD_PIECES + 1).div_ceil(64);
    assert!(Bitfield::from_words(vec![0u64; over_words], MAX_BITFIELD_PIECES + 1).is_err());
}

#[test]
fn cli_rejects_extreme_and_malformed_arguments_without_panics_or_oom() {
    let syntax_cases: &[&[&str]] = &[
        &["--json=true"],
        &["--help=1"],
        &["-h=1"],
        &["--peers="],
        &["--peers"],
        &["--pieces"],
        &["--piece-len"],
        &["--up-kbps"],
        &["--down-kbps"],
        &["--rtt-ms"],
        &["--seed"],
        &["--peers=-1"],
        &["--seed=999999999999999999999999999"],
    ];
    for args in syntax_cases {
        let out = Command::new(bin_path())
            .args(*args)
            .output()
            .expect("spawn cli syntax case");
        assert_eq!(
            out.status.code(),
            Some(2),
            "expected exit 2 for {args:?}, got {:?} (stderr: {})",
            out.status.code(),
            String::from_utf8_lossy(&out.stderr)
        );
    }

    let config_cases: &[&[&str]] = &[
        &["--peers=0"],
        &["--peers=1"],
        &["--peers=18446744073709551615"],
        &["--pieces=0"],
        &["--pieces=18446744073709551615"],
        &["--piece-len=0"],
        &["--piece-len=18446744073709551615"],
        &["--up-kbps=0"],
        &["--down-kbps=0"],
        &["--peers=4096", "--pieces=100000", "--piece-len=1"],
        &["--peers=2", "--pieces=2", "--rtt-ms=18446744073709551615"],
    ];
    for args in config_cases {
        let out = Command::new(bin_path())
            .args(*args)
            .output()
            .expect("spawn cli config case");
        assert_eq!(
            out.status.code(),
            Some(1),
            "expected exit 1 for {args:?}, got {:?} (stderr: {})",
            out.status.code(),
            String::from_utf8_lossy(&out.stderr)
        );
    }
}

#[cfg(unix)]
#[test]
fn cli_rejects_non_utf8_flag_values_with_exit_code_2() {
    use std::ffi::OsStr;
    use std::os::unix::ffi::OsStrExt;

    let bad_val = OsStr::from_bytes(&[0x80, 0xff]);
    let out = Command::new(bin_path())
        .arg("--peers")
        .arg(bad_val)
        .output()
        .expect("run with non-utf8 value");
    assert_eq!(out.status.code(), Some(2));
}

#[test]
fn swarm_config_and_link_arithmetic_guard_against_oom_and_overflow() {
    let over_peers = SwarmConfig {
        peer_count: MAX_PEER_COUNT + 1,
        ..SwarmConfig::default()
    };
    assert!(matches!(
        over_peers.validate(),
        Err(SimError::InvalidConfig(_))
    ));

    let quadratic_tracker = SwarmConfig {
        peer_count: MAX_PEER_COUNT,
        piece_count: 100_000,
        piece_len: 1,
        ..SwarmConfig::default()
    };
    assert!(matches!(
        quadratic_tracker.validate(),
        Err(SimError::InvalidConfig(_))
    ));

    let over_torrent = SwarmConfig {
        peer_count: 2,
        piece_count: 100_000,
        piece_len: 4096,
        ..SwarmConfig::default()
    };
    assert!(matches!(
        over_torrent.validate(),
        Err(SimError::InvalidConfig(_))
    ));

    assert_eq!(
        delivery_latency_ms(4096, 64, 256, u64::MAX),
        Ok(512 + u64::MAX / 2)
    );
    let mut sender = LinkState {
        up_free_at_ms: u64::MAX,
        down_free_at_ms: 0,
    };
    let mut receiver = LinkState::default();
    assert_eq!(
        reserve_transfer(0, 64, &mut sender, &mut receiver, &SwarmConfig::default()),
        Err(SimError::TimeOverflow)
    );
}

#[test]
fn prng_and_dht_node_id_cover_all_boundary_cases() {
    let mut zero = Xorshift64Star::new(0);
    let mut fallback = Xorshift64Star::new(FALLBACK_SEED);
    assert_eq!(zero.state(), FALLBACK_SEED);
    for _ in 0..32 {
        assert_eq!(zero.next_u64(), fallback.next_u64());
    }
    assert_eq!(zero.next_bounded(0), None);
    assert_eq!(zero.choose_index(0), None);
    for _ in 0..16 {
        assert_eq!(zero.next_bounded(1), Some(0));
        assert_eq!(zero.choose_index(1), Some(0));
    }
    let mut empty_slice: [u32; 0] = [];
    let mut single_slice = [42u32];
    zero.shuffle(&mut empty_slice);
    zero.shuffle(&mut single_slice);
    assert_eq!(single_slice, [42]);
    let mut odd_buf = [0u8; 13];
    zero.fill_bytes(&mut odd_buf);
    assert!(odd_buf.iter().any(|&b| b != 0));

    let zeros = NodeId::from_bytes([0x00; ID_BYTES]);
    let ones = NodeId::from_bytes([0xff; ID_BYTES]);
    assert_eq!(zeros.bucket_index(&zeros), None);
    assert_eq!(ones.bucket_index(&ones), None);
    assert_eq!(zeros.xor_distance(&ones), [0xff; ID_BYTES]);
    assert_eq!(zeros.bucket_index(&ones), Some(ID_BITS - 1));

    for bit in 0..ID_BITS {
        let mut raw = [0u8; ID_BYTES];
        let byte_idx = (ID_BYTES - 1) - (bit / 8);
        raw[byte_idx] = 1u8 << (bit % 8);
        let other = NodeId::from_bytes(raw);
        assert_eq!(zeros.bucket_index(&other), Some(bit));
        assert_eq!(other.bucket_index(&zeros), Some(bit));
    }

    assert!(KBucket::new(0).is_err());
    assert!(KBucket::new(MAX_BUCKET_K + 1).is_err());
    assert!(DhtNetwork::new(0, 1).is_err());
    assert!(DhtNetwork::new(1, 0).is_err());
    assert!(DhtNetwork::new(MAX_BUCKET_K + 1, 1).is_err());

    let mut dht = DhtNetwork::new(4, 2).expect("dht");
    assert!(!dht.bootstrap_node(ones, &zeros));
    assert_eq!(dht.find_node(&zeros, &ones), None);
    assert!(dht.add_node(zeros));
    assert!(!dht.add_node(zeros));
    let res = dht.find_node(&zeros, &zeros).expect("self lookup");
    assert!(res.found_exact);
    assert_eq!(res.hops, 0);
}

#[test]
fn peer_ignores_spoofed_pieces_and_cancels_from_non_neighbors() {
    let meta = TorrentMeta::generate(4, 128, 55).expect("meta");
    let mut peer = Peer::new_leecher(1, 55, 4, &[0, 1, 2]);
    let _ = peer.handle_bitfield(0, Bitfield::full(4));
    peer.handle_unchoke(0);
    let mut rng = Xorshift64Star::new(55);
    let reqs = peer.fill_requests(2, &mut rng);
    assert_eq!(reqs.len(), 2);
    let in_flight_before = peer.in_flight.clone();
    let peer_in_flight_before = peer.peer_in_flight.clone();
    let valid_piece = meta.piece_bytes(0).expect("piece 0").to_vec();

    // Unknown peer 99 and self (1) must be rejected without mutating bitfield or in-flight state.
    assert!(peer
        .handle_piece(99, 0, valid_piece.clone(), &meta, 100)
        .is_empty());
    assert!(peer.handle_piece(1, 0, valid_piece, &meta, 101).is_empty());
    assert!(!peer.bitfield.get(0));
    assert_eq!(peer.pieces_verified, 0);
    assert_eq!(peer.pieces_rejected, 2);
    assert!(peer.rx_bytes_window.is_empty());
    assert_eq!(peer.in_flight, in_flight_before);
    assert_eq!(peer.peer_in_flight, peer_in_flight_before);

    peer.handle_cancel(99, 0);
    peer.handle_cancel(1, 0);
    assert_eq!(peer.cancels_received, 0);
}
