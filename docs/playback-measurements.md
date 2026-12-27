# Playback timing on a shared PipeWire clock

On 2026-12-26 from 18:31 to 19:04 UTC, two players on one Rocky Linux 9.8 host
sent audio to separate mono sinks mapped to the left and right channels of
a 48 kHz, 16-bit PipeWire recording. All room traffic used loopback.
The two audio outputs shared one digital clock. Independent device clocks,
wired analog output, audible artifacts and mobile hardware remain untested.

## Native QUIC

The release build used `5deb79b`, Rust 1.100.1, PipeWire 1.4.9 and
WirePlumber 0.5.12. M1 and M2 ran concurrently in isolated graphs. In each,
two CLI clients used the same coded WAV and zero output calibration offsets.
Real-time scheduling was unavailable.

| Run | Shared markers | Maximum absolute skew | P95 absolute skew |
|---|---:|---:|---:|
| M1, 625 seconds with late join, pause, resume and seek | 613/613 | 0.562 ms | 0.062 ms |
| M2, 30 minutes of steady playback | 1,800/1,800 | 0.333 ms | 0.062 ms |

The M1 guest joined 6.20 seconds after the host. The first shared markers
after join, resume and seek were 6, 22 and 90. Guest onset minus host onset
was +0.562, −0.021 and −0.042 ms, respectively. Both channels paused for
5.999 seconds. Within the three continuous playback ranges the longest
low-level interval was 0.375 ms.

In M2, markers 41–1840 covered the steady window. All 60 canary samples
were below 15 ms. Each player's rate correction stayed between −416 and
+833 ppm. Both channels had a longest low-level interval of 0.375 ms.
Neither player reported an output underrun in either run.

## Chromium fallback

The browser test used Chrome for Testing 158.0.8127.107 and Node 26.13.1.
The host stayed on WebSocket while the guest lost its WebTransport UDP
path during playback. The original test first stopped on `EADDRINUSE`
when the TCP relay's chosen port was busy on UDP. A clean rerun passed.
The relay in `57a0485` retries on another port. In a separate run, a
test hook occupied UDP 40535 after TCP 40535 started listening. The relay
received the real bind error, freed the listener and reopened both sockets
on 38183. Each successful run paired all 24 expected audio markers.

| Audio run | Return to WebSocket | Maximum absolute skew | P95 absolute skew |
|---|---:|---:|---:|
| Original test, rerun | 7.791 s | 7.312 ms | 7.271 ms |
| Revised test | 7.799 s | 7.396 ms | 7.125 ms |
| Revised test with occupied UDP port | 7.793 s | 7.312 ms | 7.062 ms |

The longest low-level interval across fallback was 0.375 ms. Return
time measures transport recovery while the local audio keeps playing.

## Android streaming over WSS

On the same host, API 23 MediaPlayer and API 35 Media3 emulators used
different accounts on a private Navidrome 0.65.0 instance. With the minified
AAR from `57a0485`, both reported 10,525 ms on the shared pause after a
joint start and 10,465 ms after swapping roles and joining late. The test
closed the guest's room TCP socket while paused and left the music link up.
Restoring the original ID, queue, position and player readiness took 1,221 ms
for MediaPlayer and 1,011 ms for Media3. Both played the two occurrences of
the repeated track in order. See the [fixture instructions](navidrome-fixture.md).

A later run with the routing changes in `5457a8c` passed both 4014 and
4015 handling before admission. In the AAR run the two players paused at
10,482 ms together, then 10,516 ms with the second host. The guests took
1,159 ms (Media3) and 1,220 ms (MediaPlayer) to recover from the socket cut.
The corresponding source run reported 1,089 ms and 1,501 ms.

These observations measure software recovery. Cellular handover, incoming
calls, physical screen locking, speaker and Bluetooth latency, and iOS 14
runtime behavior remain untested.

## AVPlayer and SwiftPM

[The iOS job for `1e31929`](https://github.com/Infinifar/listenmesh/actions/runs/52002917238/job/160787146733)
used Xcode 16.4, Swift 6.1.2 and an iPhone XS Max simulator on iOS 18.5.
Both the binary and generated source packages passed streaming with a
simulated library, denial, retry, range seek, natural end, replay, preload
and interruption tests. The cancellation test retains the old item while
the server withholds headers.

A separate [version rehearsal](mobile-distribution.md#version-upgrade-rehearsals)
connected the consumer to a live loopback WSS room. Each install resumed
at the preceding pause position. The test cut its transport once per
install. The candidate also received 4014 and 4015 before the application
retried a trusted endpoint. The positions below are in media time. They
do not measure the wall time taken by a reconnection.

| Install | Start ms | At cut ms | Resumed ms | Paused ms |
|---|---:|---:|---:|---:|
| 0.1.3 | 0 | 483 | 1,286 | 1,824 |
| 0.1.4 development build | 1,824 | 2,318 | 4,470 | 5,007 |
| 0.1.3 rollback | 5,007 | 5,486 | 6,237 | 6,799 |

These simulator tests ran independently of the Android pair. They do
not demonstrate simultaneous Android and iOS playback in one room.

## Verify the saved runs

The original recordings and logs are external to this repository. The
following commands require the December 26 evidence directory. Supply
its path in `evidence`. Verify the checksum list itself before checking
the compressed captures, metrics and logs it names.

```sh
set -e
(
  cd "$evidence"
  printf '%s  SHA256SUMS\n' a876e470a0a94ff24d146fbc62e39db1ab1a462beae9ec65d07db680dfc38029 | sha256sum -c -
  sha256sum --quiet -c SHA256SUMS
)
python3.11 -B tools/replay_playback.py "$evidence" --compressed
grep -E 'host-joined|guest-joined' "$evidence/m1/events.jsonl"
grep -E 'TEST |Audio guest returned|paired_markers=|longest low-level interval' \
  "$evidence/web/chromium-audio-fallback.log" "$evidence/web/retry-patched.log" "$evidence/web/retry-conflict.log"
```

Subtract the two M1 `seconds` values in the event log for the join delay
(6.202447 seconds). Replay reads each native WAV in turn and checks both
players' `audio_timing` summaries for nonzero callbacks and zero
`output_xruns`. Browser recordings were temporary. The three archived
browser logs give the reported results, and a new browser run makes a
new measurement.

- **M1** requires the guest's first marker to be 6 and both channels to
  contain 6–21, 22–54 and 90–653 in order. Both maximum absolute skew
  below 50 ms and nearest-rank P95 below 15 ms must pass. Replay uses
  `compare_markers` with the same P95 threshold as `--p95-limit-ms 15`
  and checks the maximum separately. The pause is the interval between
  markers 21 and 22 minus one second, with an allowed range of 5.9–6.1 s.
  The two measured pauses were 5.999458 and 5.999229 s.
- **M2** uses `m2_check.py --room demo --first-marker 41 --check-continuity`
  with the two logs and the before/after metrics. It requires P95 below 15 ms
  for recorded skew and the canary, and applied slew within ±5,000 ppm.
- **Continuity** fails at one full 200 Hz pilot period (5 ms) with absolute
  sample values below 128. M1 checks each channel separately from the first
  onset through 250 ms after the last onset in each range, excluding control
  gaps. M2 checks the full steady window. Skew and low-level durations in
  the tables and text are observations rounded to three decimal places.
  At 48 kHz the native P95 corresponds to three samples (0.0625 ms).
  The pass criteria use unrounded values.

## Repeat the checks

Use the [M1 recording procedure](../crates/lmp-cli/README.md#measure-two-machines-on-a-lan)
and [M2 capture and metrics procedure](media-clock.md#7-desync-canary-and-acceptance).
For this setup select the continuous fixture for both runs, set
`--output-device pipewire:host` and `--output-device pipewire:guest` for
the mapped sinks and record their common stereo monitor. The M1 host used
`--pause-after 22 --resume-after 28 --seek-after 61 90000`. If the marker
windows match, save `capture.wav`, `host.log` and `guest.log` under each of
`m1/` and `m2/`, plus `m2/metrics-before.txt` and `m2/metrics-after.txt`.
Run `python3.11 -B tools/replay_playback.py .` for uncompressed WAVs.

The standalone Node regression requires neither Chromium nor an audio server.
It reserves a real UDP socket on the newly chosen TCP relay port. It checks
that `EADDRINUSE` closes that TCP listener and the replacement binds both
protocols on a different port. The actual port numbers vary.

```sh
node --test --test-name-pattern="real UDP conflict" tools/test_web_protocol.mjs
python3.11 -B tools/test_m2_check.py
```

For the complete browser run start a PulseAudio-compatible service. The
browser test creates its own sinks. `--occupy-udp` exercises that collision
on the first dual-protocol relay before the audio capture. Omit it for the
ordinary fallback run.

```sh
cargo build --locked --release -p lmp-cli --features pipewire-audio
LMP_BIN="$PWD/target/release/lmp" CHROME_BIN="${CHROME_BIN:?Set the Chrome path}" \
  bash tools/test_web_browser.sh --audio-fallback --occupy-udp
```
