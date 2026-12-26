# Single-node QUIC, WSS and mixed capacity

[Results at 100,000 connections](#latency-and-receipts) · [Resources](#resource-samples) · [Restart](#planned-restart) · [Reproduction](#reproduction)

At 100,000 connections, the pooled control latency P99 was **23.363 ms
for QUIC, 4.468 ms for mixed rooms and 2.749 ms for WSS**. Each
30-minute run completed all 900,000 intents and 180,000,000 expected
member receipts. The pooled P99 stayed below 50 ms in all three runs.
Individual rooms and minutes sometimes exceeded that threshold. For
example, 53 of the 500 QUIC rooms had a P99 of at least 50 ms.

## What was measured

One Rocky Linux 9.8 host (Linux 5.14.0-687.26.1.el9_8, AMD EPYC 9965,
384 logical CPUs, 628.7 GiB RAM) ran the leased room node and all load
generators over IPv4 loopback. The machine also ran other development jobs.
Each room contained 200 simulated clients. QUIC used the native binding.
WSS used TLS WebSockets with `lmp.v0` and the same room driver protocol as
mobile clients. Mixed rooms contained 100 clients of each type, with a
WSS host in even-numbered rooms and a QUIC host in odd-numbered rooms.
For these runs the generator reported the assigned transport split.
Worker logs and CSVs agree with the plan. These counts were not an
independent socket census. The updated generator also checks the actual
connected peer types and the host transport before reporting readiness.
The test excludes WAN latency, audio transfers, decoding, physical device
timing and mobile power limits.

The host alternated play and pause once a second per room. The coordinator
spread room commands across each second. One observation runs from the
scheduled issue time through acceptance of the matching timeline by the
**last** member. This includes delays in scheduling the generator itself.
A duplicate, missing or conflicting observation fails the run. At 500 rooms
the rate is 500 intents and 100,000 member receipts per second. Each
30-minute P99 pools 900,000 room observations. It does not bound every
one-second window or every room's P99.

## Latency and receipts

All starts below are UTC on 2026-12-26. Setup includes launch, filling
the node and waiting for the common start. The number in each run ID is
the connection count. Rounds are one second each. The ≥50 ms column
counts room observations at or above the cutoff. All workers reported zero admission retries.

| Run | Start UTC | Setup s | Rounds | Receipts | P50 ms | P95 ms | P99 ms | Max ms | ≥50 ms | P99 < 50 ms |
| --- | ---: | ---: | ---: | ---: | ---: | ---: | ---: | ---: | ---: | ---: |
| quic-1000-a | 18:56:09 | 4.5 | 20 | 20,000 | 1.774 | 3.576 | 5.702 | 6.093 | 0 | pass |
| mixed-1000-a | 18:56:43 | 4.1 | 20 | 20,000 | 1.808 | 3.437 | 4.397 | 5.249 | 0 | pass |
| wss-1000-a | 18:57:17 | 4.0 | 20 | 20,000 | 1.528 | 3.062 | 4.734 | 5.364 | 0 | pass |
| quic-10000-a | 18:57:53 | 8.1 | 20 | 200,000 | 1.361 | 2.452 | 61.480 | 113.999 | 12 | **miss** |
| quic-10000-b | 19:00:50 | 7.9 | 30 | 300,000 | 1.611 | 2.550 | 3.246 | 124.035 | 6 | pass |
| mixed-10000-b | 19:01:38 | 7.8 | 30 | 300,000 | 1.411 | 2.534 | 49.030 | 103.951 | 15 | pass |
| wss-10000-b | 19:02:25 | 6.8 | 30 | 300,000 | 1.702 | 2.722 | 3.222 | 50.855 | 1 | pass |
| quic-50000-b | 19:03:28 | 25.0 | 30 | 1,500,000 | 1.738 | 2.650 | 43.402 | 122.704 | 71 | pass |
| mixed-50000-b | 19:04:35 | 22.7 | 30 | 1,500,000 | 1.717 | 2.650 | 83.548 | 133.163 | 136 | **miss** |
| mixed-50000-c | 19:06:40 | 23.8 | 60 | 3,000,000 | 1.602 | 2.503 | 2.846 | 71.645 | 2 | pass |
| wss-50000-c | 19:08:15 | 20.6 | 60 | 3,000,000 | 1.819 | 2.713 | 66.920 | 146.075 | 189 | **miss** |
| wss-50000-d | 19:10:55 | 21.3 | 120 | 6,000,000 | 1.708 | 2.500 | 24.457 | 132.405 | 246 | pass |
| quic-100000-d | 19:14:01 | 53.5 | 1,800 | 180,000,000 | 2.173 | 3.821 | 23.363 | 450.397 | 7,336 | pass |
| mixed-100000-d | 19:45:08 | 44.6 | 1,800 | 180,000,000 | 1.853 | 2.851 | 4.468 | 204.836 | 2,591 | pass |
| wss-100000-d | 20:16:18 | 35.7 | 1,800 | 180,000,000 | 1.613 | 2.447 | 2.749 | 126.673 | 869 | pass |

The first QUIC 10k, mixed 50k and WSS 50k runs each missed the latency
threshold. The coordinator stopped before increasing the load. Later
runs used longer windows, with more generator cores for series C and D.
These were separate measurements. Changing more than one variable and
sharing the host with other activity prevents isolating a single cause.

### How much variation was hidden by pooling?

For each 100k run, the same samples were regrouped by room (1,800 intents
each) and by non-overlapping one-minute intervals from the common start
(30,000 intents each). All P99s use the nearest rank. A miss means P99
at or above 50 ms. The last columns count seconds containing at least
one observation of 50 ms or more, then the largest number of affected
rooms in any single second.

| Run | Room misses / 500 | Worst room P99 ms | Minute misses / 30 | Worst minute P99 ms | Affected seconds / 1,800 | Peak affected rooms / 500 |
|---|---:|---:|---:|---:|---:|---:|
| quic-100000-d | 53 | 81.668 | 10 | 110.018 | 184 | 311 |
| mixed-100000-d | 0 | 12.570 | 2 | 77.137 | 104 | 119 |
| wss-100000-d | 0 | 3.574 | 2 | 65.576 | 24 | 116 |

The pooled target can pass while individual rooms and minutes miss.
These counts describe scheduled room control messages. They cannot
estimate skew between two physical audio outputs.

## Resource samples

N is the node and G is the sum across generators. CPU values are mean
process CPU seconds per wall second, in core equivalents. RSS is a
one-second sample of resident bytes. Peak sum is the largest simultaneous
combined reading. It can count shared pages twice and excludes kernel
socket buffers. Values cover the first through last samples within the
coordinated window. They exclude setup, shutdown, and any activity
after the last sample in the window. All runs used an earlier sampler
without interval metadata. Its first and last samples were each less
than one second from the boundaries. The largest observed gap between
consecutive samples during a 100k window was 1.020 s.

| Run | Sampled s | Cores N / G | Peak RSS MiB N / G | Peak sum MiB | UDP drops N / G | Peak UDP RX B | TCP retransmits¹ |
| --- | ---: | ---: | ---: | ---: | ---: | ---: | ---: |
| quic-1000-a | 19.0 | 0.04 / 0.05 | 12.0 / 158.6 | 170.6 | 0 / 0 | 0 | 0 |
| mixed-1000-a | 19.0 | 0.04 / 0.04 | 9.0 / 123.0 | 132.0 | 0 / 0 | 0 | 0 |
| wss-1000-a | 18.0 | 0.03 / 0.02 | 9.0 / 24.0 | 33.0 | 0 / 0 | 0 | 0 |
| quic-10000-a | 19.0 | 0.40 / 0.40 | 387.0 / 690.6 | 1077.6 | 0 / 0 | 7,680 | 2 |
| quic-10000-b | 29.1 | 0.41 / 0.41 | 384.0 / 686.6 | 1070.6 | 0 / 0 | 3,072 | 58 |
| mixed-10000-b | 29.1 | 0.34 / 0.32 | 288.0 / 534.9 | 822.9 | 0 / 0 | 768 | 54 |
| wss-10000-b | 29.0 | 0.26 / 0.21 | 198.0 / 318.0 | 516.0 | 0 / 0 | 0 | 33 |
| quic-50000-b | 29.1 | 2.19 / 1.99 | 1966.9 / 3029.7 | 4996.6 | 0 / 0 | 6,144 | 98 |
| mixed-50000-b | 29.1 | 1.75 / 1.51 | 1476.3 / 2394.0 | 3870.3 | 0 / 0 | 8,448 | 47 |
| mixed-50000-c | 59.1 | 1.75 / 2.05 | 1479.4 / 2462.8 | 3942.2 | 0 / 0 | 2,304 | 45 |
| wss-50000-c | 59.1 | 1.25 / 1.29 | 984.0 / 1656.0 | 2640.0 | 0 / 0 | 0 | 6 |
| wss-50000-d | 118.2 | 1.23 / 1.34 | 984.0 / 1641.0 | 2625.0 | 0 / 0 | 0 | 89 |
| quic-100000-d | 1798.7 | 4.42 / 5.59 | 3946.4 / 6146.5 | 10092.9 | 450,062 / 37 | 400,896 | 1,598 |
| mixed-100000-d | 1799.4 | 3.52 / 4.38 | 2962.5 / 4981.0 | 7943.4 | 153,942 / 0 | 327,168 | 382 |
| wss-100000-d | 1799.6 | 2.48 / 2.95 | 1977.0 / 3333.0 | 5310.0 | 0 / 0 | 0 | 1 |

¹ TCP counters cover the host network namespace, including unrelated traffic.
Across all runs, the only increments in the listen-drop, overflow, backlog-drop
and TCP receive-queue drop counters were wss-50000-c (TCPRcvQDrop +5).
The UDP counts are deltas on loopback sockets selected by node
address and port or the generator address range in `/proc/net/udp`.
They have weaker attribution than the current sampler's process socket
matching. The new sampler was exercised with eight clients per mode.
Its overhead at 100,000 connections remains unmeasured. RX is the largest sampled node receive queue on one socket.
Sampling can miss short peaks. The effective reported node receive buffer
was 425,984 bytes per UDP socket. Transport drops and application receipts
measure different layers. Successful receipt checks can coexist with
packet loss and long latency outliers.

## Planned restart

A separate Linux drill sent SIGINT to a temporary CLI node with four
rooms and 12 original members. Each room had a WSS host, a WSS guest
and a native QUIC member. Two rooms were playing and two were paused.
The replacement used the same persisted state and a new admission token.
The WSS members switched between two listener ports on reconnect.
Returning members used their resume proofs.
New joins with the old token failed. All four rooms retained their hosts,
members, ordered two-entry queues and timeline anchors. The WSS clients
sent no extra playback commands or suggestions. The checks counted their
outbound frames and compared all three final snapshots in each room.
They did not count duplicate inbound frames or native QUIC sends.

Paused positions were exact. The largest observed error on a playing
timeline was 2 ms in these eight trials. The automated restart test
requires exact paused positions and allows up to 250 ms while playing.

| Trial | Process exit ms | Listening ms | All verified ms |
| --- | ---: | ---: | ---: |
| 1 | 195 | 202 | 1,382 |
| 2 | 195 | 202 | 1,353 |
| 3 | 301 | 308 | 1,284 |
| 4 | 203 | 211 | 1,402 |
| 5, with listener isolation | 195 | 203 | 1,320 |
| 6, CI script | 194 | 200 | 1,372 |
| 7, `a7e8fa7` | 208 | 217 | 1,373 |
| 8, measured send deltas | 394 | 400 | 1,363 |

The first seven trials checked total WSS send counts against the
scripted sequence. Trial 8 recorded counters immediately before shutdown
and verified their deltas after recovery. All four deltas were zero.

Intervals start at SIGINT and include the recovery assertions in the final
column. This drill covers graceful restart at 12 connections only. It
does not establish recovery time at 100,000 connections or crash failover
to a different owner.

## Reproduction

The measured release binaries came from a working snapshot. Comparison
with `6fae207` confirmed the same CLI, node and generator sources, including
the capacity coordinator. The build used the earlier `0.1.3` package
version in the manifests and lockfile. Substituting only that version
for `lmp-core` in `Cargo.toml`, `crates/lmp-core/Cargo.toml` and the
`lmp-core` entry of `Cargo.lock` matches all three archived file hashes.
Documentation and FFI test files also differed. The capacity builds predate
WSS listener backoff (`5457a8c`) and the additional per-room admission
policy (`762b631`). The hashes below identify the load test binaries.

```text
716e4cbac31b9069056c1a662edcd2773ae4e376f76b187d497f5545d5b28577  lmp
f021c46e122fa91f18d481ac152f2f55a318f8cce945b9ac3a6f9ea18b21ed51  lmp-conformance
```

Series A and B used CPUs 208–223 for the node, with four generators
assigned round-robin to CPUs 224–239 in sets of four. C and D used
240–255 for the node and used eight generators on 256–287. Each used
64 source addresses per generator, two generators admitting at once and
eight rooms filling in parallel per generator. The WSS 100k coordinator
and its children used a process-local 131,072 file descriptor limit.

Use [the capacity harness](../crates/lmp-conformance/README.md#measure-capacity-on-one-node)
and a private output directory on the current branch to repeat the workload.
Start at 5 rooms, then 50, 250 and 500.
Check the full report at each level. Run one mode at a time. For the
series D configuration, supply a fresh output name, the room count,
the rounds and `quic`, `mixed` or `wss` as shell variables.

Check `ulimit -Sn` and `ulimit -Hn` first. The coordinator checks a lower
bound on socket descriptors before starting a live WSS or mixed run.
Leave extra descriptors for storage, pipes and the runtime. For the
100,000-client runs, allow at least 65,536 for mixed or 131,072 for WSS.
The Bash subshell below raises a low soft limit for the test only.
If the inherited hard limit is too low, use an appropriately provisioned
test host or reduce the load.

```bash
(
set -eu
umask 077
cargo build --release --locked -p lmp-cli -p lmp-conformance
workers=8
cpus=240-287
if [[ $rooms == 5 ]]; then workers=4; cpus=208-239; fi
if [[ $rooms == 500 && $mode != quic ]]; then
  limit=65536
  if [[ $mode == wss ]]; then limit=131072; fi
  soft=$(ulimit -Sn)
  if [[ $soft != unlimited && $soft -lt $limit ]]; then ulimit -Sn "$limit"; fi
fi
taskset -c "$cpus" python3.11 -B crates/lmp-conformance/capacity_metrics.py collect "$output" -- \
  --rooms "$rooms" --members 200 --max-connections 100000 --transport "$mode" \
  --workers "$workers" --node-cpus 16 --rounds "$rounds" --round-ms 1000 \
  --parallel-workers 2 --sources 64 --parallel-joins 1 --parallel-rooms 8 \
  --udp-recv-sockets 8 --timeout "$((rounds + 520))"
python3.11 -B crates/lmp-conformance/capacity_metrics.py summary "$output"
)
```

For the smaller runs we set `--max-connections` to `rooms * 200`.
For five rooms use four generators, as in series A. Adjust CPU numbers
to the local machine. The repository's current collector uses socket
ownership checks. Preserve the original worker CSVs, metrics, plans,
release times and reports privately. Exclude membership secrets, key
files and catalogs from any exported evidence.

To run the independent [restart drill](../crates/lmp-server/README.md#rehearse-a-planned-restart),
build the CLI first.

```sh
cargo build --locked -p lmp-cli
LMP_RECOVERY_CLI="$PWD/target/debug/lmp" cargo test --locked -p lmp-ffi \
  --test web_interop recovery::sigint_restart -- --ignored --exact --nocapture
```
