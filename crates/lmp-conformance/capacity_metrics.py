#!/usr/bin/env python3
"""Summarize capacity_local.py resources, or sample a new private Linux run.

  capacity_metrics.py summary DIR
  capacity_metrics.py collect DIR [--interval-ms 1000] -- [capacity_local.py options except --output]

Only samples inside the scheduled measurement count. The first and last
samples define the actual observation span. Peaks are sampled, not kernel
high-water marks. TCP counters cover the entire network namespace.
The sidecar is DIR.metrics.csv. Older address-filtered CSV files cannot
prove per-process socket ownership and are labeled as such.
"""

import argparse
import csv
import json
import math
import os
from pathlib import Path
import signal
import stat
import subprocess
import sys
import time


RUNNER = Path(__file__).with_name("capacity_local.py")
TCP = ("RetransSegs", "ListenDrops", "ListenOverflows", "TCPBacklogDrop", "TCPRcvQDrop")
CPU = ("node_cpu_s", "worker_cpu_s")
DROPS = ("udp_node_drops", "udp_worker_drops")
FIELDS = ("mono_ns", *CPU, "node_rss", "worker_rss", *DROPS, "udp_q_peak", *TCP)
SECOND = 1_000_000_000


def metrics_file(output):
    return output.with_name(output.name + ".metrics.csv")


def fields(line):
    result = {}
    for item in line.split():
        key, value = item.split("=", 1)
        if not value or key in result:
            raise ValueError(f"missing or duplicate value for {key}")
        result[key] = value
    return result


def window(plan, release):
    start = release["start_monotonic_ns"]
    rounds, interval = plan["rounds"], plan["round_ms"]
    if any(type(v) is not int or v <= 0 for v in (start, rounds, interval)):
        raise ValueError("invalid monotonic start, round count or interval")
    return start, start + rounds * interval * 1_000_000


def verify_report(output, plan, release):
    # capacity_report.py owns the latency verdict. Check the pooled line only,
    # as a mixed-occupancy run can also contain one line per room size.
    with (output / "report.txt").open() as stream:
        report = fields(stream.readline())
    mode = plan["transport"]
    workers = plan["workers"]
    if mode not in ("quic", "mixed", "wss") or not 1 <= len(workers) <= 254:
        raise ValueError("invalid transport or worker count")
    if type(release["run_id"]) is not int or not 0 <= release["run_id"] < 1 << 64:
        raise ValueError("invalid release run ID")
    rooms = connected = retries = 0
    for index, worker in enumerate(workers, 1):
        count, members = worker["rooms"], worker["members"]
        if (worker["first_room"] != rooms or type(count) is not int or type(members) is not int
                or min(count, members) <= 0
                or (mode == "mixed" and members % 2)):
            raise ValueError("invalid worker allocation")
        path = output / f"worker-{index}.log"
        with path.open() as stream:
            ready = [fields(line[6:]) for line in stream if line.startswith("ready ")]
        expected = dict(rooms=count, members_per_room=members, connected=count * members, run_id=release["run_id"])
        if len(ready) != 1 or any(ready[0].get(key) != str(value) for key, value in expected.items()):
            raise ValueError(f"missing or mismatched worker readiness in {path}")
        expected_web = {"quic": 0, "mixed": count * members // 2, "wss": count * members}[mode]
        if ready[0].get("transport", "quic") != mode or int(ready[0].get("wss_connected", "0")) != expected_web:
            raise ValueError(f"wrong transport in {path}")
        retry = int(ready[0]["admission_retries"])
        if retry < 0:
            raise ValueError("negative admission retries")
        retries += retry
        rooms += count
        connected += count * members
    web = {"quic": 0, "mixed": connected // 2, "wss": connected}[mode]
    totals = dict(transport=mode, connected=connected, wss_connected=web, quic_connected=connected - web)
    if (plan["rooms"] != rooms or plan["connections"] != connected or plan["wss_connections"] != web
            or plan["quic_connections"] != connected - web
            or any(release[key] != value for key, value in totals.items())):
        raise ValueError("release differs from plan")
    totals.update(rooms=rooms, intents=rooms * plan["rounds"], receipts=connected * plan["rounds"])
    if any(report.get(key) != str(value) for key, value in totals.items()):
        raise ValueError("incomplete or mismatched capacity report")
    p99 = float(report["p99_ms"])
    if not math.isfinite(p99) or p99 < 0 or report["p99_below_50_ms"] not in ("true", "false"):
        raise ValueError("invalid latency report")
    return dict(**totals, admission_retries=retries, p99_ms=p99,
                p99_below_50_ms=report["p99_below_50_ms"] == "true")


def summarize(output):
    plan = json.loads((output / "plan.json").read_text())
    release = json.loads((output / "release.json").read_text())
    start, end = window(plan, release)
    result = verify_report(output, plan, release)
    first = last = None
    count = peak_combined = peak_queue = 0
    peak_rss = {"node": 0, "worker": 0}
    previous = 0
    with metrics_file(output).open(newline="") as stream:
        reader = csv.DictReader(stream, strict=True)
        header = reader.fieldnames or []
        if len(set(header)) != len(header) or not set(FIELDS).issubset(header):
            raise ValueError("invalid metrics CSV header")
        owned = "run_id" in header
        for row in reader:
            if None in row or None in row.values() or (owned and row["run_id"] != str(release["run_id"])):
                raise ValueError(f"invalid or mismatched metrics row {reader.line_num}")
            stamp = int(row["mono_ns"])
            if stamp <= previous:
                raise ValueError("metrics timestamps must strictly increase")
            previous = stamp
            if not start <= stamp <= end:
                continue
            data = {key: float(row[key]) if key in CPU else int(row[key]) for key in FIELDS}
            if any(value < 0 or not math.isfinite(value) for value in data.values()):
                raise ValueError("invalid resource sample")
            if min(data["node_rss"], data["worker_rss"]) == 0:
                raise ValueError("missing participant during measurement")
            if last and any(data[key] < last[key] for key in (*CPU, *DROPS, *TCP)):
                raise ValueError("resource counter decreased during measurement")
            first = first or data
            last = data
            count += 1
            for role in peak_rss:
                peak_rss[role] = max(peak_rss[role], data[role + "_rss"])
            peak_combined = max(peak_combined, data["node_rss"] + data["worker_rss"])
            peak_queue = max(peak_queue, data["udp_q_peak"])
    if count < 2:
        raise ValueError("need two samples inside the measurement window")
    seconds = (last["mono_ns"] - first["mono_ns"]) / SECOND

    def delta(key):
        return last[key] - first[key]

    result.update(run_id=release["run_id"], samples=count, scheduled_s=(end - start) / SECOND,
                  sampled_s=seconds, first_offset_s=(first["mono_ns"] - start) / SECOND,
                  last_gap_s=(end - last["mono_ns"]) / SECOND,
                  peak_combined_rss_bytes=peak_combined,
                  udp_scope="participant_socket_inodes" if owned else "legacy_loopback_address_filter",
                  peak_node_udp_rx_queue_bytes=peak_queue,
                  tcp_network_namespace_delta={key: delta(key) for key in TCP})
    for role in ("node", "worker"):
        result[role] = dict(mean_cpu_cores=round(delta(role + "_cpu_s") / seconds, 6),
                            peak_rss_bytes=peak_rss[role],
                            udp_socket_drops=delta(f"udp_{role}_drops"))
    return result


def tcp_counters(proc):
    result = {}
    for filename, group, keys in (("snmp", "Tcp:", TCP[:1]), ("netstat", "TcpExt:", TCP[1:])):
        names, values = [line.split()[1:] for line in (proc / "net" / filename).read_text().splitlines()
                         if line.startswith(group)]
        counters = dict(zip(names, values, strict=True))
        result.update({key: int(counters[key]) for key in keys})
    return result


def process_stats(directory, coordinator):
    # The executable name in field 2 of proc(5) can contain spaces and ')'.
    fields = (directory / "stat").read_text().rsplit(")", 1)[1].split()
    if int(fields[1]) != coordinator:
        raise ValueError("PID does not belong to this capacity coordinator")
    return int(fields[19]), int(fields[11]) + int(fields[12]), int(fields[21])


def participants(output, plan, coordinator, proc):
    # Capture ownership once after admission. Re-scanning every TCP descriptor
    # per sample would heavily bias WebSocket workloads.
    processes, sockets = [], {}
    for index in range(len(plan["workers"]) + 1):
        name = f"worker-{index}" if index else "node"
        directory = proc / str(int((output / f"{name}.pid").read_text()))
        if any(previous == directory for _, previous, _ in processes):
            raise ValueError("duplicate participant PID")
        birth, _, _ = process_stats(directory, coordinator)
        role = "worker" if index else "node"
        processes.append((role, directory, birth))
        if index and plan["transport"] == "wss":
            continue  # WSS-only generators do not open UDP endpoints.
        for fd in (directory / "fd").iterdir():
            try:
                info = fd.stat()
            except FileNotFoundError:
                continue
            if stat.S_ISSOCK(info.st_mode):
                sockets[info.st_ino] = role
    return processes, sockets


def udp_counters(proc, sockets):
    result = dict(udp_node_drops=0, udp_worker_drops=0, udp_q_peak=0)
    found = set()
    with (proc / "net/udp").open() as stream:
        next(stream, None)
        for line in stream:
            parts = line.split()
            inode = int(parts[9])
            if role := sockets.get(inode):
                found.add(inode)
                result[f"udp_{role}_drops"] += int(parts[-1])
                if role == "node":
                    queue = int(parts[4].split(":")[1], 16)
                    result["udp_q_peak"] = max(result["udp_q_peak"], queue)
    return result, found


def monitor(process, output, writer, interval_ms):
    while process.poll() is None:
        try:
            release = json.loads((output / "release.json").read_text())
            break
        except (FileNotFoundError, json.JSONDecodeError):
            time.sleep(0.1)
    else:
        return
    proc = Path("/proc")
    plan = json.loads((output / "plan.json").read_text())
    start, end = window(plan, release)
    processes, sockets = participants(output, plan, process.pid, proc)
    _, expected = udp_counters(proc, sockets)
    worker_count = sum(sockets[inode] == "worker" for inode in expected)
    planned = 0 if plan["transport"] == "wss" else len(plan["workers"]) * plan["sources_per_worker"]
    if worker_count != planned or worker_count == len(expected):
        raise ValueError("missing UDP sockets for a participant group")
    tick_rate, page_size = os.sysconf("SC_CLK_TCK"), os.sysconf("SC_PAGE_SIZE")
    target = start
    while target <= end:
        try:
            process.wait(timeout=max(0, (target - time.monotonic_ns()) / SECOND))
            break
        except subprocess.TimeoutExpired:
            pass
        now = time.monotonic_ns()
        if now > end:
            break
        udp, found = udp_counters(proc, sockets)
        if found != expected:
            raise ValueError("participant UDP sockets changed during measurement")
        row = dict(run_id=release["run_id"], mono_ns=now, node_cpu_s=0, worker_cpu_s=0,
                   node_rss=0, worker_rss=0, **udp, **tcp_counters(proc))
        for role, directory, birth in processes:
            current, ticks, rss = process_stats(directory, process.pid)
            if current != birth:
                raise ValueError("participant PID was reused")
            row[role + "_cpu_s"] += ticks / tick_rate
            row[role + "_rss"] += rss * page_size
        writer.writerow(row)
        target = now + interval_ms * 1_000_000


def collect(output, options, interval_ms):
    if (output.exists() or output.is_symlink() or not options
            or any(flag.partition("=")[0] in {"--output", "--dry-run"} for flag in options)):
        raise ValueError("use a new directory and live capacity_local.py options")
    if not RUNNER.is_file():
        raise ValueError("capacity_local.py must be installed beside this script")
    output.parent.mkdir(parents=True, exist_ok=True)
    command = [sys.executable, "-B", RUNNER, *options, "--output", output]
    fd = os.open(metrics_file(output), os.O_WRONLY | os.O_CREAT | os.O_EXCL, 0o600)
    with os.fdopen(fd, "w", buffering=1, newline="") as stream:
        writer = csv.DictWriter(stream, fieldnames=("run_id", *FIELDS))
        writer.writeheader()
        with subprocess.Popen(command, stdin=subprocess.DEVNULL, start_new_session=True) as process:
            try:
                monitor(process, output, writer, interval_ms)
                return process.wait()
            finally:
                if process.poll() is None:
                    process.terminate()
                    try:
                        process.wait(timeout=60)
                    except subprocess.TimeoutExpired:
                        os.killpg(process.pid, signal.SIGKILL)


def main():
    parser = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    parser.add_argument("action", choices=("summary", "collect"))
    parser.add_argument("output", type=Path)
    parser.add_argument("--interval-ms", type=int, default=1000)
    args, options = parser.parse_known_args()
    try:
        status = 0
        if args.action == "collect":
            if options[:1] == ["--"]:
                options = options[1:]
            if not sys.platform.startswith("linux") or args.interval_ms < 1:
                parser.error("collection requires Linux and a positive sampling interval")
            signal.signal(signal.SIGTERM, lambda *_: sys.exit(143))
            status = collect(args.output, options, args.interval_ms)
            if status and not (args.output / "report.txt").is_file():
                return status
        elif options:
            parser.error("unexpected arguments for summary")
        print(json.dumps(summarize(args.output), indent=2))
        return status
    except (OSError, ValueError, TypeError, KeyError, IndexError, OverflowError, csv.Error) as error:
        parser.error(str(error))


if __name__ == "__main__":
    raise SystemExit(main())
