#!/usr/bin/env python3
"""Pure-Python discrete-event BitTorrent + Kademlia DHT baseline and benchmark harness.

Mirrors the Rust implementation's deterministic PRNG, FIPS 180-4 SHA-256 verification,
Tit-for-Tat choking, optimistic unchoke, Rarest-First, Endgame cancel protocol, and
Kademlia DHT routing to verify bit-identical completion order, ticks, and hashes while
measuring subprocess wall-clock speedup.
"""
from __future__ import annotations

import argparse
import hashlib
import heapq
import json
import statistics
import struct
import subprocess
import sys
import time
from collections import deque
from dataclasses import dataclass
from pathlib import Path
from typing import Any

MASK64 = (1 << 64) - 1
FALLBACK_SEED = 0x9E3779B97F4A7C15
MULTIPLIER = 0x2545F4914F6CDD1D
TORRENT_SEED_MASK = 0xA5A55A5A12345678
DEFAULT_K = 8
DEFAULT_ALPHA = 3
ID_BITS = 160


class Xorshift64Star:
    """Deterministic xorshift64* PRNG matching src/prng.rs."""

    def __init__(self, seed: int) -> None:
        s = seed & MASK64
        self.state = FALLBACK_SEED if s == 0 else s

    def next_u64(self) -> int:
        x = self.state
        x ^= x >> 12
        x ^= (x << 25) & MASK64
        x ^= x >> 27
        self.state = x
        return (x * MULTIPLIER) & MASK64

    def next_bounded(self, bound: int) -> int | None:
        if bound == 0:
            return None
        threshold = MASK64 % bound
        while True:
            value = self.next_u64()
            if value > threshold:
                return value % bound

    def choose_index(self, length: int) -> int | None:
        return self.next_bounded(length)

    def fill_bytes(self, length: int) -> bytes:
        out = bytearray(length)
        offset = 0
        while offset < length:
            word = struct.pack("<Q", self.next_u64())
            take = min(8, length - offset)
            out[offset : offset + take] = word[:take]
            offset += take
        return bytes(out)


def last_word_mask(length: int) -> int:
    rem = length % 64
    return MASK64 if rem == 0 else (1 << rem) - 1


class Bitfield:
    """Packed 64-bit word bitfield matching src/piece.rs."""

    def __init__(self, piece_count: int, full: bool = False) -> None:
        self.length = piece_count
        word_count = (piece_count + 63) // 64
        if full:
            self.words = [MASK64] * word_count
            if word_count:
                self.words[-1] &= last_word_mask(piece_count)
        else:
            self.words = [0] * word_count

    def clone(self) -> Bitfield:
        bf = Bitfield(0)
        bf.length = self.length
        bf.words = list(self.words)
        return bf

    def get(self, idx: int) -> bool:
        if idx < 0 or idx >= self.length:
            return False
        return bool(self.words[idx >> 6] & (1 << (idx & 63)))

    def set(self, idx: int) -> bool:
        if idx < 0 or idx >= self.length:
            return False
        w = idx >> 6
        mask = 1 << (idx & 63)
        was_set = bool(self.words[w] & mask)
        self.words[w] |= mask
        return not was_set

    def count(self) -> int:
        return sum(w.bit_count() for w in self.words)

    def is_complete(self) -> bool:
        return self.count() == self.length

    def has_interesting(self, donor: Bitfield) -> bool:
        common = min(self.length, donor.length)
        if common == 0:
            return False
        word_count = (common + 63) // 64
        final_mask = last_word_mask(common)
        for w in range(word_count):
            diff = donor.words[w] & (~self.words[w] & MASK64)
            if w + 1 == word_count:
                diff &= final_mask
            if diff:
                return True
        return False

    def missing_from(self, donor: Bitfield) -> list[int]:
        common = min(self.length, donor.length)
        if common == 0:
            return []
        word_count = (common + 63) // 64
        final_mask = last_word_mask(common)
        out: list[int] = []
        for w in range(word_count):
            diff = donor.words[w] & (~self.words[w] & MASK64)
            if w + 1 == word_count:
                diff &= final_mask
            base = w * 64
            while diff:
                lsb = diff & -diff
                out.append(base + lsb.bit_length() - 1)
                diff ^= lsb
        return out


class PieceTracker:
    """Neighbor availability tracker, Rarest-First selector, and Endgame helper."""

    def __init__(self, piece_count: int, neighbors: list[int], self_id: int) -> None:
        self.piece_count = piece_count
        self.availability = [0] * piece_count
        self.neighbor_bits: dict[int, Bitfield] = {
            nb: Bitfield(piece_count) for nb in neighbors if nb != self_id
        }
        self.sorted_neighbors = sorted(self.neighbor_bits.keys())

    def on_bitfield(self, neighbor: int, bf: Bitfield) -> bool:
        if bf.length != self.piece_count or neighbor not in self.neighbor_bits:
            return False
        old = self.neighbor_bits[neighbor]
        word_count = (self.piece_count + 63) // 64
        final_mask = last_word_mask(self.piece_count)
        for w in range(word_count):
            old_w = old.words[w]
            new_w = bf.words[w]
            mask = final_mask if w + 1 == word_count else MASK64
            added = (new_w & (~old_w & MASK64)) & mask
            base = w * 64
            while added:
                lsb = added & -added
                self.availability[base + lsb.bit_length() - 1] += 1
                added ^= lsb
            removed = (old_w & (~new_w & MASK64)) & mask
            while removed:
                lsb = removed & -removed
                idx = base + lsb.bit_length() - 1
                if self.availability[idx] > 0:
                    self.availability[idx] -= 1
                removed ^= lsb
        self.neighbor_bits[neighbor] = bf
        return True

    def on_have(self, neighbor: int, piece_idx: int) -> bool:
        if piece_idx < 0 or piece_idx >= self.piece_count or neighbor not in self.neighbor_bits:
            return False
        if self.neighbor_bits[neighbor].set(piece_idx):
            self.availability[piece_idx] += 1
        return True

    def select_rarest_for_neighbor(
        self,
        local: Bitfield,
        neighbor: int,
        in_flight: dict[int, set[int]],
        rng: Xorshift64Star,
    ) -> int | None:
        if local.is_complete() or local.length != self.piece_count:
            return None
        nb_bf = self.neighbor_bits.get(neighbor)
        if nb_bf is None:
            return None
        min_avail = 1 << 32
        tied: list[int] = []
        for idx in local.missing_from(nb_bf):
            if in_flight.get(idx):
                continue
            avail = self.availability[idx]
            if avail < min_avail:
                min_avail = avail
                tied = [idx]
            elif avail == min_avail:
                tied.append(idx)
        if not tied:
            return None
        if len(tied) == 1:
            return tied[0]
        pick = rng.choose_index(len(tied))
        assert pick is not None
        return tied[pick]

    @staticmethod
    def should_enter_endgame(local: Bitfield, in_flight: dict[int, set[int]]) -> bool:
        remaining = max(0, local.length - local.count())
        if remaining == 0:
            return False
        in_flight_missing = sum(
            1
            for piece, peers in in_flight.items()
            if peers and 0 <= piece < local.length and not local.get(piece)
        )
        return remaining <= in_flight_missing

    def endgame_candidates_for_neighbor(
        self,
        local: Bitfield,
        neighbor: int,
        in_flight: dict[int, set[int]],
    ) -> list[int]:
        if local.is_complete() or local.length != self.piece_count:
            return []
        nb_bf = self.neighbor_bits.get(neighbor)
        if nb_bf is None:
            return []
        return [
            idx
            for idx in local.missing_from(nb_bf)
            if neighbor not in in_flight.get(idx, ())
        ]


def derive_node_id(seed: int, peer_id: int) -> bytes:
    h = hashlib.sha256()
    h.update(b"bittorrent-sim-node-id")
    h.update(struct.pack("<QI", seed & MASK64, peer_id))
    return h.digest()[:20]


def xor_distance(a: bytes, b: bytes) -> bytes:
    return bytes(x ^ y for x, y in zip(a, b))


def bucket_index(self_id: bytes, other: bytes) -> int | None:
    dist = xor_distance(self_id, other)
    for idx, byte in enumerate(dist):
        if byte != 0:
            lz = idx * 8 + (8 - byte.bit_length())
            return (ID_BITS - 1) - lz
    return None


class KBucket:
    def __init__(self, k: int) -> None:
        self.capacity = k
        self.entries: deque[bytes] = deque()

    def insert(self, node_id: bytes) -> None:
        if node_id in self.entries:
            self.entries.remove(node_id)
            self.entries.append(node_id)
            return
        if len(self.entries) >= self.capacity:
            self.entries.popleft()
        self.entries.append(node_id)


class RoutingTable:
    def __init__(self, self_id: bytes, k: int) -> None:
        self.self_id = self_id
        self.k = k
        self.buckets = [KBucket(k) for _ in range(ID_BITS)]

    def insert(self, node_id: bytes) -> None:
        idx = bucket_index(self.self_id, node_id)
        if idx is not None:
            self.buckets[idx].insert(node_id)

    def all_contacts(self) -> list[bytes]:
        out: list[bytes] = []
        for b in self.buckets:
            out.extend(b.entries)
        return out

    def closest_k(self, target: bytes, count: int) -> list[bytes]:
        if count == 0:
            return []
        scored = [(xor_distance(target, cid), cid) for cid in self.all_contacts()]
        scored.sort()
        return [cid for _, cid in scored[:count]]


class DhtNetwork:
    def __init__(self, k: int = DEFAULT_K, alpha: int = DEFAULT_ALPHA) -> None:
        self.k = k
        self.alpha = alpha
        self.nodes: dict[bytes, RoutingTable] = {}

    def add_node(self, node_id: bytes) -> bool:
        if node_id in self.nodes:
            return False
        self.nodes[node_id] = RoutingTable(node_id, self.k)
        return True

    def connect_contact(self, origin: bytes, contact: bytes) -> None:
        table = self.nodes.get(origin)
        if table is not None:
            table.insert(contact)

    def bootstrap_node(self, node_id: bytes, bootstrap_peer: bytes) -> bool:
        if bootstrap_peer not in self.nodes:
            return False
        if node_id == bootstrap_peer:
            return True
        _, discovered = self._lookup_with_visited(bootstrap_peer, node_id)
        self.add_node(node_id)
        self.connect_contact(node_id, bootstrap_peer)
        self.connect_contact(bootstrap_peer, node_id)
        for contact in discovered:
            if contact != node_id:
                self.connect_contact(node_id, contact)
                self.connect_contact(contact, node_id)
        return True

    def find_node(self, origin: bytes, target: bytes) -> tuple[list[bytes], int, bool] | None:
        if origin not in self.nodes:
            return None
        if origin == target:
            return ([origin], 0, True)
        res, _ = self._lookup_with_visited(origin, target)
        return res

    def _lookup_with_visited(
        self, origin: bytes, target: bytes
    ) -> tuple[tuple[list[bytes], int, bool], list[bytes]]:
        shortlist: set[tuple[bytes, bytes]] = {(xor_distance(target, origin), origin)}
        queried: set[bytes] = {origin}
        dead: set[bytes] = set()
        seen: set[bytes] = {origin}

        table = self.nodes.get(origin)
        if table is not None:
            for contact in table.all_contacts():
                seen.add(contact)
                shortlist.add((xor_distance(target, contact), contact))

        hops = 0
        while True:
            ordered = sorted(shortlist)
            batch: list[tuple[bytes, bytes]] = []
            for entry in ordered[: self.k]:
                if entry[1] not in queried:
                    batch.append(entry)
                    if len(batch) == self.alpha:
                        break
            if not batch:
                break
            hops += 1
            for dist, node in batch:
                queried.add(node)
                nt = self.nodes.get(node)
                if nt is not None:
                    for cand in nt.closest_k(target, self.k):
                        if cand in dead:
                            continue
                        seen.add(cand)
                        shortlist.add((xor_distance(target, cand), cand))
                else:
                    dead.add(node)
                    shortlist.discard((dist, node))

        closest = [
            cid
            for _, cid in sorted(shortlist)
            if cid in self.nodes
        ][: self.k]
        found_exact = bool(closest) and closest[0] == target
        visited = sorted(cid for cid in seen if cid in self.nodes)
        return (closest, hops, found_exact), visited


@dataclass
class SwarmConfig:
    peer_count: int = 20
    piece_count: int = 64
    piece_len: int = 4096
    up_kbps: int = 64
    down_kbps: int = 256
    rtt_ms: int = 40
    unchoke_slots: int = 4
    unchoke_interval_ms: int = 10_000
    opt_unchoke_interval_ms: int = 30_000
    max_pipeline_per_peer: int = 2
    max_sim_time_ms: int = 3_600_000
    seed: int = 42


class TorrentMeta:
    def __init__(self, piece_count: int, piece_len: int, seed: int) -> None:
        self.piece_count = piece_count
        self.piece_len = piece_len
        rng = Xorshift64Star(seed ^ TORRENT_SEED_MASK)
        self.pieces: list[bytes] = []
        self.piece_hashes: list[bytes] = []
        root = hashlib.sha256()
        for _ in range(piece_count):
            buf = rng.fill_bytes(piece_len)
            digest = hashlib.sha256(buf).digest()
            root.update(digest)
            self.pieces.append(buf)
            self.piece_hashes.append(digest)
        self.root_hash = root.digest()

    def verify_piece(self, idx: int, data: bytes) -> bool:
        if idx < 0 or idx >= self.piece_count:
            return False
        return hashlib.sha256(data).digest() == self.piece_hashes[idx]


class Peer:
    def __init__(
        self,
        peer_id: int,
        seed: int,
        piece_count: int,
        neighbors: list[int],
        seeder_meta: TorrentMeta | None = None,
    ) -> None:
        self.id = peer_id
        self.node_id = derive_node_id(seed, peer_id)
        self.tracker = PieceTracker(piece_count, neighbors, peer_id)
        self.choked_by: set[int] = set(self.tracker.sorted_neighbors)
        self.am_interested_in: set[int] = set()
        self.interested_peers: set[int] = set()
        self.unchoked_peers: set[int] = set()
        self.opt_unchoke: int | None = None
        self.in_flight: dict[int, set[int]] = {}
        self.peer_in_flight: dict[int, set[int]] = {}
        self.rx_bytes_window: dict[int, int] = {}
        self.tx_bytes_window: dict[int, int] = {}
        self.upload_queue: deque[tuple[int, int]] = deque()
        self.upload_queued_set: set[tuple[int, int]] = set()
        self.up_free_at_ms = 0
        self.down_free_at_ms = 0
        self.upload_busy = False
        self.endgame = False
        self.pieces_verified = 0
        self.pieces_rejected = 0
        self.cancels_sent = 0
        self.unchoke_rounds = 0
        self.opt_unchoke_rounds = 0

        if seeder_meta is not None:
            self.bitfield = Bitfield(piece_count, full=True)
            self.pieces: list[bytes | None] = list(seeder_meta.pieces)
            self.completed_at_ms: int | None = 0
        else:
            self.bitfield = Bitfield(piece_count, full=False)
            self.pieces = [None] * piece_count
            self.completed_at_ms = None

    def is_seeder(self) -> bool:
        return self.bitfield.is_complete()

    def is_peer_unchoked(self, peer: int) -> bool:
        return peer in self.unchoked_peers or self.opt_unchoke == peer

    def window_score(self, peer: int) -> int:
        if self.is_seeder():
            return self.tx_bytes_window.get(peer, 0)
        return self.rx_bytes_window.get(peer, 0)

    def purge_upload_queue_for(self, peer: int) -> None:
        if not self.upload_queue:
            return
        kept: deque[tuple[int, int]] = deque()
        for target, piece in self.upload_queue:
            if target == peer:
                self.upload_queued_set.discard((target, piece))
            else:
                kept.append((target, piece))
        self.upload_queue = kept

    def sync_interest_for(self, neighbor: int) -> tuple[int, tuple[str, Any]] | None:
        nb_bf = self.tracker.neighbor_bits.get(neighbor)
        interesting = nb_bf is not None and self.bitfield.has_interesting(nb_bf)
        if interesting:
            if neighbor not in self.am_interested_in:
                self.am_interested_in.add(neighbor)
                return (neighbor, ("Interested", None))
        elif neighbor in self.am_interested_in:
            self.am_interested_in.remove(neighbor)
            return (neighbor, ("NotInterested", None))
        return None

    def handle_bitfield(self, sender: int, bf: Bitfield) -> list[tuple[int, tuple[str, Any]]]:
        if not self.tracker.on_bitfield(sender, bf):
            return []
        ev = self.sync_interest_for(sender)
        return [ev] if ev is not None else []

    def handle_have(self, sender: int, piece: int) -> list[tuple[int, tuple[str, Any]]]:
        if not self.tracker.on_have(sender, piece):
            return []
        ev = self.sync_interest_for(sender)
        return [ev] if ev is not None else []

    def handle_interested(
        self, sender: int, unchoke_slots: int
    ) -> list[tuple[int, tuple[str, Any]]]:
        if sender not in self.tracker.neighbor_bits:
            return []
        self.interested_peers.add(sender)
        if not self.is_peer_unchoked(sender) and len(self.unchoked_peers) < unchoke_slots:
            self.unchoked_peers.add(sender)
            return [(sender, ("Unchoke", None))]
        return []

    def handle_not_interested(
        self, sender: int, unchoke_slots: int
    ) -> list[tuple[int, tuple[str, Any]]]:
        self.interested_peers.discard(sender)
        out: list[tuple[int, tuple[str, Any]]] = []
        if sender in self.unchoked_peers:
            self.unchoked_peers.remove(sender)
            self.purge_upload_queue_for(sender)
            out.append((sender, ("Choke", None)))
            if len(self.unchoked_peers) < unchoke_slots:
                choked_interested = [
                    p for p in self.interested_peers if not self.is_peer_unchoked(p)
                ]
                if choked_interested:
                    next_peer = min(choked_interested, key=lambda p: (-self.window_score(p), p))
                    self.unchoked_peers.add(next_peer)
                    out.append((next_peer, ("Unchoke", None)))
        elif self.opt_unchoke == sender:
            self.opt_unchoke = None
            self.purge_upload_queue_for(sender)
            out.append((sender, ("Choke", None)))
        return out

    def handle_choke(self, sender: int) -> None:
        if sender not in self.tracker.neighbor_bits:
            return
        self.choked_by.add(sender)
        pieces = self.peer_in_flight.pop(sender, None)
        if pieces:
            for piece in pieces:
                peers = self.in_flight.get(piece)
                if peers is not None:
                    peers.discard(sender)
                    if not peers:
                        del self.in_flight[piece]

    def handle_unchoke(self, sender: int) -> None:
        if sender in self.tracker.neighbor_bits:
            self.choked_by.discard(sender)

    def handle_request(self, sender: int, piece: int) -> bool:
        if not self.is_peer_unchoked(sender) or not self.bitfield.get(piece):
            return False
        key = (sender, piece)
        if key not in self.upload_queued_set:
            self.upload_queued_set.add(key)
            self.upload_queue.append(key)
            return True
        return False

    def handle_cancel(self, sender: int, piece: int) -> None:
        key = (sender, piece)
        if key in self.upload_queued_set:
            self.upload_queued_set.remove(key)
            self.upload_queue = deque(e for e in self.upload_queue if e != key)

    def pop_next_valid_upload(self) -> tuple[int, int, bytes] | None:
        while self.upload_queue:
            to, piece = self.upload_queue.popleft()
            self.upload_queued_set.discard((to, piece))
            if not self.is_peer_unchoked(to):
                continue
            payload = self.pieces[piece]
            if payload is not None:
                return (to, piece, payload)
        return None

    def handle_piece(
        self, sender: int, index: int, data: bytes, meta: TorrentMeta, now_ms: int
    ) -> list[tuple[int, tuple[str, Any]]]:
        peers = self.in_flight.get(index)
        if peers is not None:
            peers.discard(sender)
            if not peers:
                del self.in_flight[index]
        p_set = self.peer_in_flight.get(sender)
        if p_set is not None:
            p_set.discard(index)
            if not p_set:
                del self.peer_in_flight[sender]

        if index < 0 or index >= meta.piece_count or index >= len(self.pieces):
            self.pieces_rejected += 1
            return []
        if self.bitfield.get(index):
            return []
        if not meta.verify_piece(index, data):
            self.pieces_rejected += 1
            return []

        self.pieces[index] = data
        self.bitfield.set(index)
        self.rx_bytes_window[sender] = self.rx_bytes_window.get(sender, 0) + len(data)
        self.pieces_verified += 1

        out: list[tuple[int, tuple[str, Any]]] = []
        other_peers = self.in_flight.pop(index, None)
        if other_peers:
            for other in sorted(other_peers):
                oset = self.peer_in_flight.get(other)
                if oset is not None:
                    oset.discard(index)
                    if not oset:
                        del self.peer_in_flight[other]
                self.cancels_sent += 1
                out.append((other, ("Cancel", index)))

        for nb in self.tracker.sorted_neighbors:
            out.append((nb, ("Have", index)))

        for nb in sorted(self.am_interested_in):
            ev = self.sync_interest_for(nb)
            if ev is not None:
                out.append(ev)

        if self.bitfield.is_complete():
            self.endgame = False
            if self.completed_at_ms is None:
                self.completed_at_ms = now_ms
        return out

    def run_unchoke_round(
        self, unchoke_slots: int, rng: Xorshift64Star
    ) -> list[tuple[int, tuple[str, Any]]]:
        self.unchoke_rounds += 1
        prev_allowed = set(self.unchoked_peers)
        if self.opt_unchoke is not None:
            prev_allowed.add(self.opt_unchoke)

        ranked = [
            (-self.window_score(p), rng.next_u64(), p)
            for p in sorted(self.interested_peers)
        ]
        ranked.sort()
        self.unchoked_peers = {p for _, _, p in ranked[:unchoke_slots]}

        if self.opt_unchoke is not None:
            if (
                self.opt_unchoke not in self.interested_peers
                or self.opt_unchoke in self.unchoked_peers
            ):
                self.opt_unchoke = None

        new_allowed = set(self.unchoked_peers)
        if self.opt_unchoke is not None:
            new_allowed.add(self.opt_unchoke)

        out: list[tuple[int, tuple[str, Any]]] = []
        for peer in sorted(prev_allowed - new_allowed):
            self.purge_upload_queue_for(peer)
            out.append((peer, ("Choke", None)))
        for peer in sorted(new_allowed - prev_allowed):
            out.append((peer, ("Unchoke", None)))

        self.rx_bytes_window.clear()
        self.tx_bytes_window.clear()
        return out

    def run_opt_unchoke_round(
        self, rng: Xorshift64Star
    ) -> list[tuple[int, tuple[str, Any]]]:
        self.opt_unchoke_rounds += 1
        candidates = [
            p
            for p in sorted(self.interested_peers)
            if p not in self.unchoked_peers and self.opt_unchoke != p
        ]
        out: list[tuple[int, tuple[str, Any]]] = []
        idx = rng.choose_index(len(candidates))
        if idx is not None:
            chosen = candidates[idx]
            old = self.opt_unchoke
            self.opt_unchoke = chosen
            if old is not None and old not in self.unchoked_peers:
                self.purge_upload_queue_for(old)
                out.append((old, ("Choke", None)))
            out.append((chosen, ("Unchoke", None)))
        elif self.opt_unchoke is not None and self.opt_unchoke not in self.interested_peers:
            old = self.opt_unchoke
            self.opt_unchoke = None
            self.purge_upload_queue_for(old)
            out.append((old, ("Choke", None)))
        return out

    def fill_requests(
        self, max_pipeline_per_peer: int, rng: Xorshift64Star
    ) -> list[tuple[int, tuple[str, Any]]]:
        if self.is_seeder() or max_pipeline_per_peer == 0:
            self.endgame = False
            return []
        unchoked = [nb for nb in self.tracker.sorted_neighbors if nb not in self.choked_by]
        out: list[tuple[int, tuple[str, Any]]] = []

        if not self.endgame:
            for nb in unchoked:
                while len(self.peer_in_flight.get(nb, ())) < max_pipeline_per_peer:
                    piece = self.tracker.select_rarest_for_neighbor(
                        self.bitfield, nb, self.in_flight, rng
                    )
                    if piece is None:
                        break
                    self.in_flight.setdefault(piece, set()).add(nb)
                    self.peer_in_flight.setdefault(nb, set()).add(piece)
                    out.append((nb, ("Request", piece)))
            if PieceTracker.should_enter_endgame(self.bitfield, self.in_flight):
                self.endgame = True

        if self.endgame:
            for nb in unchoked:
                current = len(self.peer_in_flight.get(nb, ()))
                budget = max(0, max_pipeline_per_peer - current)
                if budget == 0:
                    continue
                cands = self.tracker.endgame_candidates_for_neighbor(
                    self.bitfield, nb, self.in_flight
                )[:budget]
                for piece in cands:
                    self.in_flight.setdefault(piece, set()).add(nb)
                    self.peer_in_flight.setdefault(nb, set()).add(piece)
                    out.append((nb, ("Request", piece)))
        return out


def transfer_time_ms(bytes_len: int, up_kbps: int, down_kbps: int) -> int:
    if bytes_len < 0:
        raise ValueError("bytes_len must be >= 0")
    min_kbps = min(up_kbps, down_kbps)
    if min_kbps <= 0:
        raise ValueError("link bandwidth must be > 0")
    bits = bytes_len * 8
    return (bits + min_kbps - 1) // min_kbps if bits > 0 else 0


def run_python_sim(cfg: SwarmConfig) -> dict[str, Any]:
    meta = TorrentMeta(cfg.piece_count, cfg.piece_len, cfg.seed)
    all_ids = list(range(cfg.peer_count))
    peers = [Peer(0, cfg.seed, cfg.piece_count, all_ids, seeder_meta=meta)]
    for pid in range(1, cfg.peer_count):
        peers.append(Peer(pid, cfg.seed, cfg.piece_count, all_ids))

    dht = DhtNetwork(DEFAULT_K, DEFAULT_ALPHA)
    seeder_nid = peers[0].node_id
    dht.add_node(seeder_nid)
    for peer in peers[1:]:
        dht.bootstrap_node(peer.node_id, seeder_nid)

    rng = Xorshift64Star(cfg.seed)
    heap: list[tuple[int, int, tuple[str, Any]]] = []
    seq = 0

    def push(t: int, payload: tuple[str, Any]) -> None:
        nonlocal seq
        heapq.heappush(heap, (t, seq, payload))
        seq += 1

    push(0, ("Bootstrap", None))
    push(cfg.unchoke_interval_ms, ("UnchokeTick", None))
    push(cfg.opt_unchoke_interval_ms, ("OptUnchokeTick", None))

    now_ms = 0
    events_processed = 0
    completion_order = [0]
    half_rtt = cfg.rtt_ms // 2

    def enqueue_control(sender: int, messages: list[tuple[int, tuple[str, Any]]]) -> None:
        if not messages:
            return
        deliver_ms = now_ms + half_rtt
        for dst, msg in messages:
            push(deliver_ms, ("DeliverMessage", (sender, dst, msg)))

    def try_start_upload(sender_id: int) -> None:
        sender = peers[sender_id]
        if sender.upload_busy:
            return
        item = sender.pop_next_valid_upload()
        if item is None:
            return
        to, piece, data = item
        receiver = peers[to]
        tx_ms = transfer_time_ms(len(data), cfg.up_kbps, cfg.down_kbps)
        start_ms = max(now_ms, sender.up_free_at_ms, receiver.down_free_at_ms)
        finish_ms = start_ms + tx_ms
        deliver_ms = finish_ms + half_rtt
        sender.up_free_at_ms = finish_ms
        receiver.down_free_at_ms = finish_ms
        sender.upload_busy = True
        sender.tx_bytes_window[to] = sender.tx_bytes_window.get(to, 0) + len(data)
        push(deliver_ms, ("DeliverMessage", (sender_id, to, ("Piece", (piece, data)))))
        push(finish_ms, ("UploadReady", sender_id))

    while heap:
        ev_time, _, (kind, payload) = heapq.heappop(heap)
        if ev_time > cfg.max_sim_time_ms:
            raise RuntimeError(f"simulation exceeded max_sim_time_ms ({cfg.max_sim_time_ms})")
        now_ms = ev_time
        events_processed += 1

        if kind == "Bootstrap":
            bf0 = peers[0].bitfield
            enqueue_control(
                0,
                [(dst, ("Bitfield", bf0.clone())) for dst in range(1, cfg.peer_count)],
            )
        elif kind == "UploadReady":
            peers[payload].upload_busy = False
            try_start_upload(payload)
        elif kind == "UnchokeTick":
            for pid, peer in enumerate(peers):
                enqueue_control(pid, peer.run_unchoke_round(cfg.unchoke_slots, rng))
            if len(completion_order) < cfg.peer_count:
                push(now_ms + cfg.unchoke_interval_ms, ("UnchokeTick", None))
        elif kind == "OptUnchokeTick":
            for pid, peer in enumerate(peers):
                enqueue_control(pid, peer.run_opt_unchoke_round(rng))
            if len(completion_order) < cfg.peer_count:
                push(now_ms + cfg.opt_unchoke_interval_ms, ("OptUnchokeTick", None))
        elif kind == "DeliverMessage":
            sender_id, to_id, (mtype, mval) = payload
            peer = peers[to_id]
            out: list[tuple[int, tuple[str, Any]]] = []
            if mtype == "Bitfield":
                out.extend(peer.handle_bitfield(sender_id, mval))
                out.extend(peer.fill_requests(cfg.max_pipeline_per_peer, rng))
            elif mtype == "Have":
                out.extend(peer.handle_have(sender_id, mval))
                out.extend(peer.fill_requests(cfg.max_pipeline_per_peer, rng))
            elif mtype == "Interested":
                out.extend(peer.handle_interested(sender_id, cfg.unchoke_slots))
            elif mtype == "NotInterested":
                out.extend(peer.handle_not_interested(sender_id, cfg.unchoke_slots))
            elif mtype == "Choke":
                peer.handle_choke(sender_id)
                out.extend(peer.fill_requests(cfg.max_pipeline_per_peer, rng))
            elif mtype == "Unchoke":
                peer.handle_unchoke(sender_id)
                out.extend(peer.fill_requests(cfg.max_pipeline_per_peer, rng))
            elif mtype == "Request":
                if peer.handle_request(sender_id, mval):
                    try_start_upload(to_id)
            elif mtype == "Cancel":
                peer.handle_cancel(sender_id, mval)
            elif mtype == "Piece":
                piece_idx, piece_bytes = mval
                was_complete = peer.completed_at_ms is not None
                out.extend(peer.handle_piece(sender_id, piece_idx, piece_bytes, meta, now_ms))
                if not was_complete and peer.completed_at_ms is not None:
                    completion_order.append(to_id)
                out.extend(peer.fill_requests(cfg.max_pipeline_per_peer, rng))
            enqueue_control(to_id, out)

        if len(completion_order) == cfg.peer_count:
            break

    completed_peers = sum(1 for p in peers if p.completed_at_ms is not None)
    completion_ticks_ms = [peers[pid].completed_at_ms or 0 for pid in completion_order]
    completion_ms = max(completion_ticks_ms) if completion_ticks_ms else 0

    state_hasher = hashlib.sha256()
    state_hasher.update(meta.root_hash)
    for pid in completion_order:
        state_hasher.update(struct.pack("<I", pid))
    for tick in completion_ticks_ms:
        state_hasher.update(struct.pack("<Q", tick))
    for peer in peers:
        for word in peer.bitfield.words:
            state_hasher.update(struct.pack("<Q", word))

    lookup = dht.find_node(peers[0].node_id, peers[-1].node_id)
    dht_hops = lookup[1] if lookup is not None else 0
    dht_found = lookup[2] if lookup is not None else False

    return {
        "seed": cfg.seed,
        "peers": cfg.peer_count,
        "pieces": cfg.piece_count,
        "piece_len": cfg.piece_len,
        "completed_peers": completed_peers,
        "all_complete": completed_peers == cfg.peer_count,
        "completion_ms": completion_ms,
        "events_processed": events_processed,
        "pieces_verified": sum(p.pieces_verified for p in peers),
        "pieces_rejected": sum(p.pieces_rejected for p in peers),
        "cancels_sent": sum(p.cancels_sent for p in peers),
        "unchoke_rounds": sum(p.unchoke_rounds for p in peers),
        "opt_unchoke_rounds": sum(p.opt_unchoke_rounds for p in peers),
        "completion_order": completion_order,
        "completion_ticks_ms": completion_ticks_ms,
        "torrent_root_hash": meta.root_hash.hex(),
        "swarm_state_hash": state_hasher.hexdigest(),
        "dht_nodes": len(dht.nodes),
        "dht_lookup_hops": dht_hops,
        "dht_lookup_found": dht_found,
    }


def timed_subprocess(cmd: list[str], runs: int) -> tuple[dict[str, Any], list[float]]:
    # One unmeasured warmup absorbs OS binary/interpreter page-cache startup.
    warmup = subprocess.run(cmd, check=True, capture_output=True, text=True, timeout=60)
    expected_payload: dict[str, Any] = json.loads(warmup.stdout.strip())
    samples_ms: list[float] = []
    for run_idx in range(runs):
        t0 = time.perf_counter()
        proc = subprocess.run(cmd, check=True, capture_output=True, text=True, timeout=60)
        elapsed_ms = (time.perf_counter() - t0) * 1000.0
        samples_ms.append(elapsed_ms)
        payload = json.loads(proc.stdout.strip())
        if payload != expected_payload:
            raise AssertionError(
                f"nondeterministic subprocess output on run {run_idx + 1} for {cmd[0]}"
            )
    return expected_payload, samples_ms


def verify_exact_match(rust_res: dict[str, Any], py_res: dict[str, Any], peers: int, pieces: int) -> None:
    if not rust_res.get("all_complete") or not py_res.get("all_complete"):
        raise AssertionError("swarm did not reach 100% completion")
    if rust_res["completed_peers"] != peers or py_res["completed_peers"] != peers:
        raise AssertionError("completed_peers does not equal configured peer count")
    if len(rust_res["completion_order"]) != peers or len(rust_res["completion_ticks_ms"]) != peers:
        raise AssertionError("completion_order/ticks length mismatch")
    if rust_res["completion_order"][0] != 0:
        raise AssertionError("initial seeder (peer 0) must be first in completion_order")
    if sorted(rust_res["completion_order"]) != list(range(peers)):
        raise AssertionError("completion_order must be a permutation of 0..peers")
    ticks = rust_res["completion_ticks_ms"]
    if any(ticks[i] > ticks[i + 1] for i in range(len(ticks) - 1)):
        raise AssertionError("completion_ticks_ms must be nondecreasing")
    if not rust_res["dht_lookup_found"]:
        raise AssertionError("expected Kademlia DHT lookup to locate target peer")
    expected_verified = (peers - 1) * pieces
    if rust_res["pieces_verified"] != expected_verified:
        raise AssertionError(
            f"expected {expected_verified} verified pieces, got {rust_res['pieces_verified']}"
        )
    if rust_res["pieces_rejected"] != 0 or py_res["pieces_rejected"] != 0:
        raise AssertionError("unexpected rejected pieces during clean swarm replay")

    keys = [
        "seed",
        "peers",
        "pieces",
        "piece_len",
        "completed_peers",
        "all_complete",
        "completion_ms",
        "events_processed",
        "pieces_verified",
        "pieces_rejected",
        "cancels_sent",
        "unchoke_rounds",
        "opt_unchoke_rounds",
        "completion_order",
        "completion_ticks_ms",
        "torrent_root_hash",
        "swarm_state_hash",
        "dht_nodes",
        "dht_lookup_hops",
        "dht_lookup_found",
    ]
    for k in keys:
        if rust_res[k] != py_res[k]:
            raise AssertionError(f"mismatch on {k}: rust={rust_res[k]!r} != python={py_res[k]!r}")


def write_results(out_dir: Path, report: dict[str, Any]) -> None:
    out_dir.mkdir(parents=True, exist_ok=True)
    (out_dir / "latest.json").write_text(json.dumps(report, indent=2) + "\n", encoding="utf-8")
    md = "\n".join(
        [
            "# Benchmark Results",
            "",
            f"- **Config:** `{report['peers']} peers`, `{report['pieces']} pieces`, `{report['piece_len']} B/piece`, `seed={report['seed']}`, `runs={report['runs']}`",
            f"- **Exact Match:** `{'PASS' if report['verified_match'] else 'UNVERIFIED'}` (`swarm_state_hash={report['swarm_state_hash']}`)",
            f"- **Torrent Root Hash:** `{report['torrent_root_hash']}`",
            f"- **Simulated Completion:** `{report['completion_ms']} ms` (`{report['events_processed']}` events, `{report['pieces_verified']}` verified pieces, `{report['cancels_sent']}` Endgame cancels)",
            "",
            "| Implementation | Median Wall-Clock (ms) | Mean Wall-Clock (ms) | Speedup vs Python Subprocess |",
            "|---|---:|---:|---:|",
            f"| Rust release CLI (`bittorrent-sim`) | {report['rust_ms']:.2f} | {report['rust_mean_ms']:.2f} | {report['speedup']:.2f}x |",
            f"| Pure-Python subprocess baseline | {report['python_ms']:.2f} | {report['python_mean_ms']:.2f} | 1.00x |",
            f"| Pure-Python in-process baseline | {report['python_inproc_ms']:.2f} | {report['python_inproc_mean_ms']:.2f} | — |",
            "",
        ]
    )
    (out_dir / "latest.md").write_text(md, encoding="utf-8")


def main() -> int:
    parser = argparse.ArgumentParser(description="BitTorrent simulator Python baseline & benchmark")
    parser.add_argument("--peers", type=int, default=20)
    parser.add_argument("--pieces", type=int, default=64)
    parser.add_argument("--piece-len", type=int, default=4096)
    parser.add_argument("--up-kbps", type=int, default=64)
    parser.add_argument("--down-kbps", type=int, default=256)
    parser.add_argument("--rtt-ms", type=int, default=40)
    parser.add_argument("--seed", type=int, default=42)
    parser.add_argument("--runs", type=int, default=5)
    parser.add_argument("--rust-bin", type=Path, default=None)
    parser.add_argument("--verify-match", action="store_true")
    parser.add_argument("--python-only", action="store_true")
    parser.add_argument("--out-dir", type=Path, default=None)
    args = parser.parse_args()

    if (
        args.peers < 2
        or args.pieces < 1
        or args.piece_len < 1
        or args.up_kbps < 1
        or args.down_kbps < 1
        or args.rtt_ms < 0
        or args.seed < 0
        or args.seed > MASK64
        or args.runs < 1
    ):
        print("error: invalid benchmark parameters", file=sys.stderr)
        return 2

    cfg = SwarmConfig(
        peer_count=args.peers,
        piece_count=args.pieces,
        piece_len=args.piece_len,
        up_kbps=args.up_kbps,
        down_kbps=args.down_kbps,
        rtt_ms=args.rtt_ms,
        seed=args.seed,
    )

    if args.python_only:
        print(json.dumps(run_python_sim(cfg), separators=(",", ":")))
        return 0

    repo_root = Path(__file__).resolve().parent.parent
    rust_bin = args.rust_bin or (repo_root / "target" / "release" / "bittorrent-sim")
    if not rust_bin.is_file():
        print(
            f"error: release binary not found at {rust_bin}; run `cargo build --release` first",
            file=sys.stderr,
        )
        return 1

    common_flags = [
        "--peers",
        str(args.peers),
        "--pieces",
        str(args.pieces),
        "--piece-len",
        str(args.piece_len),
        "--up-kbps",
        str(args.up_kbps),
        "--down-kbps",
        str(args.down_kbps),
        "--rtt-ms",
        str(args.rtt_ms),
        "--seed",
        str(args.seed),
    ]

    rust_res, rust_samples = timed_subprocess([str(rust_bin), *common_flags, "--json"], args.runs)
    py_res, py_samples = timed_subprocess(
        [sys.executable, str(Path(__file__).resolve()), "--python-only", *common_flags],
        args.runs,
    )

    py_inproc_warmup = run_python_sim(cfg)
    py_inproc_samples: list[float] = []
    for run_idx in range(args.runs):
        t0 = time.perf_counter()
        res = run_python_sim(cfg)
        py_inproc_samples.append((time.perf_counter() - t0) * 1000.0)
        if res != py_inproc_warmup:
            raise AssertionError(f"nondeterministic in-process Python run {run_idx + 1}")
    py_inproc = py_inproc_warmup
    py_inproc_ms = statistics.median(py_inproc_samples)
    py_inproc_mean_ms = statistics.mean(py_inproc_samples)

    if args.verify_match:
        verify_exact_match(rust_res, py_res, args.peers, args.pieces)
        verify_exact_match(rust_res, py_inproc, args.peers, args.pieces)

    rust_med = statistics.median(rust_samples)
    py_med = statistics.median(py_samples)
    speedup = py_med / rust_med if rust_med > 0 else 0.0

    report = {
        "peers": args.peers,
        "pieces": args.pieces,
        "piece_len": args.piece_len,
        "seed": args.seed,
        "runs": args.runs,
        "verified_match": bool(args.verify_match),
        "all_complete": rust_res["all_complete"],
        "completed_peers": rust_res["completed_peers"],
        "completion_ms": rust_res["completion_ms"],
        "events_processed": rust_res["events_processed"],
        "pieces_verified": rust_res["pieces_verified"],
        "cancels_sent": rust_res["cancels_sent"],
        "unchoke_rounds": rust_res["unchoke_rounds"],
        "opt_unchoke_rounds": rust_res["opt_unchoke_rounds"],
        "dht_nodes": rust_res["dht_nodes"],
        "dht_lookup_hops": rust_res["dht_lookup_hops"],
        "dht_lookup_found": rust_res["dht_lookup_found"],
        "torrent_root_hash": rust_res["torrent_root_hash"],
        "swarm_state_hash": rust_res["swarm_state_hash"],
        "rust_ms": round(rust_med, 3),
        "rust_mean_ms": round(statistics.mean(rust_samples), 3),
        "python_ms": round(py_med, 3),
        "python_mean_ms": round(statistics.mean(py_samples), 3),
        "python_inproc_ms": round(py_inproc_ms, 3),
        "python_inproc_mean_ms": round(py_inproc_mean_ms, 3),
        "speedup": round(speedup, 2),
    }

    if args.out_dir is not None:
        write_results(args.out_dir, report)

    print(json.dumps(report, indent=2))
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
