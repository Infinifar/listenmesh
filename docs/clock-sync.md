# Clock synchronization

Self-contained description of the L1 clock algorithm used by LMP
([`protocol.md` §4](protocol.md#4-clock-layer-l1)). Reference implementation:
[`lmp_core::clock`](../crates/lmp-core/src/clock/). Tracking issue:
[#1](https://github.com/Infinifar/listenmesh/issues/1) (estimator),
[#2](https://github.com/Infinifar/listenmesh/issues/2) (scheduler).

## 1. Problem

Each client has a local monotonic clock `L(τ)`; the server has a monotonic room clock
`S(τ)` (τ = true time). Clients need `S` as a function of `L` to within a few
milliseconds, continuously, using as little traffic as possible. The two clocks differ
by an **offset** and by a **rate**: crystal oscillators are typically off by 10–100 ppm,
i.e. up to 0.36 s per hour. Estimating offset alone and re-estimating periodically
produces a saw-tooth error; estimating the rate (skew) lets the client extrapolate
smoothly between probes and through short outages.

Model, over the estimation window:

$$S - L = \theta(L) = a + b\,(L - \bar L)$$

`a` is the offset at the reference time `L̄`, `b` the skew (dimensionless; `b·10⁶` ppm).

Only monotonic clocks are used (ADR-0005). Wall clocks step (NTP corrections, DST,
user changes) and would corrupt the timeline.

## 2. The four-timestamp sample

```
client  t0 ──Probe──────▶ t1  server
        t3 ◀──ProbeReply── t2
```

$$\theta = \frac{(t_1 - t_0) + (t_2 - t_3)}{2} \qquad \delta = (t_3 - t_0) - (t_2 - t_1)$$

If the forward and backward one-way delays are `d_f` and `d_b`, then

$$\theta_{\text{measured}} = \theta_{\text{true}} + \frac{d_f - d_b}{2}$$

so the error of each sample is bounded by `δ/2` and equals half the path asymmetry.
Two consequences drive the design:

1. **Samples with low δ are better**: queuing delay is the dominant (and asymmetric)
   component of δ, so a sample with δ near the path minimum has almost no queuing error.
2. **Static asymmetry is unobservable**: any two-way protocol sees `(d_f − d_b)/2` as
   offset. It biases offset but, being constant, does **not** bias skew. It is part of
   the end-to-end skew budget (`protocol.md` §8).

The sample is attributed to the local midpoint `t0 + (t3 − t0)/2`. Arithmetic is
done in 128-bit integers; samples with `t3 < t0`, `t2 < t1` or `δ < 0` are rejected,
as are samples with `δ` above a sanity bound (default 2 s).

## 3. Minimum-RTT filtering

The estimator keeps a sliding window of the last `N` samples (default 256 ≈ 4 min at
1 Hz) and fits only the **lowest-RTT third** (at least 3). Rationale:

- Network delay distributions are heavy-tailed on the high side (queues, Wi-Fi
  retransmits, scheduler hiccups) and sharply bounded below by propagation delay.
- The lowest third keeps enough samples for regression while discarding nearly all
  queuing-affected ones. This is the same idea as NTP's clock filter (minimum delay
  among recent samples) and ntpd-rs's filtering, extended to a regression.
- Sorting ranks samples by `(δ + p, t)` and keeps insertion order for equal
  ranks. The penalty `p` is zero for datagrams and 4 ms for stream-timestamped
  samples. `Hello` selects the quality for a connection. The penalty does not
  alter the reported RTT.

## 4. Least-squares regression

### 4.1 Fit

Over the kept samples `(x_i, y_i)` with `x_i = L_i − L̄` and `y_i = θ_i`:

$$b = \frac{\sum w_i (x_i - \bar x)(y_i - \bar y)}{\sum w_i (x_i - \bar x)^2}, \qquad a = \bar y - b\,\bar x$$

Use weighted means. Datagrams have weight `1`. Stream samples have weight
`0.25 / (1 + δ / 4 ms)`, so an exchange delayed behind reliable traffic has
less influence on the fit. The browser and Rust estimators use the same filter
and weights.

The estimate exposes `a`, `b` (ppm), the number of samples used, the minimum RTT and
the residual RMS (a jitter indicator used by the scheduler, §5).

### 4.2 Numerical conditioning

Raw timestamps are ~10¹³ ns. Squaring them in `f64` destroys precision. The
implementation centres `x` on the integer mean `L̄` (computed in `u128`) before
converting to floating point, and computes the second moment around the sample mean.
With this, a noise-free sequence recovers skew to < 0.01 ppm (test
`noise_free_is_exact`).

### 4.3 Gating

Skew is only reported (`skew_estimated = true`) when at least 4 samples are kept and
they span ≥ 2 s. Before that, `b = 0` and `a` is the mean offset of the kept samples.
This makes the cold-start burst (10 probes in 1 s) produce a usable offset without a
wild skew estimate.

The reference fit limits the applied skew to ±500 ppm and fits the offset at
that constrained slope. The client library records when this safeguard or
the playback rate check triggers. The CLI reports each warning once per
connection.

### 4.4 Error analysis

For `n` kept samples spread uniformly over a span `T`, with per-sample offset noise σ,
the standard error of the slope is

$$\sigma_b \approx \frac{\sigma}{T}\sqrt{\frac{12}{n}}$$

So skew accuracy improves linearly with the window span and with the square root of the
sample count. Example: σ = 1 ms, T = 256 s, n = 85 → σ_b ≈ 1.5 ppm. Under heavy jitter
(σ of several ms after filtering) the window must be longer; the test
`extreme_jitter_needs_longer_window` documents this with a 600-sample window.

The extrapolated offset error after Δt without new samples is roughly
`σ_a + σ_b · Δt`; at 2 ppm, 30 s of extrapolation adds 60 µs — negligible against the
15 ms budget. This is what makes restarts and reconnects survivable without audible
jumps.

### 4.5 Mapping

$$\text{room}(t) = t + a + b\,(t - \bar L) \qquad \text{local}(r) = \bar L + \frac{(r - \bar L) - a}{1 + b}$$

Both directions saturate at the `u64` range instead of panicking.

## 5. Probe scheduling

| Phase | Rate | Exit |
|---|---|---|
| Cold start | 10 Hz, 10 probes | after the 10th probe → Steady |
| Steady | 1 Hz | residual RMS or RTT dispersion above threshold, or ≥ 3 consecutive losses → Agitated |
| Agitated | 2 Hz in the reference client | metrics below threshold for a hold period (hysteresis) → Steady |

The cold-start burst is sized for the `< 3 s` convergence target: 10 samples within
1 s give an offset within the δ/2 bound of the best sample (test
`cold_start_offset_converges_within_burst` asserts < 2 ms under typical jitter).
In steady state the client sends at most one probe datagram per second. The
[reference scheduler](../crates/lmp-client/src/probe.rs) starts immediately
after `Welcome` and spaces subsequent probes from the actual send time. It
matches replies by sequence number and echoed send timestamp, and expires each
unanswered probe after 2 s.

The scheduler raises the rate to 2 Hz after three consecutive losses, an RTT
change of at least 8 ms between successive accepted probes, or a residual RMS
increase of at least 1 ms to at least 2 ms. A reply counts as quiet when the RTT
changes by at most 4 ms and the RMS grows by at most 0.5 ms. The scheduler
returns to 1 Hz after 2 s of quiet replies. Loss or a new noisy reply restarts
the hold period. Watching residual growth lets the rate fall even when old
jitter remains in the estimator window. Limiting the established-client rate
reduces extra traffic when many clients observe the same network queue.

## 6. Resets

The room clock is continuous only within one connection (`protocol.md` §4.1). The
estimator MUST be cleared on every new connection; the client then repeats the
cold-start burst. Session epoch changes without a reconnect (host failover) do **not**
change the room clock and do not require a reset.

## 7. Validation

All tests are deterministic (seeded SplitMix64) and drive the estimator with a
simulated network: exponential queuing jitter per direction, random outliers up to
500 ms, configurable path asymmetry, server processing time, ±20 ms send-time jitter,
and true skew in {−100 … +100} ppm. The acceptance criterion from M0 is **skew error
< 5 ppm**:

| Test | Condition | Assertion |
|---|---|---|
| `noise_free_is_exact` | no jitter | skew error < 0.01 ppm, offset < 2 ns |
| `skew_error_below_5ppm_typical_network` | 2 ms jitter, 5 % outliers | < 5 ppm (worst case < 2.5 ppm required) |
| `skew_error_below_5ppm_heavy_outliers` | 30 % outliers ≤ 500 ms | < 5 ppm |
| `skew_error_below_5ppm_high_jitter` | 5 ms jitter | < 5 ppm |
| `extreme_jitter_needs_longer_window` | 10 ms jitter, 600-sample window | < 5 ppm |
| `asymmetric_paths_bias_offset_not_skew` | 9 ms / 3 ms paths | skew < 5 ppm, offset bias ≈ 3 ms |
| `golden_sequence_recovers_exact_line` | hand-computed sequence with outliers | exact |

## 8. References

- [RFC 5905](https://www.rfc-editor.org/rfc/rfc5905) — NTPv4: on-wire protocol and clock filter.
- [ntpd-rs](https://github.com/pendulum-project/ntpd-rs) — modern filtering and steering (read, not a dependency).
- [RFC 3550](https://www.rfc-editor.org/rfc/rfc3550) — RTP/RTCP media-clock ↔ wall-clock mapping.
