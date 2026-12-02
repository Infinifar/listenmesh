# Media clock and drift correction

Companion to [`protocol.md` §7](protocol.md#7-media-alignment-algorithms). Status:
**design**. The M1 demo uses callback frame progress and rate correction with a
local PCM WAV file. M2 adds output-latency compensation and validates the media
clock and resampling at the tighter sync target. See the [roadmap](roadmap.md)
and issues [#3](https://github.com/Infinifar/listenmesh/issues/3) and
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

The audio callback (cpal) tells the client which frames it is supplying to the
output stream. Track their corresponding source position across resampling and
seek operations, then use the output latency to estimate the position actually
being rendered. Per callback:

```
callback_local = monotonic_now()               // MonotonicClock, ADR-0005
output_latency = device-reported (+ calibrated offset)
heard_frame    = output frame audible at callback_local, estimated from stream timing and output_latency
heard_pos_ms   = source position represented by heard_frame
heard_at_local = callback_local
```

The pair `(heard_pos_ms, heard_at_local)` is published from the real-time thread to the
control thread through a lock-free single-writer structure (no allocation, no locks in
the callback). The control thread computes:

```
expected_pos = position_at(timeline, room(heard_at_local))   // protocol.md §6.4
error_ms     = heard_pos − expected_pos
```

Callback progress follows the output stream, so the estimate captures device
clock drift. Latency uncertainty still affects the estimated position.

## 3. Correcting with asynchronous resampling

Seeking corrects position but produces an audible discontinuity. Small, continuous
errors are instead corrected by playing slightly faster or slower: resample the decoded
stream by ratio `r = 1 + ρ`, |ρ| ≤ 0.5 % (5 000 ppm), using a high-quality asynchronous
resampler (rubato). At 0.5 %, pitch deviates by ~8.6 cents — below typical
just-noticeable differences for music when applied smoothly — and a 12 ms error is
removed in 2.4 s.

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
- A hard seek targets `expected_pos + seek_latency_estimate` and is followed by a
  settling period during which strikes are not counted.
- During group suspension (`protocol.md` §6.5) the controller does not seek; the group
  transition owns positioning.
- Audio thresholds are tighter because humans detect inter-device audio offsets
  (echo/flanging between nearby speakers) at a few tens of ms, while lip-sync tolerance
  for video is wider.

The planned controller is a pure state machine fed with error measurements. It
can be tested with simulated playback progress before wiring it to audio output.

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
