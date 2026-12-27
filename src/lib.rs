#![forbid(unsafe_code)]

//! Deterministic clean-room BitTorrent swarm and Kademlia DHT simulator.

pub mod dht;
pub mod peer;
pub mod piece;
pub mod prng;
pub mod sha256;
pub mod sim;
