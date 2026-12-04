# Media clock and drift correction

Companion to [`protocol.md` §7](protocol.md#7-media-alignment-algorithms). Status:
**M2 implementation in progress**. The demo uses callback frame progress,
device-reported timing, per-client latency correction and bounded rate changes.
The shared two-machine analog recording and listening check are pending. See
the [roadmap](roadmap.md) and issues [#3](https://github.com/Infinifar/listenmesh/issues/3) and
[#10](https://github.com/Infinifar/listenmesh/issues/10).

## 1. Why a media clock is mandatory

Knowing the room clock (L1) tells a client **what position it should be at**. It does
not tell it **what position the listener actually hears**. Three things sit in between:

1. **Device sample clock drift.** The DAC is driven by its own oscillator, which drifts
   10–50 ppm relative to the CPU's monotonic clock (and independently of the server).
   A 48 kHz device that is really at 48 001.2 Hz gains 90 ms per hour.
2. **Output latency.** Buffers between the application and the speaker (mixer, driver,
   Bluetooth: up to ~200 ms) delay what is heard relative to what was written.
3. **Decoder / scheduling jitter.** Counting decoded or written samples measures the
   producer, not the consumer.

So the rendered position MUST be measured at the device, and corrections MUST happen in
the sample domain.

## 2. Measuring the rendered position

The audio callback tracks the source frame represented by the first output
frame and uses CPAL's predicted playback timestamp for that frame. It projects
the room timeline to that same instant, including a pending transition if it is
due within the buffer.

```
callback_local = monotonic_now()               // MonotonicClock, ADR-0005
reported_delay = cpal.playback_time − cpal.callback_time
playback_at    = callback_local + max(0, reported_delay + measured_offset)
rendered_ms    = source position represented by the first output frame
expected_ms    = position_at(timeline, room(playback_at))
```

The callback applies drift correction locally and publishes the three values
through a nonblocking single-writer buffer for reporting. Callback progress
follows the output stream, so the estimate captures device clock drift. Set a
measured residual with `--output-offset-ms` on the client. A positive residual
means the output path presents sound later than CPAL predicts. For relative
calibration, measure both outputs on one recorder with a common test fixture,
keep the reference client's offset fixed, and add the median signed guest-minus-
reference marker skew to the guest's offset. Repeat the capture to confirm the
correction for that output path.

## 3. Correcting with asynchronous resampling

Seeking corrects position but produces an audible discontinuity. Small, continuous
errors are instead corrected by playing slightly faster or slower: resample the decoded
stream by ratio `r = 1 + ρ`, |ρ| ≤ 0.5 % (5 000 ppm), using a high-quality asynchronous
resampler (rubato). At a constant 0.5 % correction, the playhead gains or loses 5 ms
per second. Proportional correction tapers as the error shrinks.

Requirements:

- **No dropped or duplicated frames** in the slew band.
- Ratio changes MUST be ramped (e.g. over ≥ 100 ms) to avoid clicks.
- The ratio is the *sum* of the nominal room rate (`Timeline.rate`, e.g. 1.0×) and the
  correction ρ; `SetRate` changes are therefore applied through the same resampler.

## 4. Correction ladder

| Band | Audio | Video | Action |
|---|---|---|---|
| in-band | `\|e\| < 12 ms` | `\|e\| < 40 ms` | proportional slew, `ρ = −k·e`, bounded ±0.5 % |
| middle | `12 ≤ \|e\| < 220 ms` | `40 ≤ \|e\| < 300 ms` | slew at the bound; count strikes; **3 consecutive** → seek |
| far | `\|e\| ≥ 220 ms` | `\|e\| ≥ 300 ms` | hard seek immediately |

- Strikes reset on any in-band measurement. An isolated middle-band outlier
  (e.g. a delayed callback) does not trigger a seek.
- A hard seek returns the expected position at the measurement time. The media
  pipeline can use the timeline to project that position to the estimated seek
  completion time. It calls `finish_seek` after the seek has settled or is cancelled.
  Until then the controller issues no corrections and counts no strikes.
- The controller clears strikes and suspends local corrections while the room is
  paused or in group suspension (`protocol.md` §6.5).
- Audio thresholds are tighter because humans detect inter-device audio offsets
  (echo/flanging between nearby speakers) at a few tens of ms, while lip-sync tolerance
  for video is wider.

The [reference controller](../crates/lmp-core/src/drift.rs) takes the rendered and
expected positions measured at the same instant. Its proportional rate change
reaches ±5,000 millionths at the slew threshold. The 12/220 ms audio and 40/300 ms
video thresholds are defaults. The media pipeline applies the rate changes and
seeks that the controller recommends.

## 5. Control-only vs relay profile

- **control-only**: each client decodes its own copy of the media. The ladder above is
  the whole mechanism.
- **control+relay** (ADR-0001): the relay sends time-stamped encoded chunks (Snapcast
  style). Each chunk carries the room-clock time at which its first frame must be
  heard; the client schedules playback by timestamp and uses the same ladder, with the
  chunk timestamps replacing timeline derivation.

## 6. Error budget (informative)

Targets from `protocol.md` §8; contributions are design estimates, not measurements.

| Source | Budget |
|---|---|
| Clock offset estimate (incl. asymmetry) | ≤ 5 ms |
| Output latency uncertainty | ≤ 5 ms (requires per-device calibration for Bluetooth) |
| Drift controller steady-state band | ≤ 5 ms |
| **Total (P95)** | **< 15 ms** |

## 7. Desync canary and acceptance

Pass `--metrics-addr 127.0.0.1:9000` to the demo server and scrape `/metrics`.
Canaries sample one randomly selected audio client per room every 30 seconds of
stable playback. `listenmesh_drift_ms` reports signed errors and
`listenmesh_abs_drift_ms` reports absolute errors. Both histograms use `room`
and `profile` labels. Only a plausible response to the active request adds a
sample. The reported expected position must match the room's active position
over the request window, with one second of allowance for device timestamps on
either side. The absolute error must be at most 1,000 ms.

Each room's drift metrics appear after its first accepted report. During
regular scrapes, the CLI exporter expires series with no observed update for
one hour. A later report starts new histogram counters for an expired room.

The server also exports `listenmesh_median_drift_ms` and
`listenmesh_median_abs_drift_ms`. Each client contributes its latest
sample from the five-minute window. Read the medians together with
`listenmesh_drift_sample_members`. The medians are unavailable (NaN) before
three distinct clients have reported. The window resets when steady
playback stops. The histograms retain the individual accepted reports.

Use `histogram_quantile(0.95, sum by (le, room) (increase(listenmesh_abs_drift_ms_bucket[30m])))`
for each room's estimated P95. Drop `room` from the grouping for a node-wide
query. With integer millisecond samples, the `le="14"` bucket divided by the
sample count gives the share strictly below 15 ms. Report the sample count
alongside the estimate. These samples measure device-to-timeline error. The
acoustic capture measures the inter-device result.

Generate a longer marker fixture and run the [LAN recording procedure](../crates/lmp-cli/README.md#measure-two-machines-on-a-lan)
with continuous playback. Save each player's stdout in a separate log. The
following example measures 1,800 shared markers, from 41 through 1840. Start
both players early enough for a canary to report before the window. Keep both
players running until each log reports `rendered_ms` of at least 1842000 and
record at least 30 minutes after the first measured marker on both channels.
Stop the players normally to save each stream's final `audio_summary`.

```sh
python3 -B tools/m1_audio.py make-fixture marker-30m.wav --seconds 1870 --continuous
```

Keep the same room server process running. Scrape it immediately before and
after the 30-minute steady-state window. The check uses the increase in the
integer `le="14"` bucket to verify the strict 15 ms canary target. The paired
recording is scored separately. The client logs must cover the full marker
window and report cumulative slew extrema between −5,000 and +5,000 ppm. The
extrema include the endpoints of every successful resampler ramp and survive
seeks.

```sh
python3 -B tools/m2_check.py capture.wav --room demo --first-marker 41 --check-continuity \
  --metrics-before metrics-before.txt --metrics-after metrics-after.txt \
  --host-log host.log --guest-log guest.log
```

The continuous fixture includes a quiet 200 Hz reference between markers.
The continuity check reports each channel's longest interval below 128 in
signed 16-bit sample amplitude. It fails when that interval reaches one
reference period of 5 ms. Check the recorder gain so it captures the reference,
listen for artifacts during slew, and record the output paths and applied
calibration values alongside the numeric results.

The `audio_timing` exit line counts playback callbacks and output underrun
notifications received from CPAL over the life of the stream. The maximum
callback excess is the largest positive interval between consecutive callbacks
that report a playback position, after subtracting the previous callback's
buffer duration. The timestamp is the later callback's time on the client's
local monotonic clock. A callback without a playback position resets the
interval. When using PipeWire, compare these values with the playback node's
`ERR` counter from `pw-top` and the recorded waveform. The counts cover
different parts of the audio path.

In a 30-minute run with two local PipeWire outputs, the recorded P95 was 0.667 ms
across all 1,800 paired markers. All 60 accepted canaries were below 15 ms and
the applied slew range was −416 to +416 ppm on both players. The host channel
had a single 256-frame gap (5.333 ms at 48 kHz). Pausing the host process in a
separate controlled run reproduced that gap length. The continuity check
flags that interval in the original capture. The cause of the gap and the
two-machine capture and listening check are pending.

In a controlled Linux loopback comparison, eight injected delays of 7 to 45 ms
in ALSA writes produced five intervals of zero samples lasting at least 1 ms
with a 10 ms callback buffer request. With `--output-buffer-ms 25`, only the
45 ms delay produced such an interval. Both configurations recorded all 24
shared markers in the write-delay capture. Pausing the entire process caused
gaps with either buffer request.

A second 30-minute loopback run used a 25 ms request on the host and the
default 10 ms request on the guest. All 60 canary samples were below 15 ms and both
players stayed within the slew limit. The recording failed the marker check.
The guest's marker 1409 decoded as another copy of 385, and marker 1416 was
missing. The longest low-level intervals were 10.667 ms on the host and
74.667 ms on the guest. The players reported one and 15 CPAL underruns,
respectively.

With native PipeWire and a 10 ms buffer request on both players, a third
30-minute loopback run recorded all 60 canaries below 15 ms. An interim
waveform check found a 5.604 ms low-level interval with two aligned
256-frame zero runs in both channels. Both players received `SIGXCPU`
during teardown, and the harness discarded the primary capture. A second
recorder retained 911 paired markers from the later part of the run with
0.146 ms P95 and a 0.375 ms longest low-level interval on either channel.

The teardown failure reproduced in a short run with a 2,500-second WAV.
Both real-time callbacks were releasing the decoded PCM at exit. Holding
the PCM on the control side until the callback has been released let both
players close and report their statistics with the same 5,333 µs real-time
CPU limit. A two-minute rerun with the fix recorded all 120 marker pairs
at 0.167 ms P95, a longest low-level interval of 0.375 ms on both channels,
and zero CPAL underruns.

In a later 30-minute run with the fix, PulseAudio and native PipeWire
recorders captured the same virtual monitor from before playback started.
Both players closed normally, and all 60 canaries were below 15 ms. Each
recording contained all 1,800 marker pairs at 0.167 ms P95. After alignment,
both recordings contained the same 256 consecutive zero frames on both
channels. The 5.333 ms gap exceeded the continuity limit.

A later run used two Linux machines joined over Tailscale. Each recorded its
own 48 kHz PipeWire digital monitor at a 512-frame graph quantum, with both
output offsets set to zero. The recorder timestamped each buffer on its local
monotonic clock. Independent round-trip probes bounded each guest marker time
between a local send and receive. The farther end of that interval from the
matching host marker bounds the absolute skew without assuming symmetric delay.

The 30-minute steady window contained all 1,800 marker pairs. The P95 of the
per-marker bounds was 4.926 ms. All 60 canaries were below 15 ms and the
histogram put their P95 at 1 ms or less. Each player applied slew between
−416 and +416 ppm and reported zero output underruns. The longest low-level
interval was 0.375 ms on both channels, and the buffer traces were continuous.
Delayed TCP probes widened some individual intervals enough to leave the
maximum skew during the earlier transitions unresolved. The separate UDP
repeat measured those transitions with a tighter bound. The shared analog
recording and listening check are pending.
