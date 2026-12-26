#!/usr/bin/env python3
"""Verify and combine complete ListenMesh capacity measurements."""

import argparse
from collections import Counter
import csv
from ipaddress import IPv4Address
from pathlib import Path
from string import hexdigits


COLUMNS = [
    "node", "certificate_sha256", "start_unix_ns", "round_ms", "members",
    "room", "round", "latency_ns",
]
GLOBAL_COLUMNS = [*COLUMNS, "total_rooms", "scheduled_unix_ns"]
COORDINATED_COLUMNS = [*GLOBAL_COLUMNS, "run_id"]
WSS_COLUMNS = ["transport", "wss_node", "wss_certificate_sha256", "wss_members"]
TARGET_NS = 50_000_000
MAX_U32 = (1 << 32) - 1


def latency_summary(values):
    ordered = sorted(values)
    count = len(ordered)
    return ordered[count - count // 100 - 1], ordered[-1]


def loopback_host(address):
    host, _, port = address.partition(":")
    if not IPv4Address(host).is_loopback or not port.isdecimal() or not 0 < int(port) <= 65535:
        raise ValueError("expected an IPv4 loopback address with a port")
    return host


def sample_transport(row, count, at):
    if "transport" not in row:
        return "quic", None, 0
    mode = row["transport"]
    web = int(row["wss_members"])
    if mode not in ("wss", "mixed") or (web if mode == "wss" else 2 * web) != count:
        raise ValueError(f"unexpected WSS membership at {at}")
    node, pin = row["wss_node"], row["wss_certificate_sha256"]
    if (loopback_host(node) != loopback_host(row["node"])
            or len(pin) != 64 or any(c not in hexdigits for c in pin)):
        raise ValueError(f"invalid WSS node or pin at {at}")
    return mode, (node, pin), web


def measure(paths, first_room, rooms, members, rounds, start_at, *,
            total_rooms=None, round_ms=None, run_id=None, expected_members=None,
            transport=None, expected_wss=None):
    end_room = first_room + rooms
    if total_rooms is not None and not end_room <= total_rooms <= MAX_U32:
        raise ValueError("requested range or total room count is invalid")
    if round_ms is not None and not 0 < round_ms <= MAX_U32:
        raise ValueError("requested round interval is invalid")
    if run_id is not None and not 0 <= run_id < 1 << 64:
        raise ValueError("requested run ID is invalid")
    schedule = None
    member_counts = {}
    wss_counts = {}
    observations = {}
    for path in paths:
        with path.open(encoding="utf-8", newline="") as source:
            reader = csv.DictReader(source)
            columns = reader.fieldnames or []
            if columns[-len(WSS_COLUMNS):] == WSS_COLUMNS:
                columns = columns[:-len(WSS_COLUMNS)]
            coordinated = columns == COORDINATED_COLUMNS
            global_schedule = coordinated or columns == GLOBAL_COLUMNS
            if not global_schedule and columns != COLUMNS:
                raise ValueError(f"unexpected columns in {path}")
            if total_rooms is not None and not global_schedule:
                raise ValueError(f"missing global schedule in {path}")
            for row in reader:
                at = f"{path}:{reader.line_num}"
                if None in row or None in row.values():
                    raise ValueError(f"invalid sample row at {at}")
                node, pin = row["node"], row["certificate_sha256"]
                start, interval = int(row["start_unix_ns"]), int(row["round_ms"])
                count, room, cycle = int(row["members"]), int(row["room"]), int(row["round"])
                latency = int(row["latency_ns"])
                if not node or len(pin) != 64 or any(c not in hexdigits for c in pin) or start <= 0 or interval <= 0:
                    raise ValueError(f"invalid node or schedule at {at}")
                if start_at is not None and start != start_at * 1_000_000_000:
                    raise ValueError(f"sample differs from the requested start time at {at}")
                if round_ms is not None and interval != round_ms:
                    raise ValueError(f"sample differs from the requested round interval at {at}")
                if count < members or not first_room <= room < end_room:
                    raise ValueError(f"unexpected room or insufficient members at {at}")
                if expected_members is not None and count != expected_members.get(room):
                    raise ValueError(f"room {room} differs from planned membership at {at}")
                if not 0 <= cycle < rounds or latency < 0:
                    raise ValueError(f"invalid round or latency at {at}")
                sample_run = int(row["run_id"]) if coordinated else None
                if sample_run is not None and not 0 <= sample_run < 1 << 64:
                    raise ValueError(f"invalid run ID at {at}")
                if run_id is not None and sample_run != run_id:
                    raise ValueError(f"sample differs from the requested run ID at {at}")
                planned_rooms = None
                if global_schedule:
                    planned_rooms = int(row["total_rooms"])
                    if not end_room <= planned_rooms <= MAX_U32 or (
                        total_rooms is not None and planned_rooms != total_rooms
                    ):
                        raise ValueError(f"unexpected total room count at {at}")
                    start_seconds, subsecond_ns = divmod(start, 1_000_000_000)
                    if subsecond_ns or start_seconds >= (1 << 64) or max(interval, rounds) > MAX_U32:
                        raise ValueError(f"invalid global schedule at {at}")
                    offset_ms = cycle * interval + room * interval // planned_rooms
                    if int(row["scheduled_unix_ns"]) != start + offset_ms * 1_000_000:
                        raise ValueError(f"incorrect scheduled issue time at {at}")
                mode, endpoint, web = sample_transport(row, count, at)
                if transport is not None and mode != transport:
                    raise ValueError(f"sample differs from requested transport at {at}")
                if expected_wss is not None and endpoint != expected_wss:
                    raise ValueError(f"unexpected WSS node or pin at {at}")
                wss_counts[room] = web
                current_schedule = (node, pin, start, interval, planned_rooms, sample_run, mode, endpoint)
                if schedule is None:
                    schedule = current_schedule
                if schedule != current_schedule or member_counts.setdefault(room, count) != count:
                    raise ValueError(f"node, transport, run, schedule or room size differs at {at}")
                key = (room, cycle)
                if key in observations:
                    raise ValueError(f"duplicate room and round at {at}")
                observations[key] = latency

    expected = rooms * rounds
    if len(observations) != expected:
        raise ValueError(f"received {len(observations)} of {expected} required room samples")
    p99, maximum = latency_summary(observations.values())
    connected, wss = sum(member_counts.values()), sum(wss_counts.values())
    print(
        f"rooms={rooms} min_members_per_room={min(member_counts.values())} "
        f"connected={connected} intents={expected} receipts={connected * rounds} "
        f"transport={mode} wss_connected={wss} quic_connected={connected - wss} "
        f"p99_ms={p99 / 1_000_000:.3f} max_ms={maximum / 1_000_000:.3f} "
        f"p99_below_50_ms={str(p99 < TARGET_NS).lower()}"
    )
    room_counts = Counter(member_counts.values())
    if len(room_counts) > 1:
        by_size = {count: [] for count in room_counts}
        for (room, _), latency in observations.items():
            by_size[member_counts[room]].append(latency)
        for count in sorted(room_counts):
            latencies = by_size[count]
            class_p99, class_max = latency_summary(latencies)
            print(f"members_per_room={count} rooms={room_counts[count]} intents={len(latencies)} "
                  f"p99_ms={class_p99 / 1_000_000:.3f} max_ms={class_max / 1_000_000:.3f}")
    return p99 < TARGET_NS


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("samples", type=Path, nargs="+")
    parser.add_argument("--transport", choices=("quic", "wss", "mixed"), help="required transport mix")
    parser.add_argument("--first-room", type=int, default=0)
    parser.add_argument("--rooms", type=int, default=5_000)
    parser.add_argument("--total-rooms", type=int, help="require the global schedule for this many rooms")
    parser.add_argument("--members", type=int, default=200)
    parser.add_argument("--rounds", type=int, default=3)
    parser.add_argument("--round-ms", type=int, help="expected interval between rounds in milliseconds")
    parser.add_argument("--run-id", type=int, help="expected coordinated run ID")
    parser.add_argument("--start-at", type=int, help="expected common Unix start in seconds")
    args = parser.parse_args()
    if min(args.rooms, args.members, args.rounds) < 1 or args.first_room < 0:
        parser.error("invalid room range, membership or round count")
    try:
        passed = measure(
            args.samples, args.first_room, args.rooms, args.members, args.rounds, args.start_at,
            total_rooms=args.total_rooms, round_ms=args.round_ms, run_id=args.run_id, transport=args.transport,
        )
    except (TypeError, ValueError, OSError, csv.Error) as error:
        parser.error(str(error))
    return 0 if passed else 1


if __name__ == "__main__":
    raise SystemExit(main())
