use bittorrent_sim::dht::{
    leading_zeros, BucketInsertResult, DhtNetwork, KBucket, NodeId, RoutingTable, DEFAULT_ALPHA,
    DEFAULT_K, ID_BYTES,
};
use bittorrent_sim::sim::{Swarm, SwarmConfig};

#[test]
fn xor_distance_and_bucket_indexing_cover_all_bit_boundaries() {
    let zero = NodeId::from_bytes([0u8; ID_BYTES]);
    assert_eq!(zero.xor_distance(&zero), [0u8; ID_BYTES]);
    assert_eq!(leading_zeros(&[0u8; ID_BYTES]), 160);
    assert_eq!(zero.bucket_index(&zero), None);

    // Differ only in LSB (bit 0) -> leading_zeros = 159 -> bucket 0.
    let mut lsb = [0u8; ID_BYTES];
    lsb[ID_BYTES - 1] = 0x01;
    let lsb_id = NodeId::from_bytes(lsb);
    assert_eq!(leading_zeros(&zero.xor_distance(&lsb_id)), 159);
    assert_eq!(zero.bucket_index(&lsb_id), Some(0));

    // Differ in MSB (bit 159) -> leading_zeros = 0 -> bucket 159.
    let mut msb = [0u8; ID_BYTES];
    msb[0] = 0x80;
    let msb_id = NodeId::from_bytes(msb);
    assert_eq!(leading_zeros(&zero.xor_distance(&msb_id)), 0);
    assert_eq!(zero.bucket_index(&msb_id), Some(159));

    // Symmetry: d(a, b) == d(b, a).
    assert_eq!(lsb_id.xor_distance(&msb_id), msb_id.xor_distance(&lsb_id));
    assert_eq!(lsb_id.bucket_index(&msb_id), Some(159));
}

#[test]
fn kbucket_enforces_capacity_and_lru_eviction() {
    assert!(KBucket::new(0).is_err());
    assert!(KBucket::new(usize::MAX).is_err());

    let mut bucket = KBucket::new(2).expect("valid k=2");
    let n1 = NodeId::from_seed_index(1, 1);
    let n2 = NodeId::from_seed_index(1, 2);
    let n3 = NodeId::from_seed_index(1, 3);

    assert_eq!(bucket.insert(n1), BucketInsertResult::Inserted);
    assert_eq!(bucket.insert(n2), BucketInsertResult::Inserted);
    // Refresh n1 -> moves n1 to tail, so n2 becomes LRU head.
    assert_eq!(bucket.insert(n1), BucketInsertResult::Updated);
    assert_eq!(bucket.insert(n3), BucketInsertResult::Evicted(n2));
    assert!(!bucket.contains(&n2));
    assert!(bucket.contains(&n1));
    assert!(bucket.contains(&n3));
    assert!(bucket.remove(&n1));
    assert_eq!(bucket.len(), 1);
}

#[test]
fn routing_table_ignores_self_and_returns_xor_sorted_closest_k() {
    assert!(RoutingTable::new(NodeId::from_seed_index(1, 0), 0).is_err());

    let self_id = NodeId::from_seed_index(7, 0);
    let mut table = RoutingTable::new(self_id, DEFAULT_K).expect("table");
    assert_eq!(table.insert(self_id), None);

    for idx in 1..=24u32 {
        table.insert(NodeId::from_seed_index(7, idx));
    }
    assert!(!table.is_empty());

    let target = NodeId::from_seed_index(99, 42);
    let closest = table.closest_k(&target, DEFAULT_K);
    assert_eq!(closest.len(), DEFAULT_K);
    for pair in closest.windows(2) {
        assert!(target.xor_distance(&pair[0]) <= target.xor_distance(&pair[1]));
    }
}

#[test]
fn iterative_find_node_converges_across_64_node_dht_and_handles_offline_contacts() {
    assert!(DhtNetwork::new(0, 3).is_err());
    assert!(DhtNetwork::new(8, 0).is_err());

    let mut dht = DhtNetwork::new(DEFAULT_K, DEFAULT_ALPHA).expect("dht");
    let nodes: Vec<NodeId> = (0..64u32).map(|i| NodeId::from_seed_index(42, i)).collect();
    assert!(dht.add_node(nodes[0]));
    // Adding an existing node must preserve its table and return false.
    assert!(!dht.add_node(nodes[0]));

    for &nid in nodes.iter().skip(1) {
        assert!(dht.bootstrap_node(nid, &nodes[0]));
    }
    assert_eq!(dht.len(), 64);

    // Self-lookup takes 0 hops and finds exact match.
    let self_res = dht.find_node(&nodes[0], &nodes[0]).expect("self lookup");
    assert!(self_res.found_exact);
    assert_eq!(self_res.hops, 0);
    assert_eq!(self_res.queries, 0);

    // Lookup from node 0 to every other node converges in logarithmic hops.
    let mut total_hops = 0usize;
    for &target in nodes.iter().skip(1) {
        let res = dht.find_node(&nodes[0], &target).expect("lookup");
        assert!(res.found_exact, "failed to locate node {}", target.to_hex());
        assert_eq!(res.closest[0], target);
        assert!(res.hops <= 12, "unexpectedly high hop count {}", res.hops);
        total_hops += res.hops;
    }
    let avg_hops = (total_hops as f64) / 63.0;
    assert!(avg_hops <= 6.0, "average hops too high: {avg_hops}");

    // Offline node left in routing tables must not stall or pollute `closest`.
    let offline = nodes[30];
    assert!(dht.remove_node(&offline));
    let after = dht.find_node(&nodes[0], &offline).expect("lookup offline");
    assert!(!after.found_exact);
    assert!(!after.closest.contains(&offline));
    assert_eq!(after.closest.len(), DEFAULT_K);

    // Unknown origin returns None.
    assert!(dht.find_node(&offline, &nodes[1]).is_none());
}

#[test]
fn bootstrap_discovers_same_bucket_contact_before_lru_eviction_at_k1() {
    let mut dht = DhtNetwork::new(1, 1).expect("k=1 dht");
    let boot = NodeId::from_bytes([0x00; ID_BYTES]);
    let mut b1 = [0x00; ID_BYTES];
    b1[0] = 0x80; // bucket 159 relative to boot
    let existing = NodeId::from_bytes(b1);

    let mut b2 = [0x00; ID_BYTES];
    b2[0] = 0xC0; // also bucket 159 relative to boot, bucket 158 relative to existing
    let joiner = NodeId::from_bytes(b2);

    assert_eq!(boot.bucket_index(&existing), Some(159));
    assert_eq!(boot.bucket_index(&joiner), Some(159));
    assert_eq!(joiner.bucket_index(&boot), Some(159));
    assert_eq!(joiner.bucket_index(&existing), Some(158));

    dht.add_node(boot);
    dht.add_node(existing);
    dht.connect_contact(&boot, existing);
    dht.connect_contact(&existing, boot);

    assert!(dht.bootstrap_node(joiner, &boot));
    // Joiner must have discovered `existing` before `joiner` evicted `existing` on `boot`.
    let joiner_table = dht.routing_table(&joiner).expect("joiner table");
    assert!(joiner_table.bucket(159).expect("b159").contains(&boot));
    assert!(joiner_table.bucket(158).expect("b158").contains(&existing));
}

#[test]
fn find_node_falls_back_past_k_offline_origin_contacts() {
    let id_u8 = |v: u8| {
        let mut b = [0u8; ID_BYTES];
        b[ID_BYTES - 1] = v;
        NodeId::from_bytes(b)
    };
    let target = id_u8(0);
    let dead1 = id_u8(1);
    let dead4 = id_u8(4);
    let origin = id_u8(5);
    let live6 = id_u8(6);

    let mut dht = DhtNetwork::new(2, 2).expect("k=2 dht");
    for nid in [target, dead1, dead4, origin, live6] {
        dht.add_node(nid);
    }
    // Origin knows dead1 (dist 1 to target), dead4 (dist 4), and live6 (dist 6).
    dht.connect_contact(&origin, dead1);
    dht.connect_contact(&origin, dead4);
    dht.connect_contact(&origin, live6);
    dht.connect_contact(&live6, target);

    // Take dead1 and dead4 offline; origin must fall back to live6 and locate target 0.
    dht.remove_node(&dead1);
    dht.remove_node(&dead4);

    let res = dht.find_node(&origin, &target).expect("lookup");
    assert!(res.found_exact);
    assert_eq!(res.closest[0], target);
    assert!(!res.closest.contains(&dead1));
    assert!(!res.closest.contains(&dead4));
}

#[test]
fn swarm_integrates_dht_overlay_and_reports_lookup_telemetry() {
    let cfg = SwarmConfig {
        peer_count: 16,
        piece_count: 8,
        piece_len: 512,
        seed: 55,
        ..SwarmConfig::default()
    };
    let summary = Swarm::new(cfg).expect("swarm").run().expect("run");
    assert_eq!(summary.dht_nodes, 16);
    assert!(summary.dht_lookup_found);
    assert!(summary.dht_lookup_hops >= 1);
}
