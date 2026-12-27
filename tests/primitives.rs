use bittorrent_sim::piece::Bitfield;
use bittorrent_sim::prng::Xorshift64Star;
use bittorrent_sim::sha256::{self, Hasher};

#[test]
fn sha256_block_boundaries_and_streaming_match() {
    // 55 bytes (fits in single 64-byte padded block) and 56 bytes (spills into second block).
    for len in [0usize, 1, 55, 56, 63, 64, 65, 119, 120, 128, 1024] {
        let data: Vec<u8> = (0..len)
            .map(|i| (i.wrapping_mul(31) & 0xff) as u8)
            .collect();
        let one_shot = sha256::digest(&data);

        let mut h = Hasher::new();
        for chunk in data.chunks(7) {
            h.update(chunk);
        }
        assert_eq!(one_shot, h.finalize(), "streaming mismatch at len={len}");
    }
}

#[test]
fn sha256_one_million_a_nist_vector() {
    let chunk = [b'a'; 1000];
    let mut h = Hasher::new();
    for _ in 0..1000 {
        h.update(&chunk);
    }
    assert_eq!(
        sha256::to_hex(&h.finalize()),
        "cdc76e5c9914fb9281a1c7e284d73e67f1809a48a497200e046d39ccc7112cd0"
    );
}

#[test]
fn prng_fill_bytes_and_shuffle_are_deterministic() {
    let mut rng_a = Xorshift64Star::new(123_456);
    let mut rng_b = Xorshift64Star::new(123_456);

    let mut buf_a = [0u8; 37];
    let mut buf_b = [0u8; 37];
    rng_a.fill_bytes(&mut buf_a);
    rng_b.fill_bytes(&mut buf_b);
    assert_eq!(buf_a, buf_b);

    let mut items_a: Vec<usize> = (0..32).collect();
    let mut items_b: Vec<usize> = (0..32).collect();
    rng_a.shuffle(&mut items_a);
    rng_b.shuffle(&mut items_b);
    assert_eq!(items_a, items_b);
    assert_ne!(items_a, (0..32).collect::<Vec<_>>());
}

#[test]
fn prng_rejection_sampling_for_large_power_of_two_bound() {
    let bound = 1u64 << 63;
    let threshold = u64::MAX % bound;
    let mut probe = Xorshift64Star::new(42);
    let mut expected = None;
    let mut saw_rejected = false;
    for _ in 0..64 {
        let raw = probe.next_u64();
        if raw <= threshold {
            saw_rejected = true;
        } else {
            expected = Some(raw % bound);
            break;
        }
    }
    assert!(
        saw_rejected,
        "expected at least one rejected sample for seed 42"
    );
    let mut rng = Xorshift64Star::new(42);
    assert_eq!(rng.next_bounded(bound), expected);
    assert_eq!(rng.state(), probe.state());
}

#[test]
fn bitfield_handles_zero_exact_word_and_mismatched_lengths() {
    let empty = Bitfield::new(0);
    assert!(empty.is_empty());
    assert!(empty.is_complete());
    assert!(!empty.get(0));
    assert!(!empty.has_interesting(&Bitfield::full(10)));
    assert!(empty.missing_from(&Bitfield::full(10)).is_empty());

    let mut exact = Bitfield::full(64);
    assert_eq!(exact.count(), 64);
    assert!(exact.clear(63));
    assert!(!exact.clear(63));
    assert!(!exact.is_complete());
    assert_eq!(exact.count(), 63);
    assert!(exact.set(63));
    assert!(!exact.set(63));
    assert!(!exact.set(64));

    let masked = Bitfield::from_words(vec![u64::MAX], 5).expect("valid word count");
    assert_eq!(masked.count(), 5);
    assert_eq!(masked.words()[0], 0b1_1111);
    assert!(Bitfield::from_words(vec![0, 0], 5).is_err());

    let shorter = Bitfield::new(10);
    let longer = Bitfield::full(70);
    assert_eq!(shorter.missing_from(&longer), (0..10).collect::<Vec<_>>());
}
