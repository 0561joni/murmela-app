use std::fs::File;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::process::Command;

use anyhow::{anyhow, Context, Result};
use hound::{SampleFormat, WavSpec, WavWriter};
use sha2::{Digest, Sha256};
use symphonia::core::audio::SampleBuffer;
use symphonia::core::codecs::{DecoderOptions, CODEC_TYPE_NULL};
use symphonia::core::errors::Error as SymphoniaError;
use symphonia::core::formats::FormatOptions;
use symphonia::core::io::MediaSourceStream;
use symphonia::core::meta::MetadataOptions;
use symphonia::core::probe::Hint;
use symphonia::default::{get_codecs, get_probe};
use uuid::Uuid;

pub const TARGET_SAMPLE_RATE_HZ: u32 = 16_000;
pub const TARGET_CHANNELS: u16 = 1;
pub const MAX_AUDIO_FILE_BYTES: u64 = 2 * 1024 * 1024 * 1024;
/// Videos are larger because the picture is skipped; only the audio track is decoded.
pub const MAX_VIDEO_FILE_BYTES: u64 = 20 * 1024 * 1024 * 1024;
pub const MAX_AUDIO_DURATION_MS: i64 = 6 * 60 * 60 * 1000;

/// Audio file extensions accepted for file transcription.
pub const AUDIO_FILE_EXTENSIONS: &[&str] = &["wav", "mp3", "m4a", "opus"];
/// Video containers whose first audio track is extracted and transcribed.
pub const VIDEO_FILE_EXTENSIONS: &[&str] = &["mp4", "mov", "m4v", "mkv", "webm", "avi"];
/// Video containers that macOS (AVFoundation / WebKit) opens natively.
const APPLE_VIDEO_FILE_EXTENSIONS: &[&str] = &["mp4", "mov", "m4v"];

fn lowercase_extension(path: &Path) -> Option<String> {
    path.extension()
        .and_then(|value| value.to_str())
        .map(|value| value.to_ascii_lowercase())
}

pub fn is_video_path(path: &Path) -> bool {
    lowercase_extension(path).is_some_and(|ext| VIDEO_FILE_EXTENSIONS.contains(&ext.as_str()))
}

pub fn is_supported_media_path(path: &Path) -> bool {
    lowercase_extension(path).is_some_and(|ext| {
        AUDIO_FILE_EXTENSIONS.contains(&ext.as_str())
            || VIDEO_FILE_EXTENSIONS.contains(&ext.as_str())
    })
}

/// True when the macOS web view can play the original file directly.
pub fn is_natively_playable_path(path: &Path) -> bool {
    !is_video_path(path)
        || lowercase_extension(path)
            .is_some_and(|ext| APPLE_VIDEO_FILE_EXTENSIONS.contains(&ext.as_str()))
}

#[derive(Debug, Clone)]
pub struct PreparedAudio {
    pub sample_rate_hz: u32,
    pub channels: u16,
    pub samples: Vec<f32>,
}

pub fn decode_audio_file(path: &Path) -> Result<PreparedAudio> {
    validate_audio_file_size(path)?;
    if path
        .extension()
        .and_then(|value| value.to_str())
        .is_some_and(|value| value.eq_ignore_ascii_case("wav"))
    {
        let prepared = decode_wav_file(path)?;
        validate_audio_duration(prepared_duration_ms(&prepared))?;
        return Ok(prepared);
    }

    let prepared = match decode_audio_file_native(path) {
        Ok(prepared) => Ok(prepared),
        Err(native_error) => decode_audio_file_with_fallback(path).with_context(|| {
            format!(
                "native decode failed for {}: {}",
                path.display(),
                native_error
            )
        }),
    }?;
    validate_audio_duration(prepared_duration_ms(&prepared))?;
    Ok(prepared)
}

fn decode_audio_file_native(path: &Path) -> Result<PreparedAudio> {
    let file = File::open(path)
        .with_context(|| format!("failed to open audio file {}", path.display()))?;
    let media_source = MediaSourceStream::new(Box::new(file), Default::default());
    let mut hint = Hint::new();
    if let Some(extension) = path.extension().and_then(|value| value.to_str()) {
        hint.with_extension(extension);
    }

    let probed = get_probe()
        .format(
            &hint,
            media_source,
            &FormatOptions::default(),
            &MetadataOptions::default(),
        )
        .context("failed to probe audio format")?;
    let mut format = probed.format;
    let track = select_audio_track(format.tracks())
        .ok_or_else(|| anyhow!("No supported audio track was found"))?;
    let track_id = track.id;

    let mut decoder = get_codecs()
        .make(&track.codec_params, &DecoderOptions::default())
        .context("failed to create audio decoder")?;
    // AAC inside MP4/MOV often reports no channel layout until the first packet
    // is decoded, so the normalizer is created from the first decoded buffer.
    let mut normalizer: Option<StreamingNormalizer> = None;

    loop {
        let packet = match format.next_packet() {
            Ok(packet) => packet,
            Err(SymphoniaError::IoError(error))
                if error.kind() == std::io::ErrorKind::UnexpectedEof =>
            {
                break;
            }
            Err(SymphoniaError::ResetRequired) => {
                return Err(anyhow!("Audio stream reset is not supported for this file"));
            }
            Err(error) => return Err(error).context("failed to read audio packet"),
        };

        if packet.track_id() != track_id {
            continue;
        }

        let decoded = decoder
            .decode(&packet)
            .with_context(|| format!("failed to decode {}", path.display()))?;

        let spec = *decoded.spec();
        let duration = decoded.capacity() as u64;
        let mut sample_buffer = SampleBuffer::<f32>::new(duration, spec);
        sample_buffer.copy_interleaved_ref(decoded);
        if normalizer.is_none() {
            normalizer = Some(StreamingNormalizer::new(
                spec.rate,
                spec.channels.count() as u16,
            )?);
        }
        if let Some(normalizer) = normalizer.as_mut() {
            normalizer.push(sample_buffer.samples())?;
        }
    }

    normalizer
        .ok_or_else(|| anyhow!("The audio track contains no decodable audio"))?
        .finish()
}

/// Video containers list picture/subtitle tracks too (often first), so pick the
/// first track that carries a codec Symphonia can actually decode.
fn select_audio_track(
    tracks: &[symphonia::core::formats::Track],
) -> Option<&symphonia::core::formats::Track> {
    let codecs = get_codecs();
    tracks.iter().find(|track| {
        track.codec_params.codec != CODEC_TYPE_NULL
            && track.codec_params.sample_rate.is_some()
            && codecs.get_codec(track.codec_params.codec).is_some()
    })
}

fn decode_audio_file_with_fallback(path: &Path) -> Result<PreparedAudio> {
    if is_video_path(path) {
        return decode_video_audio_with_fallback(path);
    }

    if let Ok(prepared) = decode_audio_file_with_afconvert(path) {
        return Ok(prepared);
    }

    decode_audio_file_with_ffmpeg(path)
}

fn decode_video_audio_with_fallback(path: &Path) -> Result<PreparedAudio> {
    let avfoundation_error = if is_natively_playable_path(path) {
        match decode_video_audio_with_avconvert(path) {
            Ok(prepared) => return Ok(prepared),
            Err(error) => Some(error),
        }
    } else {
        None
    };

    if find_command_binary("ffmpeg").is_none() {
        if let Some(error) = avfoundation_error {
            return Err(error);
        }
        let extension = lowercase_extension(path)
            .unwrap_or_default()
            .to_ascii_uppercase();
        return Err(anyhow!(
            "{extension} videos need ffmpeg to extract the audio. Install it with `brew install ffmpeg`, or convert the video to MP4/MOV."
        ));
    }
    decode_audio_file_with_ffmpeg(path)
}

/// Uses macOS AVFoundation (`/usr/bin/avconvert`) to export only the audio
/// track of an MP4/MOV/M4V into a temporary M4A, then decodes that natively.
fn decode_video_audio_with_avconvert(path: &Path) -> Result<PreparedAudio> {
    let avconvert = find_command_binary("avconvert")
        .ok_or_else(|| anyhow!("macOS avconvert is unavailable"))?;
    let temp_m4a = transcoded_temp_path(path, "avconvert", "m4a");
    let output = Command::new(&avconvert)
        .arg("--source")
        .arg(path)
        .arg("--preset")
        .arg("PresetAppleM4A")
        .arg("--output")
        .arg(&temp_m4a)
        .arg("--replace")
        .output()
        .with_context(|| format!("failed to launch avconvert for {}", path.display()))?;

    if !output.status.success() || !temp_m4a.is_file() {
        let stderr = String::from_utf8_lossy(&output.stderr).trim().to_string();
        let stdout = String::from_utf8_lossy(&output.stdout).trim().to_string();
        cleanup_temp_file(&temp_m4a);
        return Err(anyhow!(
            "Could not extract audio from {} (the video may have no audio track): {} {}",
            path.display(),
            stderr,
            stdout
        ));
    }

    let decoded = decode_audio_file_native(&temp_m4a)
        .or_else(|_| decode_audio_file_with_afconvert(&temp_m4a));
    cleanup_temp_file(&temp_m4a);
    decoded
}

fn decode_audio_file_with_afconvert(path: &Path) -> Result<PreparedAudio> {
    let temp_wav = transcoded_temp_wav_path(path, "afconvert");
    let output = Command::new("afconvert")
        .arg(path)
        .arg("-f")
        .arg("WAVE")
        .arg("-d")
        .arg("LEI16@16000")
        .arg("-c")
        .arg("1")
        .arg(&temp_wav)
        .output()
        .with_context(|| format!("failed to launch afconvert for {}", path.display()))?;

    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr).trim().to_string();
        let stdout = String::from_utf8_lossy(&output.stdout).trim().to_string();
        cleanup_temp_file(&temp_wav);
        return Err(anyhow!(
            "afconvert failed for {}: {}{}",
            path.display(),
            stderr,
            if stdout.is_empty() {
                "".to_string()
            } else {
                format!(" {}", stdout)
            }
        ));
    }

    let decoded = decode_wav_file(&temp_wav);
    cleanup_temp_file(&temp_wav);
    decoded
}

fn decode_audio_file_with_ffmpeg(path: &Path) -> Result<PreparedAudio> {
    let temp_wav = transcoded_temp_wav_path(path, "ffmpeg");
    let ffmpeg_binary = find_command_binary("ffmpeg").ok_or_else(|| {
        anyhow!("No fallback audio decoder was found. Install ffmpeg or use WAV/MP3 input.")
    })?;
    let output = Command::new(&ffmpeg_binary)
        .arg("-nostdin")
        .arg("-y")
        .arg("-i")
        .arg(path)
        .arg("-map")
        .arg("0:a:0")
        .arg("-vn")
        .arg("-sn")
        .arg("-dn")
        .arg("-ac")
        .arg("1")
        .arg("-ar")
        .arg("16000")
        .arg("-f")
        .arg("wav")
        .arg(&temp_wav)
        .output()
        .with_context(|| {
            format!(
                "failed to launch {} for {}",
                ffmpeg_binary.display(),
                path.display()
            )
        })?;

    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr).trim().to_string();
        cleanup_temp_file(&temp_wav);
        if stderr.contains("matches no streams") {
            return Err(anyhow!(
                "{} has no audio track to transcribe.",
                path.display()
            ));
        }
        return Err(anyhow!("ffmpeg failed for {}: {}", path.display(), stderr));
    }

    let decoded = decode_wav_file(&temp_wav);
    cleanup_temp_file(&temp_wav);
    decoded
}

fn transcoded_temp_wav_path(path: &Path, tool_name: &str) -> std::path::PathBuf {
    transcoded_temp_path(path, tool_name, "wav")
}

fn transcoded_temp_path(path: &Path, tool_name: &str, extension: &str) -> std::path::PathBuf {
    let file_stem = path
        .file_stem()
        .and_then(|value| value.to_str())
        .unwrap_or("transcode");
    std::env::temp_dir().join(format!(
        "{file_stem}-{tool_name}-{}-{}.{extension}",
        std::process::id(),
        Uuid::new_v4()
    ))
}

fn cleanup_temp_file(path: &Path) {
    let _ = std::fs::remove_file(path);
}

fn find_command_binary(command: &str) -> Option<PathBuf> {
    let direct = PathBuf::from(command);
    if direct.is_absolute() && direct.is_file() {
        return Some(direct);
    }

    let mut candidates = Vec::new();
    if let Some(path_env) = std::env::var_os("PATH") {
        for entry in std::env::split_paths(&path_env) {
            candidates.push(entry.join(command));
        }
    }

    // Apps started from Finder do not inherit the shell's PATH.
    for dir in ["/opt/homebrew/bin", "/usr/local/bin", "/opt/local/bin", "/usr/bin"] {
        candidates.push(PathBuf::from(dir).join(command));
    }

    candidates.into_iter().find(|candidate| candidate.is_file())
}

pub fn decode_wav_file(path: &Path) -> Result<PreparedAudio> {
    let mut reader = hound::WavReader::open(path)
        .with_context(|| format!("failed to read wav file {}", path.display()))?;
    let spec = reader.spec();
    let mut normalizer = StreamingNormalizer::new(spec.sample_rate, spec.channels)?;
    let mut chunk = Vec::with_capacity(8192);
    let mut push = |sample: f32| -> Result<()> {
        chunk.push(sample);
        if chunk.len() == 8192 {
            normalizer.push(&chunk)?;
            chunk.clear();
        }
        Ok(())
    };
    match spec.sample_format {
        SampleFormat::Float => {
            for sample in reader.samples::<f32>() {
                push(sample.context("failed to read float wav samples")?)?;
            }
        }
        SampleFormat::Int => {
            let scale = (1_i64 << spec.bits_per_sample.saturating_sub(1) as u32) as f32;
            for sample in reader.samples::<i32>() {
                push(sample.context("failed to read pcm wav samples")? as f32 / scale)?;
            }
        }
    }
    normalizer.push(&chunk)?;
    normalizer.finish()
}

pub fn normalize_audio(samples: &[f32], sample_rate_hz: u32, channels: u16) -> PreparedAudio {
    let mono = mix_to_mono(samples, sample_rate_hz, channels);
    let resampled = if sample_rate_hz == TARGET_SAMPLE_RATE_HZ || sample_rate_hz == 0 {
        mono.into_iter().map(on_16_bit_grid).collect()
    } else {
        let mut resampler = SincResampler::new(sample_rate_hz);
        for sample in mono {
            resampler.push(sample);
        }
        resampler.finish()
    };
    PreparedAudio {
        sample_rate_hz: TARGET_SAMPLE_RATE_HZ,
        channels: TARGET_CHANNELS,
        samples: resampled,
    }
}

pub fn write_wav(path: &Path, audio: &PreparedAudio) -> Result<()> {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    let spec = WavSpec {
        channels: audio.channels,
        sample_rate: audio.sample_rate_hz,
        bits_per_sample: 16,
        sample_format: SampleFormat::Int,
    };
    let mut writer = WavWriter::create(path, spec)
        .with_context(|| format!("failed to create wav {}", path.display()))?;
    for sample in &audio.samples {
        let clamped = sample.clamp(-1.0, 1.0);
        writer.write_sample((clamped * i16::MAX as f32).round() as i16)?;
    }
    writer.finalize()?;
    Ok(())
}

/// Same rule as the streaming path (`StreamingNormalizer`), so a recording
/// and its live stream get identical samples.
fn mix_to_mono(samples: &[f32], sample_rate_hz: u32, channels: u16) -> Vec<f32> {
    if channels <= 1 {
        return samples.to_vec();
    }
    let mut chooser = ChannelChooser::new(sample_rate_hz, channels as usize);
    samples
        .chunks(channels as usize)
        .map(|frame| chooser.mix(frame))
        .collect()
}

/// One input carries the voice when it is this many times stronger (in
/// energy, about 9 dB) than the others on average: an audio interface with a
/// single microphone plugged in. Averaging would divide that voice by the
/// number of inputs (and mix in whatever the others pick up).
const DOMINANT_CHANNEL_RATIO: f64 = 8.0;

/// The channel that alone carries the signal, if any. Stereo microphones and
/// stereo files have similar channels and keep the average.
fn dominant_channel(energy: &[f64]) -> Option<usize> {
    if energy.len() < 2 {
        return None;
    }
    let (index, &loudest) = energy
        .iter()
        .enumerate()
        .max_by(|a, b| a.1.total_cmp(b.1))?;
    if loudest <= 0.0 {
        return None;
    }
    let others = (energy.iter().sum::<f64>() - loudest) / (energy.len() - 1) as f64;
    (loudest >= others * DOMINANT_CHANNEL_RATIO).then_some(index)
}

fn mix_frame(frame: &[f32], choice: Option<usize>) -> f32 {
    match choice.and_then(|index| frame.get(index)) {
        Some(sample) => *sample,
        None => frame.iter().copied().sum::<f32>() / frame.len().max(1) as f32,
    }
}

/// Picks the channel for a stream: averages until about half a second of
/// sound (not digital silence) has been heard, then keeps one decision.
struct ChannelChooser {
    energy: Vec<f64>,
    heard_frames: usize,
    decide_after: usize,
    choice: Option<Option<usize>>,
}

impl ChannelChooser {
    fn new(rate: u32, channels: usize) -> Self {
        Self {
            energy: vec![0.0; channels],
            heard_frames: 0,
            decide_after: (rate / 2) as usize,
            choice: (channels < 2).then_some(None),
        }
    }

    fn mix(&mut self, frame: &[f32]) -> f32 {
        if let Some(choice) = self.choice {
            return mix_frame(frame, choice);
        }
        if frame.iter().any(|sample| sample.abs() > 1e-4) {
            for (sum, sample) in self.energy.iter_mut().zip(frame) {
                *sum += (*sample as f64) * (*sample as f64);
            }
            self.heard_frames += 1;
            if self.heard_frames >= self.decide_after {
                let choice = dominant_channel(&self.energy);
                if let Some(index) = choice {
                    eprintln!("[audio] input {} of {} carries the voice; using it alone", index + 1, frame.len());
                }
                self.choice = Some(choice);
            }
        }
        mix_frame(frame, None)
    }
}

/// Rounds a sample to the 16-bit grid, the precision of the saved
/// recording. The live pair's worker reads samples as JSON numbers and ran
/// about 50 % slower on full-precision floats (plan E2, measured); 16-bit
/// keeps about 96 dB of range, far below any microphone's noise.
fn on_16_bit_grid(sample: f32) -> f32 {
    (sample.clamp(-1.0, 1.0) * 32_768.0).round() / 32_768.0
}

/// Band-limited resampling to 16 kHz (plan E2). Linear interpolation let
/// everything between 8 and 24 kHz of a 48 kHz microphone fold back into the
/// speech band, only 7–14 dB below the voice. This is a Kaiser-windowed sinc:
/// symmetric, so the output keeps the timing and the length of the linear
/// version, and a sample is final once the input reaches past its window.
/// `normalize_audio` and `StreamingNormalizer` share it, so a recording and
/// its live stream get identical samples.
struct SincResampler {
    /// Output samples per input sample.
    ratio: f64,
    kernel: SincKernel,
    /// Input samples still needed; `source[0]` is input sample `offset`.
    source: std::collections::VecDeque<f32>,
    offset: usize,
    frames: usize,
    first: f32,
    samples: Vec<f32>,
    /// Inputs while the whole file would give at most one output sample:
    /// kept as they are, like the linear version did.
    tiny: Vec<f32>,
}

/// The windowed sinc, tabulated over the distance from the output position
/// in input samples.
struct SincKernel {
    /// Reach on each side, in input samples.
    half_width: f64,
    table: Vec<f32>,
}

/// Zero crossings of the low-pass on each side, the cut-off as a share of
/// the lower Nyquist frequency, and the Kaiser window's shape: with these, a
/// 10 kHz tone recorded at 48 kHz ends up more than 60 dB down.
const SINC_ZERO_CROSSINGS: f64 = 16.0;
const SINC_ROLLOFF: f64 = 0.94;
const SINC_KAISER_BETA: f64 = 8.0;
const SINC_TABLE_STEPS: f64 = 512.0;

impl SincKernel {
    fn new(ratio: f64) -> Self {
        let cutoff = SINC_ROLLOFF * ratio.min(1.0);
        let half_width = SINC_ZERO_CROSSINGS / cutoff;
        let size = (half_width * SINC_TABLE_STEPS).ceil() as usize + 2;
        let norm = bessel_i0(SINC_KAISER_BETA);
        let table = (0..size)
            .map(|index| {
                let t = index as f64 / SINC_TABLE_STEPS;
                let x = t / half_width;
                if x >= 1.0 {
                    return 0.0;
                }
                let window = bessel_i0(SINC_KAISER_BETA * (1.0 - x * x).sqrt()) / norm;
                let arg = std::f64::consts::PI * cutoff * t;
                let sinc = if arg == 0.0 { 1.0 } else { arg.sin() / arg };
                (cutoff * sinc * window) as f32
            })
            .collect();
        Self { half_width, table }
    }

    fn at(&self, distance: f64) -> f64 {
        let position = distance.abs() * SINC_TABLE_STEPS;
        let index = position.floor() as usize;
        let (Some(&low), Some(&high)) = (self.table.get(index), self.table.get(index + 1)) else {
            return 0.0;
        };
        let fraction = position - index as f64;
        low as f64 + (high as f64 - low as f64) * fraction
    }
}

/// Modified Bessel function of the first kind, order zero (Kaiser window).
fn bessel_i0(x: f64) -> f64 {
    let mut sum = 1.0;
    let mut term = 1.0;
    let half = x / 2.0;
    for k in 1..64 {
        term *= half / k as f64;
        let squared = term * term;
        sum += squared;
        if squared < sum * 1e-17 {
            break;
        }
    }
    sum
}

impl SincResampler {
    fn new(rate: u32) -> Self {
        let ratio = TARGET_SAMPLE_RATE_HZ as f64 / rate as f64;
        Self {
            ratio,
            kernel: SincKernel::new(ratio),
            source: std::collections::VecDeque::new(),
            offset: 0,
            frames: 0,
            first: 0.0,
            samples: Vec::new(),
            tiny: Vec::new(),
        }
    }

    fn push(&mut self, sample: f32) {
        if self.frames == 0 {
            self.first = sample;
        }
        if (self.frames as f64 * self.ratio).round() <= 1.0 {
            self.tiny.push(on_16_bit_grid(sample));
        } else {
            self.tiny.clear();
        }
        self.source.push_back(sample);
        self.frames += 1;
        // Every output whose window lies inside the input so far is final.
        loop {
            let position = self.samples.len() as f64 / self.ratio;
            if (position + self.kernel.half_width).floor() as usize >= self.frames {
                break;
            }
            let value = self.output_at(position, None);
            self.samples.push(value);
        }
        // Drop input no later output reaches.
        let next = self.samples.len() as f64 / self.ratio;
        let keep_from = (next - self.kernel.half_width).floor().max(0.0) as usize;
        while self.offset < keep_from && !self.source.is_empty() {
            self.source.pop_front();
            self.offset += 1;
        }
    }

    /// The output at `position` (in input samples). Before the start the
    /// first sample repeats; past the end, `last` (once the input is complete).
    fn output_at(&self, position: f64, last: Option<f32>) -> f32 {
        let from = (position - self.kernel.half_width).ceil() as i64;
        let to = (position + self.kernel.half_width).floor() as i64;
        let mut sum = 0.0_f64;
        let mut weights = 0.0_f64;
        for index in from..=to {
            let weight = self.kernel.at(position - index as f64);
            if weight == 0.0 {
                continue;
            }
            let value = if index < 0 {
                self.first
            } else if index as usize >= self.frames {
                last.unwrap_or(self.first)
            } else {
                self.source
                    .get(index as usize - self.offset)
                    .copied()
                    .unwrap_or(self.first)
            };
            sum += value as f64 * weight;
            weights += weight;
        }
        if weights == 0.0 {
            return 0.0;
        }
        on_16_bit_grid((sum / weights) as f32)
    }

    /// The samples that will not change any more.
    fn stable(&self) -> &[f32] {
        if (self.frames as f64 * self.ratio).round() <= 1.0 {
            return &[];
        }
        &self.samples
    }

    fn finish(mut self) -> Vec<f32> {
        let target = (self.frames as f64 * self.ratio).round() as usize;
        if target <= 1 {
            return self.tiny;
        }
        let last = self.source.back().copied().unwrap_or(self.first);
        while self.samples.len() < target {
            let position = self.samples.len() as f64 / self.ratio;
            let value = self.output_at(position, Some(last));
            self.samples.push(value);
        }
        self.samples.truncate(target);
        self.samples
    }
}

pub fn sha256_file(path: &Path) -> Result<String> {
    let mut file =
        File::open(path).with_context(|| format!("failed to read {}", path.display()))?;
    let mut hasher = Sha256::new();
    let mut buffer = [0_u8; 64 * 1024];
    loop {
        let read = file
            .read(&mut buffer)
            .with_context(|| format!("failed to read {}", path.display()))?;
        if read == 0 {
            break;
        }
        hasher.update(&buffer[..read]);
    }
    Ok(format!("{:x}", hasher.finalize()))
}

pub fn validate_audio_file_size(path: &Path) -> Result<()> {
    let metadata =
        std::fs::metadata(path).with_context(|| format!("failed to read {}", path.display()))?;
    let (limit, message_prefix, limit_label) = if is_video_path(path) {
        (MAX_VIDEO_FILE_BYTES, "Video", "video files up to 20 GB")
    } else {
        (MAX_AUDIO_FILE_BYTES, "Audio", "files up to 2.00 GB")
    };
    if metadata.len() > limit {
        return Err(anyhow!(
            "{message_prefix} file is too large: {:.2} GB. Murmela currently supports {limit_label}.",
            metadata.len() as f64 / 1_000_000_000.0
        ));
    }
    Ok(())
}

fn validate_audio_duration(duration_ms: i64) -> Result<()> {
    if duration_ms > MAX_AUDIO_DURATION_MS {
        return Err(anyhow!(
            "Audio file is too long: {:.1} hours. Murmela currently supports files up to 6 hours.",
            duration_ms as f64 / 3_600_000.0
        ));
    }
    Ok(())
}

fn prepared_duration_ms(prepared: &PreparedAudio) -> i64 {
    if prepared.samples.is_empty() {
        0
    } else {
        (((prepared.samples.len() as f64 / prepared.sample_rate_hz as f64) * 1000.0).round() as i64)
            .max(1)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn video_extensions_are_classified() {
        assert!(is_video_path(Path::new("/tmp/Call.MOV")));
        assert!(is_supported_media_path(Path::new("/tmp/talk.webm")));
        assert!(!is_video_path(Path::new("/tmp/voice.m4a")));
        assert!(is_natively_playable_path(Path::new("/tmp/clip.mp4")));
        assert!(!is_natively_playable_path(Path::new("/tmp/talk.mkv")));
        assert!(is_natively_playable_path(Path::new("/tmp/voice.opus")));
    }

    #[test]
    #[ignore = "requires local ffmpeg to create video fixtures"]
    fn video_files_decode_only_their_audio_track() {
        let dir = temp_path("video-fixtures");
        std::fs::create_dir_all(&dir).unwrap();
        // Video track first, audio second: the decoder must skip the picture.
        for (name, video_codec, audio_codec) in [
            ("clip.mp4", "libx264", "aac"),
            ("clip.mov", "libx264", "aac"),
            ("clip.m4v", "libx264", "aac"),
            ("clip.mkv", "libx264", "aac"),
            ("clip.webm", "libvpx", "libopus"),
            ("clip.avi", "mpeg4", "libmp3lame"),
        ] {
            let path = dir.join(name);
            let output = Command::new("ffmpeg")
                .args(["-v", "error", "-y", "-f", "lavfi", "-i"])
                .arg("testsrc=size=320x240:rate=25:duration=3")
                .args([
                    "-f",
                    "lavfi",
                    "-i",
                    "sine=frequency=440:duration=3:sample_rate=48000",
                ])
                .args([
                    "-map",
                    "0:v",
                    "-map",
                    "1:a",
                    "-c:v",
                    video_codec,
                    "-c:a",
                    audio_codec,
                ])
                .arg(&path)
                .output()
                .unwrap();
            assert!(
                output.status.success(),
                "{}",
                String::from_utf8_lossy(&output.stderr)
            );
            let audio =
                decode_audio_file(&path).unwrap_or_else(|error| panic!("{name}: {error:#}"));
            let seconds = audio.samples.len() as f64 / audio.sample_rate_hz as f64;
            assert!((seconds - 3.0).abs() < 0.15, "{name}: {seconds}s");
            assert!(
                audio.samples.iter().any(|sample| sample.abs() > 0.05),
                "{name} is silent"
            );
        }
        let silent = dir.join("no-audio.mkv");
        let output = Command::new("ffmpeg")
            .args([
                "-v",
                "error",
                "-y",
                "-f",
                "lavfi",
                "-i",
                "testsrc=duration=1",
                "-c:v",
                "libx264",
            ])
            .arg(&silent)
            .output()
            .unwrap();
        assert!(output.status.success());
        let error = decode_audio_file(&silent).unwrap_err();
        assert!(format!("{error:#}").contains("no audio track"), "{error:#}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    fn temp_path(name: &str) -> PathBuf {
        std::env::temp_dir().join(format!("murmela-audio-test-{name}-{}", Uuid::new_v4()))
    }

    #[test]
    fn streaming_sha256_matches_known_digest() {
        let path = temp_path("sha256");
        std::fs::write(&path, b"abc").expect("write fixture");
        let digest = sha256_file(&path).expect("hash fixture");
        let _ = std::fs::remove_file(path);
        assert_eq!(
            digest,
            "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
        );
    }

    #[test]
    fn transcoded_temp_paths_are_unique_for_same_source() {
        let source = Path::new("/tmp/same-name.m4a");
        let first = transcoded_temp_wav_path(source, "ffmpeg");
        let second = transcoded_temp_wav_path(source, "ffmpeg");
        assert_ne!(first, second);
    }

    #[test]
    fn wav_decode_mixes_stereo_float_wav_to_mono() {
        let path = temp_path("stereo-float").with_extension("wav");
        let spec = WavSpec {
            channels: 2,
            sample_rate: TARGET_SAMPLE_RATE_HZ,
            bits_per_sample: 32,
            sample_format: SampleFormat::Float,
        };
        let mut writer = WavWriter::create(&path, spec).expect("create wav");
        for sample in [0.2_f32, 0.6_f32, -0.4_f32, 0.0_f32] {
            writer.write_sample(sample).expect("write sample");
        }
        writer.finalize().expect("finalize wav");

        let prepared = decode_wav_file(&path).expect("decode wav");
        let _ = std::fs::remove_file(path);

        assert_eq!(prepared.sample_rate_hz, TARGET_SAMPLE_RATE_HZ);
        assert_eq!(prepared.channels, TARGET_CHANNELS);
        assert_eq!(prepared.samples.len(), 2);
        assert!((prepared.samples[0] - 0.4).abs() < 0.0001);
        assert!((prepared.samples[1] - -0.2).abs() < 0.0001);
    }
}

/// Lossless normalized float WAV shared by inference workers. Playback uses a
/// separate PCM16 conversion only when the original codec is unsupported.
pub struct PreparedJobAudio {
    pub path: PathBuf,
    pub duration_ms: i64,
    pub sha256: String,
}
impl Drop for PreparedJobAudio {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.path);
    }
}
pub fn prepare_job_audio(source: &str, temp_dir: &Path) -> Result<PreparedJobAudio> {
    std::fs::create_dir_all(temp_dir)?;
    let before = std::fs::metadata(source)?;
    let prepared = decode_audio_file(Path::new(source))?;
    let duration_ms = prepared_duration_ms(&prepared);
    let sha256 = sha256_file(Path::new(source))?;
    let after = std::fs::metadata(source)?;
    if before.len() != after.len() || before.modified()? != after.modified()? {
        return Err(anyhow!("The source audio changed during preparation. Try again after the file finishes saving."));
    }
    let asset = PreparedJobAudio {
        path: temp_dir.join(format!("review-prepared-{}.wav", Uuid::new_v4())),
        duration_ms,
        sha256,
    };
    let mut writer = WavWriter::create(
        &asset.path,
        WavSpec {
            channels: prepared.channels,
            sample_rate: prepared.sample_rate_hz,
            bits_per_sample: 32,
            sample_format: SampleFormat::Float,
        },
    )?;
    for sample in &prepared.samples {
        writer.write_sample(*sample)?;
    }
    writer.finalize()?;
    Ok(asset)
}

// Normalize packet-by-packet: only the final 16 kHz mono buffer is retained.
// The resampler keeps just the input its next outputs still reach, so packet
// edges change nothing.
pub(crate) struct StreamingNormalizer {
    rate: u32,
    channels: usize,
    frames: usize,
    frame: Vec<f32>,
    chooser: ChannelChooser,
    /// None at 16 kHz: samples pass through.
    resampler: Option<SincResampler>,
    samples: Vec<f32>,
}
impl StreamingNormalizer {
    pub(crate) fn new(rate: u32, channels: u16) -> Result<Self> {
        if rate == 0 || channels == 0 {
            return Err(anyhow!("Invalid audio sample rate or channel count."));
        }
        Ok(Self {
            rate,
            channels: channels as usize,
            frames: 0,
            frame: Vec::with_capacity(channels as usize),
            chooser: ChannelChooser::new(rate, channels as usize),
            resampler: (rate != TARGET_SAMPLE_RATE_HZ).then(|| SincResampler::new(rate)),
            samples: Vec::new(),
        })
    }
    pub(crate) fn push(&mut self, interleaved: &[f32]) -> Result<()> {
        for sample in interleaved {
            self.frame.push(*sample);
            if self.frame.len() == self.channels {
                self.frame()?;
            }
        }
        Ok(())
    }
    fn frame(&mut self) -> Result<()> {
        let sample = self.chooser.mix(&self.frame);
        self.frame.clear();
        if (self.frames as u64) * 1000 / self.rate as u64 > MAX_AUDIO_DURATION_MS as u64 {
            return Err(anyhow!("Audio exceeds the six-hour duration limit."));
        }
        match self.resampler.as_mut() {
            Some(resampler) => resampler.push(sample),
            None => self.samples.push(on_16_bit_grid(sample)),
        }
        self.frames += 1;
        Ok(())
    }
    /// The samples that can no longer change. Publish only these during
    /// microphone capture.
    pub(crate) fn stable_samples(&self) -> &[f32] {
        match &self.resampler {
            Some(resampler) => resampler.stable(),
            None => &self.samples,
        }
    }
    pub(crate) fn finish(mut self) -> Result<PreparedAudio> {
        if !self.frame.is_empty() {
            self.frame()?;
        }
        let samples = match self.resampler.take() {
            Some(resampler) => resampler.finish(),
            None => self.samples,
        };
        Ok(PreparedAudio {
            sample_rate_hz: TARGET_SAMPLE_RATE_HZ,
            channels: TARGET_CHANNELS,
            samples,
        })
    }
}

#[cfg(test)]
mod streaming_tests {
    use super::*;

    fn tone(len: usize, amplitude: f32) -> Vec<f32> {
        (0..len).map(|i| amplitude * ((i as f32) * 0.05).sin()).collect()
    }

    fn interleave(channels: &[Vec<f32>]) -> Vec<f32> {
        (0..channels[0].len())
            .flat_map(|i| channels.iter().map(move |channel| channel[i]))
            .collect()
    }

    #[test]
    fn a_lone_microphone_on_an_interface_is_taken_at_full_level() {
        let voice = tone(32_000, 0.3);
        let quiet = tone(32_000, 0.003);
        let mixed = mix_to_mono(&interleave(&[quiet.clone(), voice.clone(), quiet]), 16_000, 3);
        // After the first half second, input 2 alone, not a third of it.
        assert_eq!(mixed[8_100..], voice[8_100..]);
    }

    #[test]
    fn similar_channels_are_still_averaged() {
        let left = tone(16_000, 0.30);
        let right = tone(16_000, 0.25);
        let mixed = mix_to_mono(&interleave(&[left.clone(), right.clone()]), 16_000, 2);
        assert!((mixed[100] - (left[100] + right[100]) / 2.0).abs() < 1e-6);
        assert_eq!(dominant_channel(&[0.0, 0.0]), None);
        assert_eq!(dominant_channel(&[1.0]), None);
        assert_eq!(dominant_channel(&[1.0, 0.0]), Some(0));
    }

    #[test]
    fn a_stream_decides_after_half_a_second_of_sound() {
        let rate = 16_000;
        let voice = tone(rate as usize * 2, 0.3);
        let empty = vec![0.0; rate as usize * 2];
        let mut normalizer = StreamingNormalizer::new(rate, 2).unwrap();
        normalizer.push(&interleave(&[empty, voice.clone()])).unwrap();
        let out = normalizer.finish().unwrap().samples;
        // Averaged (half level) during the first half second, then input 2 alone.
        // Normalized output is on the 16-bit grid: within half a step.
        let step = 1.0 / 32_768.0;
        assert!((out[1000] - voice[1000] / 2.0).abs() <= step / 2.0);
        assert!((out[rate as usize] - voice[rate as usize]).abs() <= step / 2.0);
        assert!(out.iter().all(|sample| (sample * 32_768.0).fract() == 0.0));
    }
    fn sine(rate: u32, hz: f64, seconds: f64, amplitude: f32) -> Vec<f32> {
        (0..(rate as f64 * seconds) as usize)
            .map(|i| amplitude * (2.0 * std::f64::consts::PI * hz * i as f64 / rate as f64).sin() as f32)
            .collect()
    }

    /// Level in dB relative to full scale, away from the edges.
    fn rms_db(samples: &[f32]) -> f64 {
        let middle = &samples[samples.len() / 4..samples.len() * 3 / 4];
        let power = middle.iter().map(|s| (*s as f64).powi(2)).sum::<f64>() / middle.len() as f64;
        10.0 * power.max(1e-30).log10()
    }

    /// Prints the resampler's attenuation and speed:
    /// `cargo test --release --lib resampler_figures -- --ignored --nocapture`.
    #[test]
    #[ignore]
    fn resampler_figures() {
        let reference = rms_db(&sine(16_000, 1_000.0, 1.0, 0.5));
        for hz in [7_000.0, 7_500.0, 8_000.0, 8_500.0, 9_000.0, 10_000.0, 12_000.0, 16_000.0, 20_000.0] {
            let out = normalize_audio(&sine(48_000, hz, 1.0, 0.5), 48_000, 1).samples;
            eprintln!("48 kHz input, {hz:>6} Hz: {:6.1} dB", rms_db(&out) - reference);
        }
        let hour = sine(48_000, 440.0, 600.0, 0.3);
        let started = std::time::Instant::now();
        let out = normalize_audio(&hour, 48_000, 1).samples;
        eprintln!("10 min at 48 kHz in {:?} ({} samples)", started.elapsed(), out.len());
    }

    #[test]
    fn output_length_is_unchanged_for_common_rates() {
        for rate in [8_000, 16_000, 22_050, 44_100, 48_000, 96_000] {
            for frames in [0_usize, 1, 2, 3, 7, 100, 4_410, 48_001] {
                let samples: Vec<f32> = (0..frames).map(|i| (i as f32 * 0.01).sin()).collect();
                let expected = if frames == 0 {
                    0
                } else {
                    let target = (frames as f64 * 16_000.0 / rate as f64).round() as usize;
                    if target <= 1 { frames } else { target }
                };
                assert_eq!(normalize_audio(&samples, rate, 1).samples.len(), expected, "rate={rate} frames={frames}");
            }
        }
    }

    /// Plan E2: what lies above 8 kHz in a 48 kHz recording must not fold
    /// back into the speech band.
    #[test]
    fn a_10_khz_tone_at_48_khz_is_removed() {
        let tone = sine(48_000, 10_000.0, 1.0, 0.5);
        let reference = rms_db(&sine(16_000, 1_000.0, 1.0, 0.5));
        let out = normalize_audio(&tone, 48_000, 1).samples;
        let attenuation = reference - rms_db(&out);
        assert!(attenuation >= 60.0, "only {attenuation:.1} dB down");
        // The same tone at 44.1 kHz too.
        let out = normalize_audio(&sine(44_100, 10_000.0, 1.0, 0.5), 44_100, 1).samples;
        assert!(reference - rms_db(&out) >= 60.0);
    }

    #[test]
    fn speech_band_tones_keep_their_level() {
        for (rate, hz) in [(48_000, 300.0), (48_000, 1_000.0), (48_000, 3_400.0), (48_000, 6_000.0), (44_100, 2_000.0), (8_000, 1_000.0)] {
            let input = sine(rate, hz, 1.0, 0.5);
            let out = normalize_audio(&input, rate, 1).samples;
            let change = rms_db(&out) - rms_db(&input);
            assert!(change.abs() < 0.2, "{hz} Hz at {rate}: {change:.2} dB");
        }
    }

    #[test]
    fn the_stable_prefix_only_grows_and_never_changes() {
        let input = sine(48_000, 440.0, 0.5, 0.4);
        let mut streaming = StreamingNormalizer::new(48_000, 1).unwrap();
        let mut seen: Vec<f32> = Vec::new();
        for part in input.chunks(97) {
            streaming.push(part).unwrap();
            let stable = streaming.stable_samples();
            assert!(stable.len() >= seen.len());
            assert_eq!(&stable[..seen.len()], &seen[..]);
            seen = stable.to_vec();
        }
        let done = streaming.finish().unwrap().samples;
        assert_eq!(&done[..seen.len()], &seen[..]);
        // The window reaches about 1 ms ahead: almost everything is stable before finish.
        assert!(done.len() - seen.len() <= 20, "{} samples held back", done.len() - seen.len());
    }

    #[test]
    fn packet_normalization_matches_whole_buffer_for_rates_channels_and_boundaries() {
        for rate in [8000, 16000, 22050, 44100, 48000, 96000] {
            for channels in [1, 2, 6] {
                for frames in [0, 1, 2, 5, 101, 4097] {
                    let samples: Vec<f32> = (0..frames * channels as usize)
                        .map(|i| (i as f32 * 0.13).sin())
                        .collect();
                    let expected = normalize_audio(&samples, rate, channels);
                    for chunk in [1, 13, 256, 4096] {
                        let mut streaming = StreamingNormalizer::new(rate, channels).unwrap();
                        for part in samples.chunks(chunk) {
                            streaming.push(part).unwrap();
                            let stable = streaming.stable_samples();
                            assert!(stable.len() <= expected.samples.len());
                            assert!(stable
                                .iter()
                                .zip(&expected.samples)
                                .all(|(a, b)| (a - b).abs() < 1e-6));
                        }
                        let actual = streaming.finish().unwrap();
                        assert_eq!(
                            actual.samples.len(),
                            expected.samples.len(),
                            "rate={rate} channels={channels} frames={frames}"
                        );
                        for (a, b) in actual.samples.iter().zip(&expected.samples) {
                            assert!(
                                (a - b).abs() < 1e-6,
                                "{a} != {b} rate={rate} channels={channels} frames={frames}"
                            );
                        }
                    }
                }
            }
        }
    }
    #[test]
    fn prepared_float_audio_roundtrips_losslessly_and_cleans_up() {
        let dir = std::env::temp_dir().join(format!("review-prepare-test-{}", Uuid::new_v4()));
        std::fs::create_dir(&dir).unwrap();
        let source = dir.join("source.wav");
        write_wav(
            &source,
            &PreparedAudio {
                sample_rate_hz: 16000,
                channels: 1,
                samples: (0..2000).map(|i| (i as f32 / 10.0).sin()).collect(),
            },
        )
        .unwrap();
        let expected = decode_audio_file(&source).unwrap();
        let prepared = prepare_job_audio(source.to_str().unwrap(), &dir).unwrap();
        let target = prepared.path.clone();
        assert_eq!(
            decode_audio_file(&target).unwrap().samples,
            expected.samples
        );
        assert_eq!(prepared.sha256, sha256_file(&source).unwrap());
        drop(prepared);
        assert!(!target.exists());
        std::fs::remove_dir_all(dir).unwrap();
    }
}

