//! Local PCM playback for the control-only LAN demo.

use std::fmt;
use std::num::NonZeroU32;
use std::sync::{
    Arc,
    atomic::{AtomicBool, Ordering},
};
use std::time::Duration;

use audioadapter_buffers::direct::InterleavedSlice;
use cpal::traits::{DeviceTrait as _, HostTrait as _, StreamTrait as _};
use cpal::{
    BufferSize, Device, DeviceId, FromSample, OutputCallbackInfo, SampleFormat, SizedSample,
    Stream, StreamConfig, SupportedBufferSize,
};
use lmp_client::quic::QuicSession;
use lmp_client::session::DriftMeasurement;
use lmp_client::timeline::{PlaybackPoint, PlaybackSchedule};
use lmp_core::clock::MonotonicClock;
use lmp_core::drift::{Correction, DriftController, DriftThresholds};
use lmp_core::message::{Content, PlaybackState, SetReady};
use lmp_core::time::{PosMs, Rate, Rev};
use rubato::{
    Adjustable as _, Async, FixedAsync, Resampler as _, SincInterpolationParameters,
    SincInterpolationType, WindowFunction,
};
use tokio::sync::oneshot;
use triple_buffer::{Input, Output, triple_buffer};

use crate::AppResult;
use crate::media::Pcm;

const BLOCK_FRAMES: usize = 256;
const NANOS_PER_SECOND: u64 = 1_000_000_000;
const DRIFT_INTERVAL_NS: u64 = 100_000_000;
// Rubato keeps its original sinc cutoff when the playback ratio changes.
// Prepare each filter for the fastest speed in its band, outside the callback.
const SPEED_BANDS: [f64; 10] = [1.0, 1.125, 1.25, 1.5, 1.75, 2.0, 2.5, 3.0, 3.5, 4.0];

#[derive(Clone, Copy, Default)]
pub(super) struct ResamplingStats {
    pub blocks: u64,
    min_slew: f64,
    max_slew: f64,
}

impl ResamplingStats {
    fn record(&mut self, from_slew: f64, to_slew: f64) {
        self.min_slew = self.min_slew.min(from_slew).min(to_slew);
        self.max_slew = self.max_slew.max(from_slew).max(to_slew);
        self.blocks = self.blocks.saturating_add(1);
    }
}

impl fmt::Display for ResamplingStats {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let ppm = |slew| slew * f64::from(Rate::SCALE);
        write!(
            f,
            "resampled_blocks={} slew_min_ppm={:.6} slew_max_ppm={:.6}",
            self.blocks,
            ppm(self.min_slew),
            ppm(self.max_slew),
        )
    }
}

#[derive(Clone, Copy, Default)]
pub(super) struct AudioReport {
    pub measurement: Option<DriftMeasurement>,
    pub resampling: ResamplingStats,
}

#[derive(Default)]
pub(super) struct CallbackTiming {
    pub callbacks: u64,
    pub max_excess_ns: u64,
    pub max_excess_at_ns: u64,
    next_nominal_ns: Option<u64>,
}

impl CallbackTiming {
    fn record(&mut self, now: u64, frames: usize, rate: u32) {
        if let Some(nominal) = self.next_nominal_ns {
            let excess = now.saturating_sub(nominal);
            if excess > self.max_excess_ns {
                self.max_excess_ns = excess;
                self.max_excess_at_ns = now;
            }
        }
        let frames = u64::try_from(frames).unwrap_or(u64::MAX);
        let duration_ns = frames.saturating_mul(NANOS_PER_SECOND) / u64::from(rate);
        self.next_nominal_ns = Some(now.saturating_add(duration_ns));
        self.callbacks = self.callbacks.saturating_add(1);
    }

    fn idle(&mut self) {
        self.next_nominal_ns = None;
    }
}

#[derive(Default)]
struct StreamState {
    closing: AtomicBool,
    failed: AtomicBool,
}

#[derive(Clone, Copy, Default)]
pub(super) struct StreamEvents {
    pub xruns: u64,
    pub realtime_denied: bool,
}

struct StreamErrors {
    state: Arc<StreamState>,
    events: StreamEvents,
    final_events: Option<oneshot::Sender<StreamEvents>>,
}

impl StreamErrors {
    fn record(&mut self, kind: cpal::ErrorKind) {
        match kind {
            cpal::ErrorKind::Xrun => self.events.xruns = self.events.xruns.saturating_add(1),
            cpal::ErrorKind::RealtimeDenied => self.events.realtime_denied = true,
            // An explicitly selected PipeWire device reports its disconnect during Stream::drop.
            cpal::ErrorKind::DeviceNotAvailable if self.state.closing.load(Ordering::Acquire) => {}
            _ => self.state.failed.store(true, Ordering::Relaxed),
        }
    }
}

impl Drop for StreamErrors {
    fn drop(&mut self) {
        if let Some(sender) = self.final_events.take() {
            let _ = sender.send(self.events);
        }
    }
}

#[derive(Default)]
pub(super) struct AudioSummary {
    pub resampling: ResamplingStats,
    pub timing: CallbackTiming,
}

struct FinalAudioReport {
    sender: Option<oneshot::Sender<AudioSummary>>,
    summary: AudioSummary,
}

impl FinalAudioReport {
    fn new(sender: oneshot::Sender<AudioSummary>) -> Self {
        Self {
            sender: Some(sender),
            summary: AudioSummary::default(),
        }
    }
}

impl Drop for FinalAudioReport {
    fn drop(&mut self) {
        if let Some(sender) = self.sender.take() {
            let _ = sender.send(std::mem::take(&mut self.summary));
        }
    }
}

pub(super) struct Audio {
    stream: Stream,
    schedule: Input<Option<PlaybackSchedule>>,
    reports: Output<AudioReport>,
    final_report: oneshot::Receiver<AudioSummary>,
    final_events: oneshot::Receiver<StreamEvents>,
    state: Arc<StreamState>,
    // Keep the decoded samples alive until they can be freed off the audio thread.
    pcm: Arc<Pcm>,
}

impl Audio {
    pub(super) fn open(
        pcm: Pcm,
        clock: MonotonicClock,
        output_device: Option<&DeviceId>,
        output_offset_ms: i32,
        output_buffer_ms: Option<NonZeroU32>,
    ) -> AppResult<Self> {
        let device = match output_device {
            Some(id) => cpal::host_from_id(id.host())?
                .device_by_id(id)
                .ok_or_else(|| format!("audio output device {id} not found"))?,
            None => cpal::default_host()
                .default_output_device()
                .ok_or("no default audio output device")?,
        };
        let supported = device.default_output_config()?;
        let mut config = supported.config();
        config.buffer_size = output_buffer_size(
            config.sample_rate,
            *supported.buffer_size(),
            output_buffer_ms,
        )?;
        let (schedule, updates) = triple_buffer(&None);
        let (publish, reports) = triple_buffer(&AudioReport::default());
        let (complete, final_report) = oneshot::channel();
        let state = Arc::new(StreamState::default());
        let pcm = Arc::new(pcm);
        let renderer = Renderer::new(Arc::clone(&pcm), config.sample_rate)?;
        let callback = Callback {
            clock,
            output_offset_ns: i64::from(output_offset_ms) * 1_000_000,
            updates,
            reports: publish,
            state: Arc::clone(&state),
            timing: CallbackTiming::default(),
            renderer,
            final_report: FinalAudioReport::new(complete),
        };
        let (stream, final_events) = match supported.sample_format() {
            SampleFormat::F32 => callback.open::<f32>(&device, config),
            SampleFormat::F64 => callback.open::<f64>(&device, config),
            SampleFormat::I16 => callback.open::<i16>(&device, config),
            SampleFormat::I24 => callback.open::<cpal::I24>(&device, config),
            SampleFormat::I32 => callback.open::<i32>(&device, config),
            SampleFormat::U16 => callback.open::<u16>(&device, config),
            format => return Err(format!("unsupported audio output sample format {format}").into()),
        }?;
        stream.play()?;
        Ok(Self {
            stream,
            schedule,
            reports,
            final_report,
            final_events,
            state,
            pcm,
        })
    }

    pub(super) fn track(&self, id: String) -> Content {
        Content {
            provider: "local".into(),
            id,
            duration_hint: Some(self.pcm.duration().0),
            fingerprint: Some(self.pcm.fingerprint.clone()),
        }
    }

    pub(super) fn update(&mut self, session: &QuicSession) -> AppResult<bool> {
        if self.state.failed.load(Ordering::Relaxed) {
            return Err("audio output or resampling failed".into());
        }
        let matches_track = session
            .snapshot()
            .and_then(|snapshot| snapshot.queue.first())
            .is_some_and(|entry| {
                entry.content.provider == "local"
                    && entry.content.fingerprint.as_ref() == Some(&self.pcm.fingerprint)
            });
        self.schedule.write(if matches_track {
            session.playback_schedule()
        } else {
            None
        });
        Ok(matches_track)
    }

    pub(super) fn readiness(&self, target: PosMs) -> SetReady {
        let duration = self.pcm.duration();
        let ready = target <= duration;
        SetReady {
            ready,
            buffered_until: ready.then_some(duration),
        }
    }

    pub(super) fn report(&mut self) -> AudioReport {
        *self.reports.read()
    }

    pub(super) async fn finish(self) -> AppResult<(AudioSummary, StreamEvents)> {
        self.state.closing.store(true, Ordering::Release);
        drop(self.stream);
        let final_report = self.final_report.await?;
        // An audio backend may deliver errors from a separate listener.
        let events = self.final_events.await?;
        if self.state.failed.load(Ordering::Relaxed) {
            return Err("audio output or resampling failed".into());
        }
        Ok((final_report, events))
    }
}

fn output_buffer_size(
    sample_rate: u32,
    supported: SupportedBufferSize,
    requested: Option<NonZeroU32>,
) -> AppResult<BufferSize> {
    let millis = requested.map_or(10, NonZeroU32::get);
    let frames = (u64::from(sample_rate) * u64::from(millis) / 1_000).max(1);
    let frames = match supported {
        SupportedBufferSize::Range { min, max } => frames.clamp(u64::from(min), u64::from(max)),
        SupportedBufferSize::Unknown if requested.is_none() => return Ok(BufferSize::Default),
        SupportedBufferSize::Unknown => frames,
    };
    Ok(BufferSize::Fixed(u32::try_from(frames).map_err(
        |_| "requested output buffer exceeds the frame limit",
    )?))
}

struct Callback {
    clock: MonotonicClock,
    output_offset_ns: i64,
    updates: Output<Option<PlaybackSchedule>>,
    reports: Input<AudioReport>,
    state: Arc<StreamState>,
    timing: CallbackTiming,
    renderer: Renderer,
    // Field order ensures the renderer releases its PCM reference before notifying Audio.
    final_report: FinalAudioReport,
}

impl Callback {
    fn open<T>(
        mut self,
        device: &Device,
        config: StreamConfig,
    ) -> Result<(Stream, oneshot::Receiver<StreamEvents>), cpal::Error>
    where
        T: SizedSample + FromSample<f32>,
    {
        let channels = usize::from(config.channels);
        let (complete, final_events) = oneshot::channel();
        let mut errors = StreamErrors {
            state: Arc::clone(&self.state),
            events: StreamEvents::default(),
            final_events: Some(complete),
        };
        let stream = device.build_output_stream(
            config,
            move |out: &mut [T], info| self.render(out, channels, info),
            move |error| errors.record(error.kind()),
            None,
        )?;
        Ok((stream, final_events))
    }

    fn render<T: SizedSample + FromSample<f32>>(
        &mut self,
        out: &mut [T],
        channels: usize,
        info: &OutputCallbackInfo,
    ) {
        let now = self.clock.now_ns();
        let timestamp = info.timestamp();
        let latency = timestamp
            .playback
            .saturating_duration_since(timestamp.callback);
        let playback_at = presentation_time(now, latency, self.output_offset_ns);
        let output = self
            .renderer
            .render(out, channels, playback_at, *self.updates.read());
        match output {
            Ok(measurement) => {
                if measurement.is_some() {
                    self.timing
                        .record(now, out.len() / channels, self.renderer.output_rate);
                } else {
                    self.timing.idle();
                }
                self.reports.write(AudioReport {
                    measurement,
                    resampling: self.renderer.resampling,
                });
            }
            Err(()) => {
                out.fill(T::EQUILIBRIUM);
                self.state.failed.store(true, Ordering::Relaxed);
            }
        }
    }
}

impl Drop for Callback {
    fn drop(&mut self) {
        self.final_report.summary = AudioSummary {
            resampling: self.renderer.resampling,
            timing: std::mem::take(&mut self.timing),
        };
    }
}

fn presentation_time(now: u64, reported_delay: Duration, offset_ns: i64) -> u64 {
    let delay = u64::try_from(reported_delay.as_nanos()).unwrap_or(u64::MAX);
    // Presentation cannot precede the callback supplying the frame.
    now.saturating_add(delay.saturating_add_signed(offset_ns))
}

struct Renderer {
    pcm: Arc<Pcm>,
    output_rate: u32,
    active: Option<Rev>,
    drift: DriftController,
    next_drift_at: u64,
    nominal_speed: f64,
    target_slew: f64,
    slew: f64,
    resampling: ResamplingStats,
    resamplers: Vec<Async<f32>>,
    band: usize,
    normal_ratio: f64,
    input: Vec<f32>,
    output: Vec<f32>,
    next_input_frame: usize,
    output_offset: usize,
    discard_frames: usize,
    source_frame: f64,
    source_step: f64,
}

impl Renderer {
    fn new(pcm: Arc<Pcm>, output_rate: u32) -> AppResult<Self> {
        let normal_ratio = f64::from(output_rate) / f64::from(pcm.rate);
        let mut resamplers = Vec::with_capacity(SPEED_BANDS.len());
        let mut max_frames = 0;
        for upper in SPEED_BANDS {
            let fast = upper > 1.0;
            let resampler = Async::new_sinc(
                normal_ratio / if fast { upper + 0.005 } else { 1.0 },
                // Include ±0.005 drift correction at both ends of the band.
                if fast { 1.3 } else { 4.1 },
                &SincInterpolationParameters {
                    sinc_len: if fast { 128 } else { 64 },
                    f_cutoff: None,
                    oversampling_factor: 128,
                    interpolation: SincInterpolationType::Linear,
                    window: WindowFunction::BlackmanHarris2,
                },
                BLOCK_FRAMES,
                pcm.channels,
                FixedAsync::Output,
            )?;
            max_frames = max_frames.max(resampler.input_frames_max());
            resamplers.push(resampler);
        }
        let input = vec![0.0; max_frames * pcm.channels];
        let output = vec![0.0; BLOCK_FRAMES * pcm.channels];
        Ok(Self {
            pcm,
            output_rate,
            active: None,
            drift: DriftController::new(DriftThresholds::AUDIO),
            next_drift_at: 0,
            nominal_speed: 1.0,
            target_slew: 0.0,
            slew: 0.0,
            resampling: ResamplingStats::default(),
            resamplers,
            band: 0,
            normal_ratio,
            input,
            output,
            next_input_frame: 0,
            output_offset: BLOCK_FRAMES,
            discard_frames: 0,
            source_frame: 0.0,
            source_step: 0.0,
        })
    }

    fn restart(&mut self, at: PosMs, rate: Rate) -> Result<(), ()> {
        let frame = self.pcm.frame_at(at);
        self.nominal_speed = f64::from(rate.as_micros()) / f64::from(Rate::SCALE);
        self.band = SPEED_BANDS.partition_point(|upper| *upper < self.nominal_speed);
        let resampler = &mut self.resamplers[self.band];
        resampler.reset();
        // Reset restores the original ratio. Apply the new nominal rate
        // immediately so the filter delay and first block use the same speed.
        resampler
            .set_resample_ratio(self.normal_ratio / self.nominal_speed, false)
            .map_err(|_| ())?;
        self.next_input_frame = frame as usize;
        self.output_offset = BLOCK_FRAMES;
        self.discard_frames = resampler.output_delay();
        self.source_frame = f64::from(frame);
        self.slew = 0.0;
        self.target_slew = 0.0;
        Ok(())
    }

    fn render<T: SizedSample + FromSample<f32>>(
        &mut self,
        out: &mut [T],
        channels: usize,
        playback_at: u64,
        schedule: Option<PlaybackSchedule>,
    ) -> Result<Option<DriftMeasurement>, ()> {
        out.fill(T::EQUILIBRIUM);
        let Some(schedule) = schedule else {
            self.active = None;
            return Ok(None);
        };
        let frames = out.len() / channels;
        let split = schedule.transition_at().map_or(frames, |time| {
            let delay = time.saturating_sub(playback_at);
            let frames_until = delay
                .saturating_mul(u64::from(self.output_rate))
                .div_ceil(NANOS_PER_SECOND);
            usize::try_from(frames_until)
                .unwrap_or(usize::MAX)
                .min(frames)
        });
        let (before, after) = out.split_at_mut(split * channels);
        let mut measurement = None;
        if !before.is_empty() {
            measurement =
                self.render_segment(before, channels, playback_at, schedule.at(playback_at))?;
        }
        if !after.is_empty() {
            let at = playback_at
                .saturating_add(split as u64 * NANOS_PER_SECOND / u64::from(self.output_rate));
            measurement = self.render_segment(after, channels, at, schedule.at(at))?;
        }
        Ok(measurement)
    }

    fn render_segment<T: SizedSample + FromSample<f32>>(
        &mut self,
        out: &mut [T],
        channels: usize,
        playback_at_ns: u64,
        point: Option<PlaybackPoint>,
    ) -> Result<Option<DriftMeasurement>, ()> {
        let Some(point) = point.filter(|point| point.state == PlaybackState::Playing) else {
            self.active = None;
            return Ok(None);
        };
        let rate = point.timeline.rate;
        if rate.is_stopped() || !rate.is_valid_playback() {
            return Err(());
        }
        if self.active != Some(point.timeline.rev) {
            self.restart(point.position, rate)?;
            self.active = Some(point.timeline.rev);
            self.drift = DriftController::new(DriftThresholds::AUDIO);
            self.next_drift_at = playback_at_ns.saturating_add(DRIFT_INTERVAL_NS);
        }
        if self.source_frame >= f64::from(self.pcm.frames) {
            return Ok(None);
        }
        if playback_at_ns >= self.next_drift_at {
            self.next_drift_at = playback_at_ns.saturating_add(DRIFT_INTERVAL_NS);
            match self
                .drift
                .update(point.state, self.rendered_position(), point.position)
            {
                Correction::None => self.target_slew = 0.0,
                Correction::Slew { rate_delta_micros } => {
                    self.target_slew = f64::from(rate_delta_micros) / f64::from(Rate::SCALE);
                }
                Correction::Seek { expected_pos } => {
                    self.restart(expected_pos, rate)?;
                    self.drift.finish_seek();
                }
            }
        }
        let measurement = DriftMeasurement {
            rendered: self.rendered_position(),
            expected: point.position,
            playback_at_ns,
            timeline_rev: point.timeline.rev,
        };
        self.write_audio(out, channels)?;
        Ok(Some(measurement))
    }

    #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
    fn rendered_position(&self) -> PosMs {
        // The cursor is nonnegative and derives from the bounded PCM frame count.
        PosMs((self.source_frame * 1000.0 / f64::from(self.pcm.rate)) as u64)
    }

    fn write_audio<T: SizedSample + FromSample<f32>>(
        &mut self,
        out: &mut [T],
        channels: usize,
    ) -> Result<(), ()> {
        for frame in out.chunks_exact_mut(channels) {
            if self.source_frame >= f64::from(self.pcm.frames) {
                break;
            }
            while self.output_offset == BLOCK_FRAMES {
                self.refill()?;
            }
            let offset = self.output_offset * self.pcm.channels;
            let left = self.output[offset];
            let right = self.output[offset + self.pcm.channels - 1];
            if let [mono] = frame {
                *mono = T::from_sample(((left + right) * 0.5).clamp(-1.0, 1.0));
            } else {
                frame[0] = T::from_sample(left.clamp(-1.0, 1.0));
                frame[1] = T::from_sample(right.clamp(-1.0, 1.0));
            }
            self.output_offset += 1;
            self.source_frame += self.source_step;
        }
        Ok(())
    }

    fn refill(&mut self) -> Result<(), ()> {
        let from_slew = self.slew;
        // Ramp across the full ±0.5% range in at least 100 ms.
        let max_step = 0.1 * f64::from(u32::try_from(BLOCK_FRAMES).map_err(|_| ())?)
            / f64::from(self.output_rate);
        self.slew += (self.target_slew - self.slew).clamp(-max_step, max_step);
        let resampler = &mut self.resamplers[self.band];
        resampler
            .set_resample_ratio(self.normal_ratio / (self.nominal_speed + self.slew), true)
            .map_err(|_| ())?;
        let frames = resampler.input_frames_next();
        let first = self.next_input_frame * self.pcm.channels;
        let last = first
            .saturating_add(frames * self.pcm.channels)
            .min(self.pcm.samples.len());
        let samples = &self.pcm.samples[first..last];
        self.input[..samples.len()].copy_from_slice(samples);
        self.input[samples.len()..frames * self.pcm.channels].fill(0.0);
        self.next_input_frame = last / self.pcm.channels;
        let input =
            InterleavedSlice::new(&self.input, self.pcm.channels, frames).map_err(|_| ())?;
        let mut output =
            InterleavedSlice::new_mut(&mut self.output, self.pcm.channels, BLOCK_FRAMES)
                .map_err(|_| ())?;
        resampler
            .process_into_buffer(&input, &mut output, None)
            .map_err(|_| ())?;
        // Rubato ramps between these speeds, so both endpoints bound the block.
        self.resampling.record(from_slew, self.slew);
        self.output_offset = self.discard_frames.min(BLOCK_FRAMES);
        self.discard_frames -= self.output_offset;
        self.source_step = (self.nominal_speed + (from_slew + self.slew) * 0.5)
            * f64::from(self.pcm.rate)
            / f64::from(self.output_rate);
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use lmp_core::message::{Fingerprint, Timeline};
    use lmp_core::time::HostTime;

    #[test]
    fn output_buffer_converts_duration_to_frames_within_the_device_range() -> AppResult {
        let range = SupportedBufferSize::Range {
            min: 128,
            max: 2_048,
        };
        assert_eq!(
            output_buffer_size(48_000, range, None)?,
            BufferSize::Fixed(480)
        );
        assert_eq!(
            output_buffer_size(48_000, range, NonZeroU32::new(25))?,
            BufferSize::Fixed(1_200)
        );
        assert_eq!(
            output_buffer_size(48_000, range, NonZeroU32::new(1))?,
            BufferSize::Fixed(128)
        );
        assert_eq!(
            output_buffer_size(48_000, range, NonZeroU32::new(100))?,
            BufferSize::Fixed(2_048)
        );
        let unknown = SupportedBufferSize::Unknown;
        assert_eq!(
            output_buffer_size(48_000, unknown, None)?,
            BufferSize::Default
        );
        assert_eq!(
            output_buffer_size(48_000, unknown, NonZeroU32::new(25))?,
            BufferSize::Fixed(1_200)
        );
        assert!(output_buffer_size(48_000, unknown, NonZeroU32::new(u32::MAX)).is_err());
        Ok(())
    }

    #[test]
    fn calibrated_presentation_time_uses_the_device_prediction_and_signed_offset() {
        let callback = 100_000_000;
        let delay = Duration::from_millis(30);
        assert_eq!(presentation_time(callback, delay, 11_000_000), 141_000_000);
        assert_eq!(presentation_time(callback, delay, -11_000_000), 119_000_000);
        assert_eq!(presentation_time(callback, delay, -33_000_000), callback);
        assert_eq!(presentation_time(u64::MAX, delay, 11_000_000), u64::MAX);
    }

    #[test]
    fn playback_timing_subtracts_the_previous_buffer_and_skips_idle_intervals() {
        let mut timing = CallbackTiming::default();
        timing.record(1_000_000_000, 240, 48_000);
        timing.record(1_005_000_000, 480, 48_000);
        timing.record(1_023_000_000, 120, 48_000);
        timing.idle();
        timing.record(30_000_000_000, 256, 48_000);

        assert_eq!(timing.callbacks, 4);
        assert_eq!(timing.max_excess_ns, 8_000_000);
        assert_eq!(timing.max_excess_at_ns, 1_023_000_000);
    }

    #[test]
    fn output_xruns_are_reported_and_disconnect_during_playback_is_fatal() {
        let (complete, mut final_events) = oneshot::channel();
        let state = Arc::new(StreamState::default());
        let mut errors = StreamErrors {
            state: Arc::clone(&state),
            events: StreamEvents::default(),
            final_events: Some(complete),
        };
        errors.record(cpal::ErrorKind::Xrun);
        errors.record(cpal::ErrorKind::Xrun);
        assert!(!state.failed.load(Ordering::Relaxed));

        errors.record(cpal::ErrorKind::DeviceNotAvailable);
        state.closing.store(true, Ordering::Release);
        errors.record(cpal::ErrorKind::DeviceNotAvailable);
        assert!(state.failed.load(Ordering::Relaxed));
        assert!(matches!(
            final_events.try_recv(),
            Err(oneshot::error::TryRecvError::Empty)
        ));
        drop(errors);
        assert_eq!(
            final_events.try_recv().ok().map(|events| events.xruns),
            Some(2)
        );
    }

    #[test]
    fn denial_of_realtime_scheduling_allows_playback() {
        let (complete, mut final_events) = oneshot::channel();
        let state = Arc::new(StreamState::default());
        let mut errors = StreamErrors {
            state: Arc::clone(&state),
            events: StreamEvents::default(),
            final_events: Some(complete),
        };
        errors.record(cpal::ErrorKind::RealtimeDenied);
        assert!(!state.failed.load(Ordering::Relaxed));
        drop(errors);
        assert_eq!(
            final_events
                .try_recv()
                .ok()
                .map(|events| events.realtime_denied),
            Some(true)
        );
    }

    #[test]
    fn closing_a_stream_allows_its_device_disconnect() {
        let state = Arc::new(StreamState::default());
        state.closing.store(true, Ordering::Release);
        let mut errors = StreamErrors {
            state: Arc::clone(&state),
            events: StreamEvents::default(),
            final_events: None,
        };
        errors.record(cpal::ErrorKind::DeviceNotAvailable);
        assert!(!state.failed.load(Ordering::Relaxed));

        errors.record(cpal::ErrorKind::StreamInvalidated);
        assert!(state.failed.load(Ordering::Relaxed));
    }

    fn fixture() -> Arc<Pcm> {
        let mut samples = vec![-0.25; 22_050];
        samples.resize(44_100, 0.25);
        Arc::new(Pcm {
            samples,
            channels: 1,
            rate: 44_100,
            frames: 44_100,
            fingerprint: Fingerprint {
                algorithm: "sha256".into(),
                value: vec![],
            },
        })
    }

    fn point(rev: u64, state: PlaybackState, at_ms: u64) -> PlaybackPoint {
        PlaybackPoint {
            timeline: Timeline {
                base_host_time: HostTime(0),
                base_pos_ms: PosMs(at_ms),
                rate: if state == PlaybackState::Playing {
                    Rate::NORMAL
                } else {
                    Rate::ZERO
                },
                rev: Rev(rev),
            },
            state,
            position: PosMs(at_ms),
        }
    }

    #[test]
    fn fast_playback_filters_folded_tones_and_restores_the_normal_passband() -> AppResult {
        // At 48 kHz, speeding an 8 kHz tone up to 4x would fold 32 kHz
        // back to 16 kHz. A 1 kHz tone must remain audible at the same speed.
        for (period, should_filter) in [(6_u16, true), (48, false)] {
            let mut pcm = fixture();
            let samples = Arc::get_mut(&mut pcm).ok_or("shared fixture")?;
            samples.rate = 48_000;
            for (i, sample) in (0_u16..).zip(&mut samples.samples) {
                let phase = f32::from(i % period) / f32::from(period);
                *sample = (phase * std::f32::consts::TAU).sin();
            }
            let mut renderer = Renderer::new(pcm, 48_000)?;
            for (rev, rate) in [(1, Rate(4_000_000)), (2, Rate::NORMAL), (3, Rate(500_000))] {
                let mut current = point(rev, PlaybackState::Playing, 0);
                current.timeline.rate = rate;
                let mut out = [0.0_f32; 2_048];
                renderer
                    .render_segment(&mut out, 1, rev * DRIFT_INTERVAL_NS, Some(current))
                    .map_err(|()| "tone render failed")?;
                let peak = out[256..].iter().map(|v| v.abs()).fold(0.0, f32::max);
                if should_filter && rate == Rate(4_000_000) {
                    assert!(peak < 0.01, "folded tone peak {peak}");
                } else {
                    assert!(peak > 0.8, "passband tone peak {peak} at {rate:?}");
                }
            }
        }
        Ok(())
    }

    #[test]
    fn nominal_rate_changes_align_the_pcm_and_cursor_from_the_first_block() -> AppResult {
        let mut renderer = Renderer::new(fixture(), 48_000)?;
        // The fixture changes sign at 500 ms. Check the actual samples as
        // well as the cursor when switching between both limits and 1x.
        for (rev, rate, start, crossing) in [
            (1, Rate(4_000_000), 460, 480),
            (2, Rate(250_000), 490, 1_920),
            (3, Rate::NORMAL, 480, 960),
        ] {
            let mut current = point(rev, PlaybackState::Playing, start);
            current.timeline.rate = rate;
            let mut out = [0.0_f32; 2_400];
            renderer
                .render_segment(&mut out, 1, rev * DRIFT_INTERVAL_NS, Some(current))
                .map_err(|()| "nominal rate was rejected")?;
            let change = out
                .iter()
                .position(|sample| *sample > 0.1)
                .ok_or("missing PCM transition")?;
            assert!(
                change.abs_diff(crossing) <= 8,
                "{rate:?} changed at frame {change}"
            );
            let speed = f64::from(rate.as_micros()) / f64::from(Rate::SCALE);
            let expected = f64::from(renderer.pcm.frame_at(PosMs(start))) + 2_205.0 * speed;
            assert!((renderer.source_frame - expected).abs() < 1e-6);
            assert!(
                (renderer.resamplers[renderer.band].resample_ratio()
                    - 48_000.0 / (44_100.0 * speed))
                    .abs()
                    < 1e-12
            );
        }
        assert!(renderer.resampling.min_slew.abs() < f64::EPSILON);
        assert!(renderer.resampling.max_slew.abs() < f64::EPSILON);
        Ok(())
    }

    #[test]
    fn nominal_rate_limits_allow_absolute_slew_and_recover_after_a_seek() -> AppResult {
        for (rate, expected, delta, seek) in [
            (Rate(250_000), 0, -0.005, 700),
            (Rate(4_000_000), 430, 0.005, 100),
        ] {
            let mut renderer = Renderer::new(fixture(), 48_000)?;
            let mut current = point(1, PlaybackState::Playing, 0);
            current.timeline.rate = rate;
            let mut out = [0.0_f32; 4_800];
            renderer
                .render_segment(&mut out, 1, 0, Some(current))
                .map_err(|()| "initial nominal rate failed")?;
            current.position = PosMs(expected);
            renderer
                .render_segment(&mut out, 1, DRIFT_INTERVAL_NS, Some(current))
                .map_err(|()| "slew at nominal limit failed")?;
            let speed = f64::from(rate.as_micros()) / f64::from(Rate::SCALE);
            let actual_speed =
                48_000.0 / (44_100.0 * renderer.resamplers[renderer.band].resample_ratio());
            assert!((actual_speed - speed - delta).abs() < 1e-12);
            assert!((renderer.source_step - (speed + delta) * 44_100.0 / 48_000.0).abs() < 1e-12);
            let stats = renderer.resampling;
            assert!((stats.min_slew - delta.min(0.0)).abs() < 1e-12);
            assert!((stats.max_slew - delta.max(0.0)).abs() < 1e-12);

            current.position = PosMs(seek);
            let result = renderer
                .render_segment(&mut out, 1, 2 * DRIFT_INTERVAL_NS, Some(current))
                .map_err(|()| "seek at nominal limit failed")?;
            assert_eq!(result.map(|sample| sample.rendered), Some(PosMs(seek)));
            assert!(
                (renderer.resamplers[renderer.band].resample_ratio()
                    - 48_000.0 / (44_100.0 * speed))
                    .abs()
                    < 1e-12
            );
            let expected = f64::from(renderer.pcm.frame_at(PosMs(seek))) + 4_410.0 * speed;
            assert!((renderer.source_frame - expected).abs() < 1e-6);
        }
        Ok(())
    }

    #[test]
    fn seek_discards_resampler_history_and_tracks_source_position() -> AppResult {
        let mut renderer = Renderer::new(fixture(), 48_000)?;
        let mut out = [0.0_f32; 960];
        renderer
            .render_segment(&mut out, 2, 0, Some(point(1, PlaybackState::Playing, 0)))
            .map_err(|()| "initial resampling failed")?;
        assert!(out[100..].iter().all(|value| *value < -0.2));
        assert!(renderer.rendered_position().0.abs_diff(10) <= 1);

        renderer
            .render::<f32>(&mut out, 2, 50_000_000, None)
            .map_err(|()| "silencing failed")?;
        assert!(out.iter().all(|value| value.abs() < f32::EPSILON));
        let resumed = point(3, PlaybackState::Playing, 750);
        renderer
            .render_segment(&mut out, 2, 100_000_000, Some(resumed))
            .map_err(|()| "seek resampling failed")?;
        assert!(out[100..].iter().all(|value| *value > 0.2));
        assert!(renderer.rendered_position().0.abs_diff(760) <= 1);
        Ok(())
    }

    #[test]
    fn drift_slows_ahead_audio_and_reseeks_a_large_error() -> AppResult {
        let mut renderer = Renderer::new(fixture(), 48_000)?;
        let mut out = vec![0.0_f32; 4_800];
        renderer
            .render_segment(&mut out, 1, 0, Some(point(1, PlaybackState::Playing, 0)))
            .map_err(|()| "initial resampling failed")?;
        renderer
            .render_segment(
                &mut out,
                1,
                DRIFT_INTERVAL_NS,
                Some(point(1, PlaybackState::Playing, 92)),
            )
            .map_err(|()| "slew resampling failed")?;
        assert!((-0.005..0.0).contains(&renderer.slew));

        let result = renderer
            .render_segment(
                &mut out,
                1,
                DRIFT_INTERVAL_NS * 2,
                Some(point(1, PlaybackState::Playing, 750)),
            )
            .map_err(|()| "hard seek resampling failed")?;
        assert_eq!(result.map(|sample| sample.rendered), Some(PosMs(750)));
        assert!(out[100..].iter().all(|value| *value > 0.2));
        Ok(())
    }

    #[test]
    fn resampling_reverses_full_slew_gradually_with_continuous_output() -> AppResult {
        let mut renderer = Renderer::new(fixture(), 48_000)?;
        let mut out = [0.0_f32; BLOCK_FRAMES];
        renderer
            .restart(PosMs(600), Rate::NORMAL)
            .map_err(|()| "restart failed")?;
        renderer.target_slew = -0.005;
        for _ in 0..10 {
            renderer
                .write_audio(&mut out, 1)
                .map_err(|()| "initial slew failed")?;
        }
        assert!((renderer.slew + 0.005).abs() < f64::EPSILON);

        renderer.target_slew = 0.005;
        let nominal_source_frames = 256.0 * 44_100.0 / 48_000.0;
        for block in 0..21 {
            let before = renderer.source_frame;
            renderer
                .write_audio(&mut out, 1)
                .map_err(|()| "slew reversal failed")?;
            let delta = renderer.source_frame - before;
            assert!(
                (nominal_source_frames * 0.995 - 1e-6..=nominal_source_frames * 1.005 + 1e-6)
                    .contains(&delta)
            );
            assert!(out.iter().all(|value| (0.24..0.26).contains(value)));
            if block < 18 {
                assert!(renderer.slew < 0.005);
            }
        }
        assert!((renderer.slew - 0.005).abs() < f64::EPSILON);

        let measured = renderer.resampling;
        assert!(measured.blocks >= 31);
        assert!((measured.min_slew + 0.005).abs() < f64::EPSILON);
        assert!((measured.max_slew - 0.005).abs() < f64::EPSILON);

        renderer
            .restart(PosMs(600), Rate::NORMAL)
            .map_err(|()| "restart failed")?;
        renderer
            .write_audio(&mut out, 1)
            .map_err(|()| "resampling after seek failed")?;
        assert!(renderer.resampling.blocks > measured.blocks);
        assert!((renderer.resampling.min_slew - measured.min_slew).abs() < f64::EPSILON);
        assert!((renderer.resampling.max_slew - measured.max_slew).abs() < f64::EPSILON);
        Ok(())
    }

    #[tokio::test]
    async fn final_resampling_stats_arrive_when_the_callback_is_dropped() -> AppResult {
        let (_schedule, updates) = triple_buffer(&None);
        let (reports, _reader) = triple_buffer(&AudioReport::default());
        let (complete, mut final_report) = oneshot::channel();
        let mut callback = Callback {
            clock: MonotonicClock::new(),
            output_offset_ns: 0,
            updates,
            reports,
            state: Arc::new(StreamState::default()),
            timing: CallbackTiming::default(),
            renderer: Renderer::new(fixture(), 48_000)?,
            final_report: FinalAudioReport::new(complete),
        };
        callback
            .renderer
            .restart(PosMs(600), Rate::NORMAL)
            .map_err(|()| "restart failed")?;
        callback
            .renderer
            .write_audio(&mut [0.0_f32; BLOCK_FRAMES], 1)
            .map_err(|()| "resampling failed")?;
        let blocks = callback.renderer.resampling.blocks;
        assert!(blocks > 0);
        assert!(matches!(
            final_report.try_recv(),
            Err(oneshot::error::TryRecvError::Empty)
        ));
        drop(callback);
        assert_eq!(final_report.await?.resampling.blocks, blocks);
        Ok(())
    }
}
