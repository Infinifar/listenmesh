# lmp-conformance

## Validate a codec

The [wire vectors](vectors/v0.hex) contain a case name and hex envelope per line.
A name starts with `client.` for client-to-server or `server.` for server-to-client.
The bytes are the canonical envelope before transport framing. The companion
[descriptions](vectors/v0.json) give the decoded value for each accepted case and
the required error for each rejected case. Use all three checks for a codec.

1. Encode every value in `accepted` and compare the complete byte sequence.
2. Decode its bytes and compare the complete envelope, including version, epoch
   and revision.
3. Decode the `rejected` cases and check that each fails for its named reason.

The [wire layout](vectors/v0.schema.json) lists struct fields and enum variants in
wire order. It also records a digest of the reference codec's validation rules
for CI. Enum indices start at zero. JSON uses a string for a unit variant and
a one-entry object for a variant with a payload. Byte arrays use lists of
numbers. `null` represents an absent optional value. Integers above
`2^53 − 1` use base-10 strings to preserve their exact value in JSON, including
`u64::MAX`. Refer to the [canonical encoding](../../docs/protocol.md#52-canonical-encoding)
for the binary representation and validation rules.

The standalone Python codec runs using only the standard library and these
repository files. Run the example from the workspace root.

```sh
python3 -B crates/lmp-conformance/validate.py
cargo test --locked -p lmp-conformance --test wire
```

The browser codec uses the shared vectors for its outgoing frames and incoming
server frames. The browser test also covers the capability offer for each
transport and the padded clock probe datagram.

```sh
node --test tools/test_web_protocol.mjs
```

For an intentional wire change, add or update the cases in `tests/wire.rs`,
regenerate the hex, JSON descriptions and layout, and update the protocol spec.
The CI guard compares the generated layout, reference validation digest and
existing cases to the base revision. It permits coverage additions that
preserve those contracts.

```sh
LMP_BLESS=1 cargo test --locked -p lmp-conformance --test wire
```

## Run the interoperability scenarios

On a Unix host, build the reference processes and runner from the workspace root.

```sh
cargo build --locked -p lmp-cli -p lmp-conformance
target/debug/lmp-conformance target/debug/lmp target/debug/lmp
```

The runner starts real processes and exchanges QUIC frames over loopback. It
checks a late join and a group seek held until the last peer is ready. A second
room isolates election of a buffered deputy after 30 seconds of host silence,
rejection of an intent from the previous epoch, and a planned restart with
code 1012. The rejoined client follows a new seek after restart. The runner
uses temporary room storage and exercises the client's playhead without an
audio device.

Supply a candidate server or client executable in the corresponding position.
An implementation can provide an executable adapter for the following process
interface. Flush each stdout line as it becomes available. Prefer `exec` in a
wrapper so the program receives the runner's signals directly. The room, TLS
name, paths and address are supplied by the runner.

```text
server serve BIND ROOM TLS_NAME CERT_DER --join-token-file TOKEN --state-dir STATE
client join ADDRESS ROOM TLS_NAME CERT_DER --join-token-file TOKEN
```

- The server binds the requested UDP address, writes its DER certificate at the
  given path and prints `listening=ADDRESS`. On `SIGTERM` it drains the room and
  exits successfully. The second invocation receives the original address and
  storage path. Enable authenticated membership, `x.lmp.resync` and acceptance
  of the test peers' queue suggestions.
- The listening client prints `joined=ROOM members=2 host=false` on admission,
  `position_ms=POSITION members=COUNT track="TRACK" host=false` while tracking the
  room, `seek_ready_target_ms=90500 ready=true` when it reports readiness for
  the scripted seek, and `reconnected=ROOM members=COUNT` after recovering its
  connection. It remains in the room during the scenario.

Keep the reference implementation in the other position for one-sided
interoperability checks. The runner also connects two controlled peers so it can
verify the server's wire output and the client membership seen by the room.

## Measure capacity on one node

For a Linux loopback run, build both release binaries and run the coordinator
with Python 3.11 or later. On Rocky Linux hosts whose `python3` points to
Python 3.9, invoke `python3.11` explicitly.

```sh
cargo build --release --locked -p lmp-cli -p lmp-conformance
work=$(mktemp -d)
python3 -B crates/lmp-conformance/capacity_local.py --output "$work/run" \
  --rooms 32 --members 200 --workers 2 --max-connections 6400 --sources 32
```

The coordinator starts a private node and checks every generator's reported
membership before releasing a common start. It writes per-process logs and CSVs,
the plan and release timestamp, and `report.txt` once it verifies all samples.
A node exit or generator failure during measurement stops the remaining test
processes and reports the failing process's exit code and log. A generator that
finishes with a local P99 over the limit still contributes its complete CSV to
the pooled calculation.

The coordinator caps live runs at **100,000 clients across all workers and
room groups**. Use `--max-connections` for a smaller limit. Larger plans are
available only with `--dry-run`. Each worker also enforces a 100,000-client
ceiling independently. When starting workers manually, check the combined
count before launching them.

Use `--transport quic` (default), `--transport wss` for all WebSockets, or
`--transport mixed` to put equal numbers of QUIC and WSS clients **in each
room**. Mixed rooms require even membership, including each `--room-group`.
Even-numbered rooms use a WSS host and odd-numbered rooms use a QUIC host.
Latency measures delivery and acceptance of the shared timeline through
the last member. There is no audio decoding or physical playback in this test.

```sh
python3.11 -B crates/lmp-conformance/capacity_local.py --output "$work/mixed" \
  --transport mixed --rooms 2 --members 4 --workers 1 --sources 4 \
  --max-connections 8 --rounds 3 --round-ms 1000
```

The WSS modes require OpenSSL with `req -addext` support. The coordinator
creates a one-day test certificate and discovers the node's ephemeral TCP
port from `wss=` in the startup line. Workers verify TLS using `wss.der`
and `capacity.listenmesh.test` on the same IPv4 loopback host as QUIC.
The allowed origin is `https://player.example`. The coordinator supplies
the same random 32-byte admission secret to both transports. Keep the output
directory private and exclude the catalog, `join.token` and `wss-key.pem`
from published results.

A manually started WSS worker needs `--transport wss` or `--transport mixed`,
`--wss-address 127.0.0.1:PORT` and `--wss-cert-der PATH` in addition to the
usual node address, TLS name, DER and token paths. All source IPs must be
loopback addresses. The coordinator distributes connections across `--sources`
addresses per worker to avoid TCP port exhaustion. Each WebSocket needs a
file descriptor at both ends. For live WSS and mixed runs on POSIX, the
coordinator compares the soft `RLIMIT_NOFILE` limit with the socket counts
on the node and busiest worker before creating the output directory.
Allow additional headroom for storage, pipes and runtime descriptors.
See the [100,000-connection example](../../docs/capacity-validation.md#reproduction)
for per-process sizing. Allow time for admission and orderly disconnects
with `--timeout`.

Generators count the actual WSS and QUIC peers in each room before
signaling readiness. A count mismatch or a mixed-room host on the wrong
transport fails the run. The ready line and CSV use observed WSS counts.

Use `--stagger` to fill generators one at a time, or `--parallel-workers N` to
admit them in groups of up to N. Each group reports full membership before
the next starts. All admitted clients stay connected until the common start.
The plan records `parallel_workers`, which defaults to the total worker count.

With `taskset`, use `--node-cpus` to assign the first eligible CPUs to the node.
By default the coordinator assigns the remaining CPUs in round-robin order.
Set `--worker-cpu-counts 4,4,4,4` to give four generators successive groups of
four eligible CPUs in plan order. The live plan records the assigned CPU IDs
when explicit counts are used. Use `--udp-recv-sockets` and `--udp-recv-buffer`
for the node's socket settings. Use `--worker-udp-recv-buffer BYTES` to request a
kernel receive buffer on each generator source socket. The default is the
operating system's socket buffer. Each configured worker logs the smallest
effective `udp_recv_buffer_bytes` across its sockets.

For mixed occupancy, repeat `--room-group ROOMS:MEMBERS:WORKERS`. The groups
use one global room schedule and share the connection limit. The coordinator
checks each room's exact planned membership and reports P99 by room size
alongside the pooled P99. The pooled P99 determines the exit status.

```sh
python3.11 -B crates/lmp-conformance/capacity_local.py --dry-run \
  --room-group 454:200:4 --room-group 108:3:1 --room-group 4438:2:2 \
  --max-connections 100000 --rounds 30 --round-ms 10000
```

Inspect a full M4 plan without starting any processes or opening sockets.

```sh
python3 -B crates/lmp-conformance/capacity_local.py --dry-run \
  --rooms 5000 --members 200 --workers 40 --rounds 30 --round-ms 10000
```

Use the manual commands below to start a node separately or to run generators
on multiple hosts. Initialize a private catalog with authenticated membership
and the default checkpoint policy.

```sh
work=$(mktemp -d)
printf 'bench 127.0.0.1:7443\n' > "$work/nodes.txt"
(umask 077 && head -c 32 /dev/urandom > "$work/join.token")
target/release/lmp rebalance "$work/catalog" "$work/nodes.txt"
target/release/lmp serve-node 127.0.0.1:7443 "$work/catalog" bench \
  capacity.listenmesh.test "$work/node.der" --join-token-file "$work/join.token" &
node_pid=$!
```

After `listening=` appears, run this example on Linux. Each source address is
an IPv4 loopback address, with the node's normal admission budgets in force.

```sh
target/release/lmp-conformance capacity 127.0.0.1:7443 capacity.listenmesh.test \
  "$work/node.der" "$work/join.token" 32 200 \
  --loopback-sources 32 --samples "$work/samples.csv"
python3 -B crates/lmp-conformance/capacity_report.py "$work/samples.csv" --rooms 32
kill -TERM "$node_pid"
wait "$node_pid"
```

Each client runs the reference session, including its adaptive clock probes.
After every room is full, each host issues alternating play and pause intents,
staggered across its generator's rooms. The defaults are three intents per room,
10 seconds apart. Each sample starts at the scheduled issue time and ends once
the slowest connected member, including the host, applies the identical timeline
anchor. Members stay connected through the measurement window and the following
client silence interval. Each room then closes together at its global room slot.
Disconnect slots are scheduled at least 20 ms apart, with the original intent
spacing used when it is longer. Allow at least 100 seconds for the disconnect
schedule with 5,000 rooms. The runner reports admission retries and fails if a
room cannot fill, a member stops before its slot, or an intent lacks a matching
observation.
The P99 uses the nearest rank over these per-intent samples, with a strict
50 ms threshold. The CSV records complete observations even when the measured
P99 exceeds the threshold.

Use `--parallel-rooms` to cap how many rooms each generator fills concurrently.
By default it starts filling every room, subject to `--parallel-joins`, which
limits individual connection attempts. Each room admits one member at a time.
Filled rooms stay connected while the other rooms join. The runner measures
intents once every room is full.

For overload comparisons, record the node's `--udp-recv-buffer` request and its
reported `udp_recv_buffer_bytes` value alongside the generator settings. On
Linux, `--udp-recv-sockets` controls how many receive queues feed the endpoint.
Record that count and sum drop counters across the node's sockets. A capacity
worker started directly accepts `--udp-recv-buffer BYTES` and logs the effective
size. Sample worker socket drops separately from node drops.

For loopback runs, record the node's and generators' CPU sets, host CPU
activity, and last-level cache domains. On Linux, `lscpu -e=CPU,NODE,CACHE`
shows the topology. Separate cache domains can reduce interference when
the node and generators share a machine.

The 100,000-connection test uses 500 full rooms and 30 one-second rounds.
Set `capacity_cpus` to 32 available CPUs on one NUMA node, with the lowest
16 on separate last-level cache domains from the rest. Record CPU activity
and UDP drops during the run alongside the pooled result.

```sh
work=$(mktemp -d)
taskset -c "$capacity_cpus" python3.11 -B crates/lmp-conformance/capacity_local.py \
  --output "$work/full-rate" --rooms 500 --members 200 --max-connections 100000 \
  --workers 4 --node-cpus 16 --rounds 30 --round-ms 1000 --stagger \
  --sources 64 --parallel-joins 1 --parallel-rooms 8 --udp-recv-sockets 8 --timeout 360
```

For distributed runs within the live limit, give each load generator a disjoint
range using `--first-room` and the positional room count. Pass the total count
with `--total-rooms` to every generator. Room numbers start at zero. Each
generator uses global room numbers to schedule intents evenly across a round. The
intent and disconnect slots are the same for any partition of the generators.
Use the planned membership, the same node address and certificate, and the
same `--start-at` Unix second from synchronized generator clocks. Allow enough
lead time to join all members. Distribute the generators across source IPs
and keep their combined `--parallel-joins` at or below the node's 128 pending
handshakes.
With `--start-at`, workers use the agreed start time as the room namespace.
A standalone run uses a fresh namespace and starts after its own joins complete.

For runs with uncertain admission time, use `--wait-for-start RUN_ID` with
`--total-rooms` on every worker. Choose the same fresh unsigned 64-bit run ID
for all workers and give each worker a controlled stdin. Once every worker
prints `ready` with its expected connection count, write the same future Unix
second followed by a newline to each stdin. Each worker checks that its members
remain connected while waiting. Use one certificate and the same scheduled
round settings throughout the run. The CSV includes the run ID, and the
verifier requires that ID to match across the supplied samples.

On routed networks, repeat `--source-ip IP` to bind the generator's QUIC endpoints
to distinct unicast addresses already configured on that host. Use IPv4 or IPv6
to match the node. IPv6 literals must work without an interface scope ID. For
example, `--source-ip 192.0.2.10 --source-ip 192.0.2.11` distributes connections
across those two local addresses. The node applies its admission budgets to the
source addresses it observes. If NAT maps several addresses to one, they share a
budget. Omit the option to use normal route selection with one endpoint. Use
`--loopback-sources` on its own for a local IPv4 loopback test.

```sh
python3 -B crates/lmp-conformance/capacity_report.py --start-at "$start" --rooms 500 --total-rooms 500 --round-ms 10000 \
  results/worker-*.csv
```

The verifier pools the raw latencies and checks the node, common schedule,
member counts and exact room/round coverage. `--total-rooms` requires the
distributed CSV fields and checks the scheduled issue time of each observation.
`--rooms` controls the range to verify and defaults to 5,000 starting from
zero. For a complete 500-room distributed run, pass both `--rooms 500` and
`--total-rooms 500` with that run's start time. The other defaults require at
least 200 members per room and three complete rounds. For historical CSVs,
use the room range and membership from that run.
Use `--round-ms` to require the planned interval and `--run-id` to require the
ID supplied to `--wait-for-start`. WSS samples also record transport, listener,
certificate SHA-256 and WSS membership per room. The verifier rejects
inconsistent transports, identities and room mixes. Supply `--transport`
to require a specific mode. Legacy CSVs are treated as QUIC.

### Optional Linux resource sampling

Run the coordinator through `capacity_metrics.py collect` with the new
output directory first. Pass the remaining `capacity_local.py` arguments
after `--`. The coordinator still validates and caps the load. The sampler
writes a sibling CSV and prints the JSON summary after the latency report.
Use `summary` to repeat the analysis without launching any processes.

```sh
python3.11 -B crates/lmp-conformance/capacity_metrics.py collect target/observed \
  --interval-ms 1000 -- --transport mixed --rooms 2 --members 4 \
  --rounds 3 --round-ms 10000 --max-connections 8
python3.11 -B crates/lmp-conformance/capacity_metrics.py summary target/observed --require-pass
```

Keep `target/observed.metrics.csv` next to the run directory. On valid
data, `summary` prints JSON even when pooled P99 misses its target. Add
`--require-pass` to exit 1 on a miss, as `collect` already does. Missing
participants, invalid reports or insufficient sampling fail either way.

Resource measurements cover the scheduled intent window of
`rounds × round_ms`. The sampler aims for one last observation just
before the deadline. CPU and counter deltas use the first and last
in-window samples. Late final responses still count toward P99 but
resource sampling excludes the subsequent liveness and disconnect period.
Check `last_sample_monotonic_ns`, `last_gap_s` and `sampled_fraction`.

Choose a sampling interval no longer than the window. New CSVs must cover
at least 90% of its duration and contain at least 90% of the scheduled
periodic samples, with a minimum of two. The first sample must arrive
within half an interval and the last within one interval of the end.
Gaps over 1.5 intervals fail. Older CSVs lack cadence metadata and retain
the two-sample minimum with `coverage_checked=false`. A run ID is still
checked when present. By itself it does not establish socket ownership.

Worker CPU and RSS sum all generators. Combined peak RSS uses simultaneous
samples. UDP drops cover participant socket inodes identified after
admission. The receive queue peak is the largest sampled value on one node
socket. Older address-filtered CSVs are labeled separately. `udp_receive`
compares socket counts with the plan. Each QUIC or mixed worker binds one
UDP socket per source, and WSS-only workers bind none. Effective receive
buffers are the minimum reported per node or worker, in worker order.
Worker effective values are null for system defaults or WSS-only runs.
TCP deltas cover the whole network namespace including unrelated traffic.
Unavailable TCP extension counters are null. Admission retries come from
each worker's readiness line before the latency interval.

Licensed under either of MIT or Apache-2.0 at your option.
