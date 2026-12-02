//! Local PCM playback for the control-only LAN demo.

use std::fs::File;
use std::io::{Cursor, Read as _};
use std::path::Path;
use std::sync::{
    Arc,
    atomic::{AtomicBool, Ordering},
};

use audioadapter_buffers::direct::InterleavedSlice;
use cpal::traits::{DeviceTrait as _, HostTrait as _, StreamTrait as _};
use cpal::{Device, FromSample, SampleFormat, SizedSample, Stream, StreamConfig};
use lmp_client::quic::QuicSession;
use lmp_client::timeline::{PlaybackPoint, PlaybackSchedule};
use lmp_core::clock::MonotonicClock;
use lmp_core::drift::{Correction, DriftController, DriftThresholds};
use lmp_core::message::{Content, Fingerprint, PlaybackState, SetReady};
use lmp_core::time::{PosMs, Rate, Rev};
use ring::digest::{SHA256, digest};
use rubato::{
    Adjustable as _, Async, FixedAsync, Resampler as _, SincInterpolationParameters,
    SincInterpolationType, WindowFunction,
};
use triple_buffer::{Input, Output, triple_buffer};

use crate::AppResult;

const MAX_WAV_BYTES: u64 = 256 * 1024 * 1024;
const BLOCK_FRAMES: usize = 256;
const NANOS_PER_SECOND: u64 = 1_000_000_000;
const DRIFT_INTERVAL_NS: u64 = 100_000_000;

pub(super) struct Wav {
    samples: Vec<i16>,
    channels: usize,
    rate: u32,
    frames: u32,
    fingerprint: Fingerprint,
}

impl Wav {
    pub(super) fn load(path: &Path) -> AppResult<Self> {
        let file = File::open(path)?;
        let mut bytes = Vec::new();
        file.take(MAX_WAV_BYTES + 1).read_to_end(&mut bytes)?;
        if u64::try_from(bytes.len())? > MAX_WAV_BYTES {
            return Err("WAV exceeds the 256 MiB preload limit".into());
        }
        let mut wav = hound::WavReader::new(Cursor::new(&bytes))?;
        let spec = wav.spec();
        if !matches!(spec.channels, 1 | 2)
            || spec.bits_per_sample != 16
            || spec.sample_format != hound::SampleFormat::Int
            || !(8_000..=192_000).contains(&spec.sample_rate)
        {
            return Err("expected 16-bit mono or stereo PCM WAV at 8–192 kHz".into());
        }
        let frames = wav.duration();
        if frames == 0 || u64::from(wav.len()) * 2 > u64::try_from(bytes.len())? {
            return Err("WAV has an empty or truncated sample chunk".into());
        }
        Ok(Self {
            samples: wav.samples().collect::<Result<_, _>>()?,
            channels: usize::from(spec.channels),
            rate: spec.sample_rate,
            frames,
            fingerprint: Fingerprint {
                algorithm: "sha256".into(),
                value: digest(&SHA256, &bytes).as_ref().to_vec(),
            },
        })
    }

    fn duration(&self) -> PosMs {
        PosMs(u64::from(self.frames) * 1000 / u64::from(self.rate))
    }

    fn frame_at(&self, position: PosMs) -> u32 {
        let frame = position.0.saturating_mul(u64::from(self.rate)) / 1000;
        u32::try_from(frame).unwrap_or(u32::MAX).min(self.frames)
    }
}

#[derive(Clone, Copy, Debug)]
pub(super) struct Measurement {
    pub(super) rendered: PosMs,
    pub(super) expected: PosMs,
    pub(super) playback_at_ns: u64,
}

pub(super) struct Audio {
    _stream: Stream,
    schedule: Input<Option<PlaybackSchedule>>,
    measurements: Output<Option<Measurement>>,
    failed: Arc<AtomicBool>,
    fingerprint: Fingerprint,
    duration: PosMs,
}

impl Audio {
    pub(super) fn open(wav: Wav, clock: MonotonicClock) -> AppResult<Self> {
        let device = cpal::default_host()
            .default_output_device()
            .ok_or("no default audio output device")?;
        let supported = device.default_output_config()?;
        let mut config = supported.config();
        if let cpal::SupportedBufferSize::Range { min, max } = *supported.buffer_size() {
            config.buffer_size =
                cpal::BufferSize::Fixed((config.sample_rate / 100).clamp(min, max));
        }
        let (schedule, updates) = triple_buffer(&None);
        let (reports, measurements) = triple_buffer(&None);
        let failed = Arc::new(AtomicBool::new(false));
        let fingerprint = wav.fingerprint.clone();
        let duration = wav.duration();
        let renderer = Renderer::new(wav, config.sample_rate)?;
        let callback = Callback {
            clock,
            updates,
            reports,
            failed: Arc::clone(&failed),
            renderer,
        };
        let stream = match supported.sample_format() {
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
            _stream: stream,
            schedule,
            measurements,
            failed,
            fingerprint,
            duration,
        })
    }

    pub(super) fn track(&self, id: String) -> Content {
        Content {
            provider: "local".into(),
            id,
            duration_hint: Some(self.duration.0),
            fingerprint: Some(self.fingerprint.clone()),
        }
    }

    pub(super) fn update(&mut self, session: &QuicSession) -> AppResult<bool> {
        if self.failed.load(Ordering::Relaxed) {
            return Err("audio output or resampling failed".into());
        }
        let matches_track = session
            .snapshot()
            .and_then(|snapshot| snapshot.queue.first())
            .is_some_and(|entry| {
                entry.content.provider == "local"
                    && entry.content.fingerprint.as_ref() == Some(&self.fingerprint)
            });
        self.schedule.write(if matches_track {
            session.playback_schedule()
        } else {
            None
        });
        Ok(matches_track)
    }

    pub(super) fn readiness(&self, target: PosMs) -> SetReady {
        let ready = target <= self.duration;
        SetReady {
            ready,
            buffered_until: ready.then_some(self.duration),
        }
    }

    pub(super) fn measurement(&mut self) -> Option<Measurement> {
        *self.measurements.read()
    }
}

struct Callback {
    clock: MonotonicClock,
    updates: Output<Option<PlaybackSchedule>>,
    reports: Input<Option<Measurement>>,
    failed: Arc<AtomicBool>,
    renderer: Renderer,
}

impl Callback {
    fn open<T>(mut self, device: &Device, config: StreamConfig) -> Result<Stream, cpal::Error>
    where
        T: SizedSample + FromSample<f32>,
    {
        let channels = usize::from(config.channels);
        let stream_failed = Arc::clone(&self.failed);
        device.build_output_stream(
            config,
            move |out: &mut [T], info| {
                let now = self.clock.now_ns();
                let timestamp = info.timestamp();
                let latency = timestamp
                    .playback
                    .saturating_duration_since(timestamp.callback);
                let playback_at =
                    now.saturating_add(u64::try_from(latency.as_nanos()).unwrap_or(u64::MAX));
                let output = self
                    .renderer
                    .render(out, channels, playback_at, *self.updates.read());
                match output {
                    Ok(measurement) => self.reports.write(measurement),
                    Err(()) => {
                        out.fill(T::EQUILIBRIUM);
                        self.failed.store(true, Ordering::Relaxed);
                    }
                }
            },
            move |error| {
                if error.kind() != cpal::ErrorKind::Xrun {
                    stream_failed.store(true, Ordering::Relaxed);
                }
            },
            None,
        )
    }
}

struct Renderer {
    wav: Wav,
    output_rate: u32,
    active: Option<Rev>,
    drift: DriftController,
    next_drift_at: u64,
    target_speed: f64,
    speed: f64,
    resampler: Async<f32>,
    input: Vec<f32>,
    output: Vec<f32>,
    next_input_frame: usize,
    output_offset: usize,
    discard_frames: usize,
    source_frame: f64,
    source_step: f64,
}

impl Renderer {
    fn new(wav: Wav, output_rate: u32) -> AppResult<Self> {
        let resampler = Async::new_sinc(
            f64::from(output_rate) / f64::from(wav.rate),
            1.006,
            &SincInterpolationParameters {
                sinc_len: 64,
                f_cutoff: None,
                oversampling_factor: 128,
                interpolation: SincInterpolationType::Linear,
                window: WindowFunction::BlackmanHarris2,
            },
            BLOCK_FRAMES,
            wav.channels,
            FixedAsync::Output,
        )?;
        let input = vec![0.0; resampler.input_frames_max() * wav.channels];
        let output = vec![0.0; resampler.output_frames_max() * wav.channels];
        Ok(Self {
            wav,
            output_rate,
            active: None,
            drift: DriftController::new(DriftThresholds::AUDIO),
            next_drift_at: 0,
            target_speed: 1.0,
            speed: 1.0,
            resampler,
            input,
            output,
            next_input_frame: 0,
            output_offset: BLOCK_FRAMES,
            discard_frames: 0,
            source_frame: 0.0,
            source_step: 0.0,
        })
    }

    fn restart(&mut self, at: PosMs) {
        let frame = self.wav.frame_at(at);
        self.resampler.reset();
        self.next_input_frame = frame as usize;
        self.output_offset = BLOCK_FRAMES;
        self.discard_frames = self.resampler.output_delay();
        self.source_frame = f64::from(frame);
        self.speed = 1.0;
        self.target_speed = 1.0;
    }

    fn render<T: SizedSample + FromSample<f32>>(
        &mut self,
        out: &mut [T],
        channels: usize,
        playback_at: u64,
        schedule: Option<PlaybackSchedule>,
    ) -> Result<Option<Measurement>, ()> {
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
    ) -> Result<Option<Measurement>, ()> {
        let Some(point) = point.filter(|point| point.state == PlaybackState::Playing) else {
            self.active = None;
            return Ok(None);
        };
        if point.timeline.rate != Rate::NORMAL {
            return Err(());
        }
        if self.active != Some(point.timeline.rev) {
            self.restart(point.position);
            self.active = Some(point.timeline.rev);
            self.drift = DriftController::new(DriftThresholds::AUDIO);
            self.next_drift_at = playback_at_ns.saturating_add(DRIFT_INTERVAL_NS);
        }
        if self.source_frame >= f64::from(self.wav.frames) {
            return Ok(None);
        }
        if playback_at_ns >= self.next_drift_at {
            self.next_drift_at = playback_at_ns.saturating_add(DRIFT_INTERVAL_NS);
            match self
                .drift
                .update(point.state, self.rendered_position(), point.position)
            {
                Correction::None => self.target_speed = 1.0,
                Correction::Slew { rate_delta_micros } => {
                    self.target_speed = 1.0 + f64::from(rate_delta_micros) / f64::from(Rate::SCALE);
                }
                Correction::Seek { expected_pos } => {
                    self.restart(expected_pos);
                    self.drift.finish_seek();
                }
            }
        }
        let measurement = Measurement {
            rendered: self.rendered_position(),
            expected: point.position,
            playback_at_ns,
        };
        self.write_audio(out, channels)?;
        Ok(Some(measurement))
    }

    #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
    fn rendered_position(&self) -> PosMs {
        // The cursor is nonnegative and derives from the bounded WAV frame count.
        PosMs((self.source_frame * 1000.0 / f64::from(self.wav.rate)) as u64)
    }

    fn write_audio<T: SizedSample + FromSample<f32>>(
        &mut self,
        out: &mut [T],
        channels: usize,
    ) -> Result<(), ()> {
        for frame in out.chunks_exact_mut(channels) {
            if self.source_frame >= f64::from(self.wav.frames) {
                break;
            }
            while self.output_offset == BLOCK_FRAMES {
                self.refill()?;
            }
            let offset = self.output_offset * self.wav.channels;
            let left = self.output[offset];
            let right = self.output[offset + self.wav.channels - 1];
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
        let from_speed = self.speed;
        // Ramp across the full ±0.5% range in at least 100 ms.
        let max_step = 0.1 * f64::from(u32::try_from(BLOCK_FRAMES).map_err(|_| ())?)
            / f64::from(self.output_rate);
        self.speed += (self.target_speed - self.speed).clamp(-max_step, max_step);
        self.resampler
            .set_resample_ratio_relative(self.speed.recip(), true)
            .map_err(|_| ())?;
        let frames = self.resampler.input_frames_next();
        let first = self.next_input_frame * self.wav.channels;
        let last = first
            .saturating_add(frames * self.wav.channels)
            .min(self.wav.samples.len());
        let samples = &self.wav.samples[first..last];
        for (out, sample) in self.input.iter_mut().zip(samples) {
            *out = f32::from(*sample) / 32768.0;
        }
        self.input[samples.len()..frames * self.wav.channels].fill(0.0);
        self.next_input_frame = last / self.wav.channels;
        let input =
            InterleavedSlice::new(&self.input, self.wav.channels, frames).map_err(|_| ())?;
        let mut output =
            InterleavedSlice::new_mut(&mut self.output, self.wav.channels, BLOCK_FRAMES)
                .map_err(|_| ())?;
        self.resampler
            .process_into_buffer(&input, &mut output, None)
            .map_err(|_| ())?;
        self.output_offset = self.discard_frames.min(BLOCK_FRAMES);
        self.discard_frames -= self.output_offset;
        self.source_step = (from_speed + self.speed) * 0.5 * f64::from(self.wav.rate)
            / f64::from(self.output_rate);
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use lmp_core::message::Timeline;
    use lmp_core::time::HostTime;

    fn fixture() -> Wav {
        let mut samples = vec![-8192; 22_050];
        samples.resize(44_100, 8192);
        Wav {
            samples,
            channels: 1,
            rate: 44_100,
            frames: 44_100,
            fingerprint: Fingerprint {
                algorithm: "sha256".into(),
                value: vec![],
            },
        }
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
        assert!((0.995..1.0).contains(&renderer.speed));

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
}
