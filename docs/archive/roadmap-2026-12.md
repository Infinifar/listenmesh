> **Historical snapshot** of the [roadmap](../roadmap.md) at `06de35a`.
> The CI status, measurements and pending work below describe earlier builds.

# Roadmap

Milestones are tracked as GitHub
[milestones](https://github.com/Infinifar/listenmesh/milestones). Each has acceptance
criteria and a single **exit test** that decides whether it is done. Targets come from
[`protocol.md` §8](../protocol.md#8-precision-targets); no results are claimed until
measured.

The development branch has reached M4. Hosted Windows and macOS CI and the
wired analog checks remain open from earlier milestones.

```mermaid
flowchart LR
    M0["M0 Scaffolding and spec"] --> M1["M1 Two clients, one room"]
    M1 --> M2["M2 Media clock"]
    M1 --> M3["M3 Session resilience"]
    M2 --> M4["M4 Scale and SDKs"]
    M3 --> M4
```

## M0 — Scaffolding and spec

Rust 1.100.1 cross-built all default-feature workspace targets for
`x86_64-pc-windows-msvc`. On native Windows 10 build 19045.6466, all 23
workspace test executables exited successfully and all 155 Windows-enabled
tests passed with the locked dependencies. This includes 14 real QUIC room
integration tests.

In an earlier run under Wine 11.23, 134 tests passed and 20 IPv4 QUIC tests
failed during socket setup. An isolated build with the
[upstream `IPV6_V6ONLY` fix](https://github.com/quinn-rs/quinn/commit/17596dd)
passed all 154 tests under the same Wine version. A clean Linux source tree
passed the workspace build, rustfmt, Clippy and rustdoc checks, along with all
171 default-feature tests on Rust 1.100.1. The all-target, all-feature check and
all 171 workspace tests passed on Rust 1.88.0. Hosted Windows and macOS CI are
pending.

Acceptance criteria:

- Cargo workspace with `lmp-core`, `lmp-server`, `lmp-client`, `lmp-conformance`,
  `lmp-cli`; `build`, `test`, `fmt --check`, `clippy -D warnings`, `doc` pass locally
  and in CI (Linux, macOS, Windows, MSRV).
- `lmp-core` message set with postcard round-trip tests and byte-exact golden vectors.
- `ClockEstimator` with deterministic synthetic tests asserting **skew error < 5 ppm**.
- `docs/protocol.md` draft with normative language, message table, versioning policy.
- ADR-0001…0006, prior art, stack, threat model, this roadmap.
- Issues #1–#16 opened, labelled and attached to milestones.

**Exit test:** The protocol draft and ADRs are on `main`, CI is green, and
`cargo test -p lmp-core clock` passes.

Issues: [#1](https://github.com/Infinifar/listenmesh/issues/1).

## M1 — Two clients, one room

The reference client has a probe scheduler and a local timeline scheduler.
A deterministic test feeds both clients clock replies and scheduled play and
pause updates, then checks that each transition is within 1 ms of its target
and that the two clients transition within 1 ms of each other in simulated time.
The core drift controller also passes a simulated playback correction test.
The single-room actor and client session also exchange encoded envelopes over
native QUIC. Loopback integration tests exercise late join, clock probes,
scheduled play and pause, and group seek with a stalled member. A deterministic
three-client test also checks that ready members share one resume time.
In-memory tests cover full replacement after a missed or malformed state update.
The actor shares encoded broadcasts and replaces a full outbox with a fresh
snapshot. It admits new queue entries only while a full snapshot for the
configured membership cap still fits the wire limit. If a guest joins with a
future timeline in its snapshot, it waits for that anchor before rendering.
The audio demo preloads a matching local WAV, schedules rendering against CPAL's
predicted output times, and uses rubato to apply the drift controller's bounded
rate corrections. A 10-minute Tailscale run between two Linux machines
exercised late join, pause, resume and forward seek. Both local digital
recordings contained all 612 expected shared markers. The longest low-level
interval in the checked playback ranges was 0.375 ms on each machine.
A two-machine repeat used timestamped PipeWire digital monitors and independent
UDP clock probes. All 617 required marker pairs were present, including the
first shared markers after late join, resume and seek. The largest upper bound
on absolute skew was 5.591 ms with zero output offset on both players.
The two-machine exit test with a shared analog recorder is pending.
See the [CLI demo](../../crates/lmp-cli/README.md) for launching separate processes.

Acceptance criteria:

- QUIC transport (quinn): control stream + probe datagrams (`protocol.md` §2.2).
- Probe scheduler (10 Hz burst → 1 Hz, adaptive) and estimator wired to it.
- Timeline derivation and scheduled intents (`at_host_time`).
- Group seek suspension; late-join snapshot and `Resync`.
- Room actor with bounded queues and encode-once fanout.
- Drift controller with **slew correction** from a basic audio output clock.
- A `control-only` demo that preloads a local PCM WAV file, plays it via cpal and
  applies bounded rate corrections via rubato. Use the audio callback to track
  the source position represented by the frames sent to the output. Device
  latency calibration, additional file formats and drift metrics come in M2.

**Exit test:** two real machines on the same LAN play the same local WAV file in
one room for 10 minutes, including a pause and resume, a seek and a late join.
Use a WAV file with identifiable markers and record both wired analog outputs
on separate channels of the same recorder. Report the maximum absolute time
difference between corresponding markers while both clients are meant to be
playing, including the first shared markers after resume, seek and join. The
maximum must be **< 50 ms**, and expected markers must be present in both channels.
Record the event times and when the late joiner starts rendering. The shared
recorder provides the time base for this measurement independently of LMP.
The [capture instructions](../../crates/lmp-cli/README.md#measure-two-machines-on-a-lan)
include a coded marker fixture and a checker for the stereo recording.

Issues: [#2](https://github.com/Infinifar/listenmesh/issues/2),
[#3](https://github.com/Infinifar/listenmesh/issues/3),
[#4](https://github.com/Infinifar/listenmesh/issues/4),
[#5](https://github.com/Infinifar/listenmesh/issues/5),
[#6](https://github.com/Infinifar/listenmesh/issues/6),
[#12](https://github.com/Infinifar/listenmesh/issues/12).

## M2 — Media clock

The demo plays local FLAC and MP3 files alongside PCM WAV, applies device latency
offsets and exports canary-based drift histograms.
The [measurement procedure](../media-clock.md#7-desync-canary-and-acceptance)
covers the recorder, marker fixture and P95 calculation.
Two machines met the digital timing and continuity targets in a 30-minute
steady-state run. The P95 upper bound across all 1,800 marker pairs was
4.926 ms. The shared analog recording and listening check are pending.

Acceptance criteria:

- Refine the cpal media clock with output-latency compensation
  (`media-clock.md` §2), and add support for additional audio formats.
- Refine rubato asynchronous resampling with ramped ratio changes and verify
  the ±0.5 % bound and audio quality.
- Drift ladder driven by the media clock; desync canary and drift histogram.

**Exit test:** two machines, same local file, 30-minute session: steady-state skew
**< 15 ms P95** measured via the drift histogram and an acoustic loopback check; no
audible artefacts; rate delta never exceeds 0.5 %.

Issues: [#10](https://github.com/Infinifar/listenmesh/issues/10),
[#11](https://github.com/Infinifar/listenmesh/issues/11).

## M3 — Session resilience

QUIC clients now authenticate connection replacement and retain their local
playback schedule through reconnect and clock re-estimation. The demo server
can require a per-room token for admission. The room actor elects a buffered
deputy after host silence or explicit departure, and a former host can reclaim
authority after authenticating its reconnect within the reclaim window.
With a configured state directory, the server checkpoints on planned restart.
Clients retain playback and reconnect to the restored room at a new epoch.
The reference binding limits admission and control traffic, caps probe
replies at the request size, and publishes per-room drift medians. The client
limits applied clock skew and rejects invalid playback rates.

Acceptance criteria:

- epoch/rev enforcement on both sides; stale-epoch discard.
- Host failover after 30 s to the lowest-RTT buffered deputy; reclaim within window.
- Reconnect with supersede of half-dead connections; jittered backoff.
- Graceful restart: `ServerRestarting`, close code 1012, state retained client-side.
- Threat-model mitigations for hijack, sybil joins, drift-report poisoning.

**Exit test:** a scripted chaos run (kill host process; blackhole a client's network
without closing its socket; restart the server) during playback: audio never stops on
surviving clients, every client re-converges to < 50 ms within 10 s of each event, and
no client accepts a stale-epoch message.

Run the local audio scenario on Linux with PipeWire, `pactl`, `parec`, `paplay`,
and Python 3.10 or newer. The fixture plays a quiet tone between coded markers,
so the checker can detect silence between markers. The recording contains the
two virtual outputs and a third channel with a cue issued after each fault.
The runner waits until both players report rendering past the first required
marker before triggering the host failure.
The check requires the first aligned pair after each cue to reach the recorder
within 10 seconds of the fault. It also checks continuous playback across the
scenario. A [QUIC integration test](../../crates/lmp-cli/tests/quic_room.rs)
advances the room epoch and then sends snapshots from the previous epoch.
The client stays on the current playback timeline and reaches the five-second
silence timeout.

The local PipeWire run recorded all 81 shared markers with a maximum skew of
0.583 ms. The first aligned pair after each fault was available within
1.068 seconds. Replaying a copy with an inserted 80 ms audio gap failed the check.

A repeat with native PipeWire recorded all 81 shared markers at a maximum
skew of 0.229 ms. The first aligned pair after each fault was available within
1.001 seconds. The longest low-level interval was 0.375 ms on each player.

```sh
cargo build --locked -p lmp-cli
python3 -B tools/m3_chaos.py --output-dir target/m3-evidence
python3 -B tools/m3_chaos.py --verify-capture target/m3-evidence
```

Issues: [#7](https://github.com/Infinifar/listenmesh/issues/7),
[#8](https://github.com/Infinifar/listenmesh/issues/8),
[#9](https://github.com/Infinifar/listenmesh/issues/9),
[#16](https://github.com/Infinifar/listenmesh/issues/16).

## M4 — Scale and SDKs

Native QUIC nodes route rooms by consistent hashing and write snapshots to
redb with a configurable revision bound. Integration tests kill a node while
two rooms are dirty, verify recovery, and move one room to a new owner. The
CLI rereads the routing table on reconnect. See
[ADR-0012](../adr/0012-native-room-shards.md) for coordinated offline rebalancing.

The [browser demo](../../web/README.md) joins the same persistent room over
WebTransport or WebSocket. Chromium loopback tests cover fallback with only
TCP reachable, WebSocket reconnect after link loss, and restart notice plus
close 1012 on both transports. Two WebSocket browser processes have passed
the 50 ms skew threshold in a shared PipeWire capture. A 10-minute WebSocket
run on two Linux machines over Tailscale recorded all 616 required marker
pairs across late join, pause, resume and seek. Timestamped digital monitors
and independent UDP clock probes gave a maximum absolute skew bound of
16.786 ms. A 625-second WebTransport run on the same two machines recorded
all 616 required pairs across those transitions, with a maximum absolute skew
bound of 10.364 ms and a P95 bound of 7.781 ms. The same-region test with a
shared analog recorder remains pending.

A Chromium loopback test cut only a playing guest's UDP link while the host
remained connected. The guest recovered its membership, epoch, playback
timeline and clock estimate through WebSocket in about 8.5 seconds. A separate
PipeWire capture of the demo pages paired all 24 expected markers across
fallback, pause, resume and seek, with 8.812 ms maximum skew. The longest
low-level interval during the continuous playback window was 0.375 ms.
The Linux CI workflow includes the Chromium connection scenarios with a
locked Playwright dependency. The native QUIC and Chromium CI commands passed
from a clean Linux source tree.

The [conformance harness](../../crates/lmp-conformance/README.md) checks the
canonical wire bytes with an independent Python codec. The browser codec uses
the same vectors, including both Hello offers and full-width clock values.
The native QUIC runner exercises join, seek suspension, host failover and
planned restart against separate server and client processes.

The [Swift and Kotlin SDK](../../sdk/README.md) exposes the core message, clock,
timeline and drift APIs through UniFFI. In the workflow's Ubuntu 24.04
container, the Swift 6.3.2 and Kotlin host consumers passed all 36 accepted
wire vectors, 9 rejection cases, and clock and playback checks with the
library built on Rust 1.100.1. Android libraries build for arm64-v8a and
x86_64. An Android test APK passed the same vector and timing checks on
x86_64 at API 23 and API 35. The API 35 emulator also passed with the
arm64-v8a library through translation. The app build enables core library
desugaring and packages only the two SDK ABIs.

`sdk/build.py --ios` generates a local Swift package with an XCFramework for
ARM64 iOS devices and the simulator. Both slices target iOS 14 and contain all
103 FFI symbols declared by the generated header. SwiftPM 6.3.2 described the
package on Linux, and Darwin LLD linked a C probe against each archive while
leaving system symbols for dynamic lookup. The [Swift application smoke test](../../sdk/README.md#run-the-language-tests)
is wired into an Apple Silicon CI job for a device link and a simulator run.
The [hosted Xcode run](https://github.com/Infinifar/listenmesh/actions/runs/47307716013/job/144954869237)
for `fc7b9c5` built the app for a device and an iOS 18.5 simulator. The app
passed all 36 accepted wire vectors, 9 rejection cases, and the clock and
playback checks on the simulator. Physical-device verification is pending.

[`lmp-core` 0.1.0](https://crates.io/crates/lmp-core/0.1.0) is available from
crates.io. The published archive matches the SHA-256 of the verified GitLab
candidate. The unpacked archive passes 49 tests outside the workspace on
Rust 1.88 and 1.100.1, and a fresh consumer builds against it with an empty
Cargo cache. See the [Rust integration guide](../../crates/lmp-core/README.md).

The [capacity runner](../../crates/lmp-conformance/README.md#measure-capacity-on-one-node)
drives real QUIC client sessions and checks every member's applied timeline.
On a Linux loopback host, 5,000 rooms with two members each measured 2.325 ms
P99 over 15,000 intents after checkpoint batching, using the default one-second
checkpoint interval. In a follow-up with 224 rooms and 200 members per room,
limiting the generator to 24 concurrent room fills reduced admission time
from 60.109 s to 39.946 s. The grouped run measured 3.718 ms P99 over 672
intents. The default run filled every room and hit a client silence timeout
before it could report a P99. A grouped repeat filled in 39.402 s and measured
4.073 ms P99. These runs used separate CPU sets for the node and generator.
At 240 rooms with 200 members each, a run with eight parallel joins
filled all 240 rooms in 45.808 s and hit a client silence timeout during
measurement. After limiting adaptive probes to 2 Hz, two runs using
`serve-node --udp-recv-buffer 4194304` filled 48,000 sessions in about 43 s.
The host reported an 8 MiB UDP receive buffer. Both runs completed 720 intents
with 144,000 member receipts and measured 7.142 ms and 6.524 ms P99,
respectively. Separating native and browser peer tasks and ranking clock
sample indices reduced live heap by about 275 MiB across the node and generator
at 32,000 connections in a sampled comparison. Two subsequent unprofiled runs
completed 256 rooms with 200 members each and measured 7.042 ms and 7.129 ms
P99. Each run sent 768 intents, collected all 153,600 member receipts, and
exited normally. At 264 rooms with 200 members each, all 792 intents completed
at 20.799 ms P99. The harness hit its local memory limit during client shutdown.
Sharing encoded control payloads with Quinn's send buffers reduced the sampled
growth in node live heap at disconnect from 185 MiB to 56 MiB at 38,400
connections. The following unprofiled 264-room run completed at 16.485 ms P99.
A 272-room run connected 54,400 members, collected all 163,200 receipts for 816
intents, and measured 11.915 ms P99. The node and generator exited normally in
both runs.

At 38,400 connections, disabling UDP segmentation offload reduced sampled
steady node live heap by about 216 MiB. With segmentation offload disabled
on the native server, the release build completed 280 rooms with 200 members
each, collected all 168,000 receipts, and measured 14.804 ms P99. The baseline
at the same room count hit the local memory limit during measurement.
A 284-room run hit a Welcome timeout during admission. A repeat using four
parallel joins and 16 concurrent room fills completed at 7.654 ms P99 with all
170,400 receipts. The node and generator exited normally.

Four generator processes used a common global slot plan on one node. With
192 rooms and 200 members each, the verifier pooled 576 intents at 4.902 ms
P99. With 5,000 rooms and two members each, it verified all 15,000 scheduled
intents at 4.938 ms P99. Two generators completed 240 rooms with 200 members
each and produced 144,000 receipts at 4.797 ms P99. At 284 rooms with 200
members each, the four-generator attempt hit the client silence limit during
admission and the two-generator attempt reached the local memory guard.

Generators can bind QUIC endpoints to configured source addresses on routed
networks. In a Linux network namespace, two generators with 64 explicit source
addresses each filled 192 rooms of 200 members and collected all 115,200 member
receipts at 3.323 ms P99. A separate check verified IPv6 source binding.

Reducing spare member-list capacity and receive queue slot sizes cut the
generator's sampled steady live heap by about 216 MiB at 38,400 connections.
Two generators completed 256 full rooms with all 153,600 receipts at 30.456 ms
P99. Combined node and generator RSS peaked at 5.205 GiB.

In a 200-member room, 100 consecutive guest departures produced 14,950
control envelopes. With clients opting into member-removal updates, the
server queued 598,000 bytes of encoded payload, down from 42,310,172 bytes
with full snapshots. Clients without the capability received the same full
snapshot payloads as before. These counts exclude transport framing.

The release build with departure updates completed 240 rooms with 200 members
each. Two generators collected all 144,000 member receipts at 5.075 ms P99,
and all processes exited normally. A 272-room run filled all 54,400 connections
and reached the host memory guard before measurement. A 288-room run reached
the same guard during admission.

With compact clock samples and a stack workspace for default windows, the
generator's sampled live heap fell by 121.82 MiB at 38,400 connections. Both
runs used the same node binary and collected all 115,200 receipts. P99 was
3.253 ms in the baseline run and 4.383 ms after the change. A later 256-room
run filled all 51,200 connections and reached the local memory guard before
the first scheduled intent.

Reading control frames inside the native session driver reduced the sampled
generator live heap by 14.61 MiB at 4,800 connections. Both release builds
collected all 14,400 receipts. P99 was 2.068 ms in the baseline run and
3.789 ms after the change.

The runner now spreads room disconnects across the global slots after the
common liveness window. On Rocky Linux, both 38,400-connection runs collected
all 115,200 receipts. Generator UDP socket drops sampled during disconnect
fell from 116,213 to zero. Sampled peak combined RSS rose from 3,775 to
3,825 MiB and P99 moved from 2.911 to 4.936 ms.

Distributed generators can wait for a shared start after admission and record
the run ID in their samples. In a Rocky loopback run, the first generator
held 19,200 connections while the second filled for another 9.79 seconds.
The verifier pooled all 576 intents across 38,400 connected members, with
115,200 receipts and 3.377 ms P99.

One Rocky node completed 500 rooms with 200 members each. Four generators
collected all 300,000 receipts for 1,500 intents. P99 was 3.870 ms and the
maximum was 14.324 ms. The combined cgroup peaked at 9.67 GiB. An initial run
hit the client silence limit before measurement. The repeat used fewer
concurrent joins, more source addresses, and a quieter CPU set.

A follow-up using the same configuration reached 100,000 connections and
hit the client silence limit after measurement started. Three of four
generators returned complete samples. With a 2 ms interval between join
attempts per generator, two generators reported readiness before a client
hit the silence limit. The node reported a 425,984-byte UDP receive buffer
in both trials. Peak cgroup memory was 9.62 and 9.39 GiB, respectively.

A repeat using the original admission settings collected all 300,000 receipts
for 1,500 intents. P99 was 4.277 ms, maximum latency was 38.762 ms, and peak
cgroup memory was 9.669 GiB. Socket sampling recorded 62,757 UDP drops on the
node's socket and zero across the 256 generator sockets.

Linux nodes can use several UDP receive sockets on one QUIC endpoint. With
100,000 connections and the same release binaries on Rocky, going from one
socket to four reduced sampled node UDP drops from 51,115 to 13,509. P99 was
4.522 ms with one socket and 4.196 ms with four. A second four-socket run
recorded 6,012 drops, all sampled during admission, and 3.105 ms P99. All three
runs collected 300,000 member receipts and exited normally. The reported
receive buffer was 425,984 bytes per socket.

Another four-socket run on Rocky used the Rust 1.100.1 release build and
admitted all 100,000 connections. The four generators collected 300,000
member receipts for 1,500 intents. The pooled P99 was 12.457 ms, the maximum
was 100.377 ms, and the cgroup peaked at 9.796 GiB. Node socket sampling recorded
119,830 UDP drops, with 39,954 sampled within the 30-second measurement window.

Four later 100,000-connection loopback runs kept the Rocky CPU assignment,
load generator settings, and Rust 1.100.1 binaries fixed. They used four,
eight, eight, then four receive sockets, each reporting a 425,984-byte buffer.
Every run collected 300,000 member receipts for 1,500 intents and exited normally.

| Receive sockets | P99 (ms) | Node drops before measurement | Node drops during measurement |
| ---: | ---: | ---: | ---: |
| 4 | 2.867 | 1,604 | 0 |
| 8 | 3.120 | 950 | 0 |
| 8 | 3.050 | 947 | 0 |
| 4 | 3.106 | 1,057 | 724 |

Socket counters were sampled every 250 ms. Across both trials per setting,
eight sockets reduced the sampled node drops from 3,385 to 1,897. All 947
drops in the second eight-socket trial occurred on one queue. The combined
node and generator cgroup peaked between 9.855 and 9.860 GiB across the four
runs.

A mixed-occupancy run on Rocky exercised 5,000 rooms and 100,000 connections
simultaneously. It included 454 rooms with 200 members, 108 with three, and
4,438 with two. Seven generators collected 300,000 receipts for 15,000 intents.
Pooled P99 was 3.301 ms, and the 200-member rooms measured 15.305 ms P99.
With eight receive sockets, the cgroup peaked at 10.090 GiB. The socket sampler
recorded zero drops during the 30-second measurement. During the first
1.4 seconds of room disconnects after the liveness window, it recorded
371,147 node drops and 654,982 generator drops.

An offline rebalance of a copy of that catalog moved 2,590 of the 5,000
checkpoints to a second owner. A reverse rebalance moved the same count
back. The room IDs and checkpoint payloads produced identical SHA-256
digests before the split, across the two shards, and after the merge.

A paired repeat kept the same node binary and mixed load while testing a
20 ms minimum spacing between room disconnect slots. The baseline sampled
409,954 node drops and 527,312 generator drops during disconnect. The paced
run sampled zero drops in that phase. Both runs collected all 300,000
receipts. The paced run measured 3.260 ms pooled P99 and 5.866 ms P99 in
the 200-member rooms. Its 30-second measurement window included 61 node
drops and zero generator drops. The scheduled disconnect phase lasted
about 100 seconds after the common liveness tail.

The coordinator's mixed room plan repeated the same occupancy over 30
ten-second rounds on Rocky with the Rust 1.100.1 release binaries. The node
used CPUs 144–159 and eight receive sockets. With round-robin CPU assignments
across CPUs 160–181, the generators joined without retries and collected all
3,000,000 member receipts for 150,000 intents. The pooled P99 was 262.792 ms,
and the 200-member rooms measured 862.591 ms P99. Socket sampling recorded
111,524 node UDP drops and 864,724 generator drops during measurement. The
generator drops were confined to the four workers serving 200-member rooms.
The combined cgroup peaked at 10.157 GiB.

A follow-up gave each 200-member generator four consecutive CPUs within one
L3 domain on CPUs 160–175. The three smaller generators used two CPUs each
on 176–181. The node affinity, socket settings and 30-round schedule stayed
the same. All 150,000 intents and 3,000,000 receipts completed with zero
admission retries. Pooled P99 was 3.361 ms and the maximum was 54.361 ms.
The 200-member rooms measured 8.843 ms P99 and 37.446 ms maximum. The node
sampled 7,613 UDP drops during measurement and the seven generators sampled
zero. All processes exited successfully, and the cgroup peaked at 10.130 GiB.

Four sustained-fanout trials on Rocky admitted 500 rooms with 200 members
each on one node. The four generators filled one at a time after two
concurrent-admission attempts timed out. With 5-second rounds and 32 UDP
receive sockets, the generators collected all 600,000 member receipts for
3,000 intents in the 30-second schedule. P99 was 4.647 ms and the maximum
was 12.301 ms. The combined cgroup peaked at 9.882 GiB. Socket sampling
recorded zero UDP drops on the node and all four generators.

Shorter rounds caused room receipt timeouts. Each row counts node UDP drops
sampled between the common start and the first timeout. CPU assignments and
background activity varied across the trials on the shared host.

| Scheduled member receipts/s | UDP receive sockets | Complete generator reports | Sampled node drops before first timeout |
| ---: | ---: | ---: | ---: |
| 100,000 | 8 | 1 of 4 | 460,237 |
| 50,000 | 8 | 2 of 4 | 546,892 |
| 50,000 | 32 | 2 of 4 | 738,797 |

A follow-up assigned the node and generators to separate L3 cache domains
within one NUMA node on Rocky. Two diagnostic runs at 50,000 receipts/s each
collected all 1,500,000 receipts. P99 was 3.620 ms with adaptive probes and
3.051 ms with probes held to 1 Hz after cold start. Both sampled zero UDP
drops. A run with adaptive probes collected all 3,000,000 receipts for 15,000
intents at 100,000 receipts/s and measured 5.598 ms P99.

A paired repeat used the unmodified Rust 1.100.1 release binaries, CPUs
208–239, eight receive sockets, and a 30-second schedule. With the node and
generator CPUs interleaved across both L3 domains, three generators timed
out in the first round. The sampler recorded 320,164 node UDP drops before
the first timeout. Assigning CPUs 208–223 to the node and 224–239 to the
generators completed all 15,000 intents and 3,000,000 receipts. P99 was
7.138 ms and the maximum was 36.527 ms. The node sampled 1,970 UDP drops
during measurement. The 1-second rounds across 500 rooms exercised the
500-intent/s cadence of 10-second rounds across 5,000 rooms.

The Linux loopback coordinator releases a common start after all generators
report full membership. It checks the run ID, round interval and per-room
schedule when pooling samples. On Rocky, four generators filled 5,000 rooms
with five members each and collected all 75,000 receipts for 15,000 intents.
The 10-second rounds measured 2.322 ms P99 and 6.029 ms maximum, and all
processes exited normally. Three attempts with 500 rooms of 200 members and
one with 5,000 rooms of 20 members timed out before the common start.

Three instrumented repeats using the Linux coordinator, the same release
binaries and the 30-second full-rate schedule admitted 100,000 members each.
On CPUs 208–239 with eight receive sockets, the generators collected all
3,000,000 receipts at 88.778 ms pooled P99. The node sampled 34,740 UDP drops
during measurement. The generator that met the latency threshold sampled
zero drops on its sockets. Each of the three slower generators sampled drops.

Two further trials used the same CPU affinity across four separate L3 domains
on one NUMA node. With eight receive sockets, three of four generators wrote
complete CSVs. The node sampled 403,057 drops before the first timeout was
logged 19.319 s after the common start, including 268,327 on one queue. With
32 sockets, two generators wrote complete CSVs. The node sampled 243,316
drops before the first timeout was logged at 2.817 s, with at most 37,182 on
one queue. Host activity varied, and the coordinator rejected both incomplete
runs without a pooled result.

A later pair tested the generator receive buffer with the same Rust 1.100.1
binaries, CPUs 208–239, eight node receive sockets and 30 one-second rounds.
Both runs admitted 100,000 members and collected all 3,000,000 receipts.
With 212,992 bytes on each of the 256 generator sockets, pooled P99 was
6.039 ms. Requesting 4 MiB per socket yielded 425,984 bytes and 11.676 ms
pooled P99. The node sampled 703 and 2,693 drops, respectively, during
measurement. The generators sampled zero drops in both runs.

A uniform occupancy run on Rocky used the same binaries, CPU sets and eight
node receive sockets. All 5,000 rooms admitted 20 members each. The generators
collected all 300,000 receipts for 15,000 intents over three 10-second rounds.
P99 was 2.551 ms and the maximum was 10.755 ms. The cgroup peaked at 9.328 GiB,
and socket sampling recorded zero UDP drops on the node and generators.

After the node stopped, a copy of the catalog held the exact 5,000 room IDs
from that run. Splitting the copy across two owners and merging it again each
moved 2,490 rooms. The digest of the room IDs and checkpoint payloads matched
across the original, split and merged catalogs. A separate copy of the split
catalog started both nodes. Using `join-cluster`, a client read the saved track
and a nonzero playback position from one room on each owner.

A separate Rocky drill stopped the release node with `SIGKILL` while 5,000
rooms of 20 members were active. All rooms had acknowledged the first
control intent, and the second round was in progress. Rebalancing the
crashed catalog moved 2,549 rooms to a second node. The digest of all 5,000
room IDs and checkpoint payloads matched across the crash copy and both
new shards. Fresh authenticated QUIC clients read the saved track in every
room from its independently predicted owner. Each epoch advanced by one,
and each restored envelope revision exceeded all recorded control revisions
from the crashed run. The restored active timeline lagged the newest
recorded control revision by one in 500 rooms.

A follow-up loopback drill used the Linux release from `e61e30f` and retained
the original 100,000 QUIC clients in 5,000 rooms. After `SIGKILL` stopped the
serving node, the offline catalog split moved 2,542 rooms. Both replacement
nodes required a new admission token. All original clients resumed with
their existing membership credentials and zero retries. Each room retained
its host, roster, queue head and playing timeline. Clients continued to
project playback across the crash, and reconnecting preserved the projected
position at the handoff. All 20 members of every room applied the same
pause revision and anchor from their original host. The four generators
allowed up to 64 concurrent handshakes. From the shared resume gate, P99 was
11.131 s and the maximum was 11.995 s. The last client resumed 14.481 s after
`SIGKILL`. The combined cgroup peaked at 9.995 GiB.

A five-minute fanout run used the Rocky release binaries from `6c674b7` with
500 rooms of 200 members and 300 one-second rounds. The coordinator pinned
the node to CPUs 208–223 and assigned four consecutive CPUs to each of four
generators on 224–239. All 100,000 clients joined with zero retries. The 500
intents and 100,000 scheduled member receipts per second match the cadence
of 5,000 rooms on ten-second rounds. All 150,000 intents and 30,000,000
member receipts completed. Pooled P99 was 8.357 ms and the maximum was
68.632 ms. Socket sampling recorded 22,914 node UDP drops and zero
generator drops during measurement. The combined cgroup peaked at 9.917 GiB.

Two Rocky runs used the Linux binaries from `4e855c6`, the same CPU sets,
and 500 rooms of 200 members. The time from the first sampled generator
socket to the common start was 84.4 s with serial admission and 52.8 s with
two generators filling at a time. Both collected all 3,000,000 receipts with
zero admission retries. P99 was 9.100 ms in the profiled serial run and
5.672 ms in the grouped run. Over 29 seconds of the serial measurement,
the node averaged 4.58 CPU cores and the four generators averaged 4.20
combined. The sampled node's user-space hotspots included Quinn packet
handling, memory copies and Tokio scheduling.

The [30-minute capacity measurements](../capacity-validation.md) cover
500 rooms with 200 members each, including WSS-only rooms and rooms with
both native and WebSocket clients. The report includes short runs that
missed the latency target, per-room P99s at 100,000 connections and a
separate planned restart with 12 members.

A dry run planned the 5,000-room full-size load across 40 generators with
25,000 connections each. The coordinator rejected a live launch of that
plan with the 100,000-connection limit. The full-size run with 200 members
in each of 5,000 rooms is pending.

Acceptance criteria:

- Room sharding with consistent hashing; write-behind persistence with bounded
  staleness.
- Web fallback: WebTransport → WebSocket.
- Conformance harness with language-neutral golden vectors and scenarios.
- `lmp-core` published on crates.io; UniFFI bindings for Swift and Kotlin.

**Exit test:** load test of one node reaches **≥ 5 000 rooms and ≥ 200 members/room**
with control-plane intent latency **< 50 ms P99**; a non-Rust codec passes the
conformance vectors; `lmp-core` is installable from crates.io.

Issues: [#13](https://github.com/Infinifar/listenmesh/issues/13),
[#14](https://github.com/Infinifar/listenmesh/issues/14),
[#15](https://github.com/Infinifar/listenmesh/issues/15).
