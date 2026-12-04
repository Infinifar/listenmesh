//! Decode a local file into source-rate, interleaved PCM before joining a room.

use std::fs::File;
use std::io::{Cursor, Read as _};
use std::path::Path;

use lmp_core::message::Fingerprint;
use lmp_core::time::PosMs;
use ring::digest::{SHA256, digest};
use symphonia::core::audio::AudioSpec;
use symphonia::core::codecs::audio::AudioDecoderOptions;
use symphonia::core::formats::{TrackType, probe::Hint};
use symphonia::core::io::MediaSourceStream;
use symphonia::default::{get_codecs, get_probe};

use crate::AppResult;

const MAX_FILE_BYTES: u64 = 256 * 1024 * 1024;
const MAX_PCM_SAMPLES: usize = 512 * 1024 * 1024 / size_of::<f32>();

pub(super) struct Pcm {
    pub(super) samples: Vec<f32>,
    pub(super) channels: usize,
    pub(super) rate: u32,
    pub(super) frames: u32,
    pub(super) fingerprint: Fingerprint,
}

impl Pcm {
    pub(super) fn load(path: &Path) -> AppResult<Self> {
        let mut bytes = Vec::new();
        File::open(path)?
            .take(MAX_FILE_BYTES + 1)
            .read_to_end(&mut bytes)?;
        if u64::try_from(bytes.len())? > MAX_FILE_BYTES {
            return Err("audio file exceeds the 256 MiB preload limit".into());
        }
        let fingerprint = Fingerprint {
            algorithm: "sha256".into(),
            value: digest(&SHA256, &bytes).as_ref().to_vec(),
        };
        if bytes.starts_with(b"RIFF") && bytes.get(8..12) == Some(b"WAVE") {
            Self::from_wav(&bytes, fingerprint)
        } else {
            Self::from_compressed(bytes, fingerprint)
        }
    }

    fn from_wav(bytes: &[u8], fingerprint: Fingerprint) -> AppResult<Self> {
        let mut wav = hound::WavReader::new(Cursor::new(bytes))?;
        let spec = wav.spec();
        if spec.bits_per_sample != 16 || spec.sample_format != hound::SampleFormat::Int {
            return Err("expected 16-bit PCM WAV".into());
        }
        let channels = usize::from(spec.channels);
        validate_signal(channels, spec.sample_rate)?;
        let frames = wav.duration();
        if frames == 0 || u64::from(wav.len()) * 2 > u64::try_from(bytes.len())? {
            return Err("WAV has an empty or truncated sample chunk".into());
        }
        let samples = wav
            .samples::<i16>()
            .map(|sample| sample.map(|value| f32::from(value) / 32768.0))
            .collect::<Result<_, _>>()?;
        Ok(Self {
            samples,
            channels,
            rate: spec.sample_rate,
            frames,
            fingerprint,
        })
    }

    fn from_compressed(bytes: Vec<u8>, fingerprint: Fingerprint) -> AppResult<Self> {
        let source = MediaSourceStream::new(Box::new(Cursor::new(bytes)), Default::default());
        let mut format =
            get_probe().probe(&Hint::new(), source, Default::default(), Default::default())?;
        let track = format
            .default_track(TrackType::Audio)
            .ok_or("file has no audio track")?;
        let track_id = track.id;
        let codec = track
            .codec_params
            .as_ref()
            .and_then(|params| params.audio())
            .ok_or("missing audio codec parameters")?;
        let mut decoder =
            get_codecs().make_audio_decoder(codec, &AudioDecoderOptions::default().verify(true))?;
        let mut samples = Vec::new();
        let mut spec: Option<AudioSpec> = None;
        while let Some(packet) = format.next_packet()? {
            if packet.track_id != track_id {
                continue;
            }
            let audio = decoder.decode(&packet)?;
            let current = audio.spec();
            if let Some(initial) = &spec {
                if initial != current {
                    return Err(
                        "audio channel layout or sample rate changed within the track".into(),
                    );
                }
            } else {
                validate_signal(current.channels().count(), current.rate())?;
                spec = Some(current.clone());
            }
            let start = samples.len();
            let end = start.saturating_add(audio.samples_interleaved());
            if end > MAX_PCM_SAMPLES {
                return Err("decoded audio exceeds the 512 MiB preload limit".into());
            }
            samples.resize(end, 0.0);
            audio.copy_to_slice_interleaved(&mut samples[start..]);
        }
        if decoder.finalize().verify_ok == Some(false) {
            return Err("decoded audio failed integrity verification".into());
        }
        let spec = spec
            .filter(|_| !samples.is_empty())
            .ok_or("audio track has no samples")?;
        let channels = spec.channels().count();
        Ok(Self {
            frames: u32::try_from(samples.len() / channels)?,
            samples,
            channels,
            rate: spec.rate(),
            fingerprint,
        })
    }

    pub(super) fn duration(&self) -> PosMs {
        PosMs(u64::from(self.frames) * 1000 / u64::from(self.rate))
    }

    pub(super) fn frame_at(&self, position: PosMs) -> u32 {
        let frame = position.0.saturating_mul(u64::from(self.rate)) / 1000;
        u32::try_from(frame).unwrap_or(u32::MAX).min(self.frames)
    }
}

fn validate_signal(channels: usize, rate: u32) -> AppResult {
    if !matches!(channels, 1 | 2) || !(8_000..=192_000).contains(&rate) {
        return Err("expected mono or stereo audio at 8–192 kHz".into());
    }
    Ok(())
}
