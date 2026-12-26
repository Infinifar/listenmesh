#!/usr/bin/env python3
"""Run a coordinated capacity measurement against a private IPv4 loopback node."""

import argparse
import asyncio
from contextlib import redirect_stdout, suppress
from io import StringIO
import hashlib
import json
import os
from pathlib import Path
import secrets
import signal
import socket
import ssl
import subprocess
import sys
import time

from capacity_report import MAX_U32, measure


ROOT = Path(__file__).resolve().parents[2]
TLS_NAME = "capacity.listenmesh.test"
MAX_CONNECTIONS = 100_000
ORIGIN = "https://player.example"
READY_INTERVAL = 0.05
START_LEAD_SECONDS = 4
SHUTDOWN_SECONDS = 20


def plan_run(args):
    groups = args.room_group or [(args.rooms, args.members or 200, args.workers or 1)]
    if any(workers > rooms for rooms, _, workers in groups) or sum(group[2] for group in groups) > 254:
        raise ValueError("worker and source counts must fit the loopback address plan")
    first_room = 0
    workers = []
    for rooms, members, count in groups:
        per_worker, remainder = divmod(rooms, count)
        for index in range(count):
            count_for_worker = per_worker + (index < remainder)
            workers.append({"first_room": first_room, "rooms": count_for_worker, "members": members})
            first_room += count_for_worker
    room_sizes = {members for _, members, _ in groups}
    if args.transport == "mixed" and any(size % 2 for size in room_sizes):
        raise ValueError("mixed rooms require an even number of members")
    connections = sum(rooms * members for rooms, members, _ in groups)
    web = {"quic": 0, "wss": connections, "mixed": connections // 2}[args.transport]
    return {
        "rooms": first_room,
        "members": next(iter(room_sizes)) if len(room_sizes) == 1 else None,
        "connections": connections,
        "transport": args.transport,
        "wss_connections": web,
        "quic_connections": connections - web,
        "sources_per_worker": args.sources,
        "rounds": args.rounds,
        "round_ms": args.round_ms,
        "udp_recv_sockets": args.udp_recv_sockets,
        "udp_recv_buffer": args.udp_recv_buffer,
        "worker_udp_recv_buffer": args.worker_udp_recv_buffer,
        "workers": workers,
    }


def check_socket_limit(plan):
    # The node holds a TCP listener and every accepted WSS connection.
    # Mixed workers also keep their own QUIC source sockets. These are
    # lower bounds, excluding the runtime, files, pipes and storage.
    if not plan["wss_connections"] or os.name != "posix":
        return
    import resource
    soft, _ = resource.getrlimit(resource.RLIMIT_NOFILE)
    if soft == resource.RLIM_INFINITY:
        return
    node = plan["wss_connections"] + 1 + plan["udp_recv_sockets"]
    largest = max(w["rooms"] * w["members"] for w in plan["workers"])
    worker = largest if plan["transport"] == "wss" else largest // 2 + plan["sources_per_worker"]
    if soft <= max(node, worker):
        raise ValueError(f"RLIMIT_NOFILE soft limit {soft} is insufficient for "
                         f"{node} node sockets and up to {worker} sockets per worker. "
                         "Raise the per-process limit with headroom before launching.")


def taskset(cpus):
    return ["taskset", "-c", ",".join(map(str, cpus))] if cpus else []


def assign_cpus(eligible, node_count, worker_count, counts):
    node, remaining = eligible[:node_count], eligible[node_count:]
    required = worker_count if counts is None else sum(counts)
    if len(remaining) < required:
        raise ValueError(f"CPU affinity must allow {node_count + required} CPUs for the node and workers")
    if counts is None:
        return node, [remaining[index::worker_count] for index in range(worker_count)]
    workers = []
    offset = 0
    for count in counts:
        workers.append(remaining[offset:offset + count])
        offset += count
    return node, workers


async def spawn(command, log, *, stdin=asyncio.subprocess.DEVNULL):
    with log.open("xb") as output:
        return await asyncio.create_subprocess_exec(
            *command, stdin=stdin, stdout=output, stderr=asyncio.subprocess.STDOUT,
        )


def require_live(children):
    for process, log in children:
        if process.returncode is not None:
            raise RuntimeError(f"process exited with code {process.returncode}; see {log}")


async def wait_for_line(log, prefix, children):
    with log.open("rb") as stream:
        while True:
            require_live(children)
            offset = stream.tell()
            line = stream.readline()
            if line.endswith(b"\n"):
                if line.startswith(prefix):
                    return line.decode("utf-8").strip()
                continue
            stream.seek(offset)
            await asyncio.sleep(READY_INTERVAL)


async def stop(process):
    if process.returncode is not None:
        return
    with suppress(ProcessLookupError):
        process.terminate()
    try:
        await asyncio.wait_for(process.wait(), SHUTDOWN_SECONDS)
    except TimeoutError:
        with suppress(ProcessLookupError):
            process.kill()
        await process.wait()


async def init_node(args, output):
    catalog = output / "catalog"
    topology = output / "nodes.txt"
    log = output / "rebalance.log"
    with socket.socket(socket.AF_INET, socket.SOCK_DGRAM) as reservation:
        reservation.bind(("127.0.0.1", 0))
        address = f"127.0.0.1:{reservation.getsockname()[1]}"
        topology.write_text(f"bench {address}\n", encoding="ascii")
        process = await spawn([args.node, "rebalance", catalog, topology], log)
        try:
            if await process.wait() != 0:
                raise RuntimeError(f"could not initialize the node catalog; see {log}")
        finally:
            await stop(process)
    return address, catalog


def wss_options(output):
    cert, key = output / "wss.pem", output / "wss-key.pem"
    command = [
        "openssl", "req", "-x509", "-newkey", "ec", "-pkeyopt", "ec_paramgen_curve:P-256",
        "-nodes", "-days", "1", "-subj", f"/CN={TLS_NAME}", "-addext", f"subjectAltName=DNS:{TLS_NAME}",
        "-addext", "basicConstraints=critical,CA:FALSE", "-addext", "extendedKeyUsage=serverAuth",
        "-keyout", key, "-out", cert,
    ]
    subprocess.run(command, stdin=subprocess.DEVNULL, check=True, timeout=15)
    key.chmod(0o600)
    (output / "wss.der").write_bytes(ssl.PEM_cert_to_DER_cert(cert.read_text(encoding="ascii")))
    return ["--wss-bind", "127.0.0.1:0", "--wss-origin", ORIGIN, "--wss-cert", cert, "--wss-key", key]


def wss_address(line):
    fields = [field[4:] for field in line.split() if field.startswith("wss=")]
    if len(fields) != 1:
        raise ValueError("expected WSS listener in node startup report")
    listeners = fields[0].split(",")
    for listener in listeners:
        host, _, port = listener.partition(":")
        if host != "127.0.0.1" or not port.isdecimal() or not 0 < int(port) <= 65535:
            raise ValueError("expected a private IPv4 loopback WSS listener")
    return listeners[0]


async def wait_for_worker(log, children, rooms, members, run_id, transport):
    line = await wait_for_line(log, b"ready ", children)
    ready = dict(field.split("=", 1) for field in line.split()[1:])
    for key, value in (("rooms", rooms), ("members_per_room", members),
                       ("connected", rooms * members), ("run_id", run_id)):
        if ready.get(key) != str(value):
            raise RuntimeError(f"unexpected {key} in readiness report; see {log}")
    planned = {"quic": 0, "wss": rooms * members, "mixed": rooms * members // 2}[transport]
    if ready.get("transport", "quic") != transport or ready.get("wss_connected", "0") != str(planned):
        raise RuntimeError(f"unexpected transport in readiness report; see {log}")
    print(f"{log.stem} {line}", flush=True)


async def wait_for_results(node, workers):
    server, node_log = node
    node_exit = asyncio.create_task(server.wait())
    pending = {asyncio.create_task(process.wait()): (index, log)
               for index, (process, log) in enumerate(workers)}
    statuses = [None] * len(workers)
    try:
        while pending:
            completed, _ = await asyncio.wait((node_exit, *pending), return_when=asyncio.FIRST_COMPLETED)
            if node_exit in completed:
                raise RuntimeError(f"node exited during measurement with code {node_exit.result()}. See {node_log}")
            for task in completed:
                index, log = pending.pop(task)
                status = task.result()
                # A slow worker can write a complete CSV. The pooled samples decide P99.
                if status and not (status == 1 and log.read_text(encoding="utf-8", errors="replace")
                                   .rstrip().endswith('Error: "measured P99 is at least 50 ms"')):
                    raise RuntimeError(f"generator exited with code {status}. See {log}")
                statuses[index] = status
    finally:
        tasks = (node_exit, *pending)
        for task in tasks:
            task.cancel()
        await asyncio.gather(*tasks, return_exceptions=True)
    return statuses


async def run_workers(args, plan, address, certificate, token, node, worker_cpus, workers, web):
    output = args.output
    run_id = secrets.randbits(64)
    reports = []
    admitting = []
    parallel_workers = plan["parallel_workers"]
    transport = (["--transport", args.transport, "--wss-address", web, "--wss-cert-der", output / "wss.der"]
                 if web else [])
    worker_buffer = (
        ["--udp-recv-buffer", str(args.worker_udp_recv_buffer)]
        if args.worker_udp_recv_buffer is not None else []
    )
    for index, (allocation, cpus) in enumerate(zip(plan["workers"], worker_cpus, strict=True), start=1):
        log = output / f"worker-{index}.log"
        samples = output / f"worker-{index}.csv"
        rooms, members = allocation["rooms"], allocation["members"]
        sources = [item for slot in range(1, args.sources + 1)
                   for item in ("--source-ip", f"127.0.{index}.{slot}")]
        process = await spawn([
            *taskset(cpus), args.worker, "capacity",
            address, TLS_NAME, certificate, token, str(rooms), str(members),
            "--first-room", str(allocation["first_room"]), "--total-rooms", str(plan["rooms"]),
            "--parallel-joins", str(args.parallel_joins), "--parallel-rooms", str(args.parallel_rooms),
            "--rounds", str(args.rounds), "--round-ms", str(args.round_ms),
            "--wait-for-start", str(run_id), "--samples", samples, *worker_buffer, *sources, *transport,
        ], log, stdin=asyncio.subprocess.PIPE)
        workers.append((process, log))
        reports.append(samples)
        log.with_suffix(".pid").write_text(str(process.pid), encoding="ascii")
        admitting.append((log, rooms, members))
        if len(admitting) == parallel_workers or index == len(plan["workers"]):
            children = [node, *workers]
            for ready_log, ready_rooms, ready_members in admitting:
                await wait_for_worker(ready_log, children, ready_rooms, ready_members, run_id, args.transport)
            admitting.clear()

    require_live([node, *workers])
    now = time.time_ns()
    start = now // 1_000_000_000 + START_LEAD_SECONDS
    start_monotonic = time.monotonic_ns() + start * 1_000_000_000 - now
    release = dict(run_id=run_id, start_at=start, start_monotonic_ns=start_monotonic,
                   connected=plan["connections"], transport=plan["transport"],
                   wss_connected=plan["wss_connections"], quic_connected=plan["quic_connections"])
    (output / "release.json").write_text(json.dumps(release, indent=2) + "\n", encoding="utf-8")
    print(f"release run_id={run_id} start_at={start} start_monotonic_ns={start_monotonic} "
          f"connected={plan['connections']}", flush=True)
    start_signal = f"{start}\n".encode("ascii")
    for process, _ in workers:
        process.stdin.write(start_signal)
    for process, _ in workers:
        await process.stdin.drain()
        process.stdin.close()

    statuses = await wait_for_results(node, workers)
    print(f"worker_statuses={statuses}", flush=True)
    require_live([node])
    return reports, start, run_id


async def run(args, plan, node_cpus, worker_cpus):
    loop = asyncio.get_running_loop()
    loop.add_signal_handler(signal.SIGTERM, asyncio.current_task().cancel)
    output = args.output
    output.mkdir(mode=0o700, parents=True)
    (output / "plan.json").write_text(json.dumps(plan, indent=2) + "\n", encoding="utf-8")
    token = output / "join.token"
    with os.fdopen(os.open(token, os.O_WRONLY | os.O_CREAT | os.O_EXCL, 0o600), "wb") as secret:
        secret.write(secrets.token_bytes(32))
    certificate = output / "node.der"
    web_options = wss_options(output) if args.transport != "quic" else []
    workers = []
    node = None
    try:
        async with asyncio.timeout(args.timeout):
            address, catalog = await init_node(args, output)
            node_log = output / "node.log"
            process = await spawn([
                *taskset(node_cpus), args.node, "serve-node", address, catalog, "bench", TLS_NAME, certificate,
                "--join-token-file", token, "--udp-recv-buffer", str(args.udp_recv_buffer),
                "--udp-recv-sockets", str(args.udp_recv_sockets), *web_options,
            ], node_log)
            node = (process, node_log)
            node_log.with_suffix(".pid").write_text(str(process.pid), encoding="ascii")
            line = await wait_for_line(node_log, b"listening=", [node])
            if line.split()[0] != f"listening={address}":
                raise RuntimeError(f"node bound an unexpected address; see {node_log}")
            if f"udp_recv_sockets={args.udp_recv_sockets}" not in line.split():
                raise RuntimeError(f"node reported an unexpected receive socket count; see {node_log}")
            web = wss_address(line) if web_options else None
            print(line, flush=True)
            reports, start, run_id = await run_workers(
                args, plan, address, certificate, token, node, worker_cpus, workers, web,
            )
    finally:
        await asyncio.gather(*(stop(process) for process, _ in workers))
        if node is not None:
            await stop(node[0])
            print(f"node_status={node[0].returncode}", flush=True)
    if node[0].returncode != 0:
        raise RuntimeError(f"node exited unsuccessfully; see {node[1]}")

    membership = {
        room: worker["members"]
        for worker in plan["workers"]
        for room in range(worker["first_room"], worker["first_room"] + worker["rooms"])
    }
    summary = StringIO()
    with redirect_stdout(summary):
        passed = measure(reports, 0, plan["rooms"], min(membership.values()), args.rounds, start,
                         total_rooms=plan["rooms"], round_ms=args.round_ms, run_id=run_id,
                         expected_members=membership, transport=args.transport,
                         expected_wss=(web, hashlib.sha256((output / "wss.der").read_bytes()).hexdigest())
                         if web else None)
    report = summary.getvalue()
    (output / "report.txt").write_text(report, encoding="utf-8")
    print(report, end="")
    return 0 if passed else 1


def positive(value):
    number = int(value)
    if number < 1:
        raise argparse.ArgumentTypeError("expected a positive integer")
    return number


def room_group(value):
    try:
        rooms, members, workers = (positive(part) for part in value.split(":"))
    except (ValueError, argparse.ArgumentTypeError):
        raise argparse.ArgumentTypeError("expected ROOMS:MEMBERS:WORKERS with positive integers") from None
    return rooms, members, workers


def cpu_counts(value):
    try:
        return [positive(part) for part in value.split(",")]
    except (ValueError, argparse.ArgumentTypeError):
        raise argparse.ArgumentTypeError("expected comma-separated positive CPU counts") from None


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--node", type=Path, default=ROOT / "target/release/lmp")
    parser.add_argument("--worker", type=Path, default=ROOT / "target/release/lmp-conformance")
    parser.add_argument("--output", type=Path, help="new directory for the catalog, logs and samples")
    occupancy = parser.add_mutually_exclusive_group(required=True)
    occupancy.add_argument("--rooms", type=positive)
    occupancy.add_argument("--room-group", action="append", type=room_group, metavar="ROOMS:MEMBERS:WORKERS",
                           help="repeat to assign different room sizes across workers")
    parser.add_argument("--members", type=positive, help="members per room with --rooms (default: 200)")
    parser.add_argument("--workers", type=positive, help="worker count with --rooms (default: 1)")
    parser.add_argument("--transport", choices=("quic", "wss", "mixed"), default="quic",
                        help="mixed uses half QUIC and half WSS in every room")
    parser.add_argument("--max-connections", type=positive, help="optional lower cap, live runs max 100000")
    parser.add_argument("--rounds", type=positive, default=3)
    parser.add_argument("--round-ms", type=positive, default=10_000)
    parser.add_argument("--parallel-joins", type=positive, default=1)
    parser.add_argument("--parallel-rooms", type=positive, default=8)
    parser.add_argument("--sources", type=positive, default=64, help="loopback source addresses per worker")
    parser.add_argument("--udp-recv-buffer", type=positive, default=4_194_304)
    parser.add_argument("--udp-recv-sockets", type=positive, default=1)
    parser.add_argument("--worker-udp-recv-buffer", type=positive, help="requested UDP buffer bytes per worker source socket")
    parser.add_argument("--node-cpus", type=positive, help="reserve this many eligible CPUs for the node")
    parser.add_argument("--worker-cpu-counts", type=cpu_counts, metavar="N,N,...",
                        help="assign consecutive eligible CPUs to each worker in plan order")
    parser.add_argument("--timeout", type=positive, default=600, help="run deadline in seconds")
    admission = parser.add_mutually_exclusive_group()
    admission.add_argument("--stagger", action="store_true", help="wait for each worker before starting the next")
    admission.add_argument("--parallel-workers", type=positive,
                           help="admit up to this many workers at a time before starting the next group")
    parser.add_argument("--dry-run", action="store_true", help="print the plan without starting processes")
    args = parser.parse_args()
    if args.room_group and (args.members is not None or args.workers is not None):
        parser.error("--members and --workers apply to --rooms; specify both in each --room-group")
    if args.sources > 254:
        parser.error("worker and source counts must fit the loopback address plan")
    try:
        plan = plan_run(args)
    except ValueError as error:
        parser.error(str(error))
    if max(plan["rooms"], args.rounds, args.round_ms) > MAX_U32:
        parser.error("rooms, rounds and the round interval must fit unsigned 32-bit counters")
    if args.udp_recv_sockets > 255 or max(args.udp_recv_buffer, args.worker_udp_recv_buffer or 0) >= 1 << 31:
        parser.error("UDP receive socket count or buffer size is out of range")
    if args.max_connections is not None and plan["connections"] > args.max_connections:
        parser.error(f"{plan['connections']} connections exceeds the connection limit of {args.max_connections}")
    if not args.dry_run and plan["connections"] > MAX_CONNECTIONS:
        parser.error(f"{plan['connections']} connections exceeds the connection limit of {MAX_CONNECTIONS}")
    worker_count = len(plan["workers"])
    parallel_workers = 1 if args.stagger else args.parallel_workers or worker_count
    plan["parallel_workers"] = min(parallel_workers, worker_count)
    counts = args.worker_cpu_counts
    if counts is not None:
        if args.node_cpus is None:
            parser.error("--worker-cpu-counts requires --node-cpus")
        if len(counts) != worker_count:
            parser.error("--worker-cpu-counts needs one count per worker")
        plan["cpu_counts"] = {"node": args.node_cpus, "workers": counts}
    if args.dry_run:
        print(json.dumps(plan, indent=2))
        return 0
    if sys.version_info < (3, 11):
        parser.error("live capacity runs require Python 3.11 or later")
    if args.output is None:
        parser.error("--output is required for a live run")
    args.output, args.node, args.worker = (path.resolve() for path in (args.output, args.node, args.worker))
    for binary in (args.node, args.worker):
        if not binary.is_file() or not os.access(binary, os.X_OK):
            parser.error(f"executable is unavailable: {binary}")
    node_cpus, worker_cpus = [], [()] * worker_count
    if args.node_cpus is not None:
        try:
            node_cpus, worker_cpus = assign_cpus(sorted(os.sched_getaffinity(0)), args.node_cpus, worker_count, counts)
        except ValueError as error:
            parser.error(str(error))
        if counts is not None:
            plan["cpu_affinity"] = {"node": node_cpus, "workers": worker_cpus}
    try:
        check_socket_limit(plan)
    except ValueError as error:
        parser.error(str(error))
    try:
        return asyncio.run(run(args, plan, node_cpus, worker_cpus))
    except asyncio.CancelledError:
        print("capacity run terminated", file=sys.stderr)
        return 143
    except KeyboardInterrupt:
        return 130
    except TimeoutError:
        print(f"capacity run timed out after {args.timeout} seconds", file=sys.stderr)
    except (OSError, RuntimeError, ValueError, subprocess.SubprocessError) as error:
        print(f"capacity run failed: {error}", file=sys.stderr)
    return 1


if __name__ == "__main__":
    raise SystemExit(main())
