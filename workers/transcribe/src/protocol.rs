//! The helper's line protocol (shared in spirit with `src-tauri/src/transcribe_helper.rs`).
//!
//! The app writes one JSON request per line on stdin. A `run` or `vad`
//! request is followed directly by `samples × 4` bytes: mono 16 kHz audio as
//! little-endian `f32`; a `run_batch` request is followed by the samples of
//! each utterance in turn (`lengths` gives their counts). Every request gets
//! exactly one JSON line back on the protocol fd (the original stdout; native
//! libraries print to stderr). Closing stdin ends the helper at once.
use serde::{Deserialize, Serialize};

/// 3: Whisper knobs, timestamps and segments on `run`; `vad`.
/// 4: speaker attribution and vocabulary on `run` (MOSS); `truncated`.
pub const PROTOCOL: u32 = 4;

#[derive(Debug, Deserialize)]
#[serde(tag = "op", rename_all = "snake_case")]
pub enum Request {
    /// Opens the compute devices. On macOS this compiles ggml's Metal
    /// library when the system shader cache does not hold it yet.
    Hello,
    Load {
        model: String,
        /// "gpu" (Metal, CPU fallback inside the library) or "cpu".
        backend: String,
    },
    Run {
        samples: usize,
        /// ISO language code, or none to detect it.
        #[serde(default)]
        language: Option<String>,
        /// Context text: Qwen3-ASR's dictionary prompt, or Whisper's initial
        /// prompt.
        #[serde(default)]
        prompt: Option<String>,
        /// Segment timestamps (Whisper); off means one plain-text segment.
        #[serde(default)]
        timestamps: bool,
        /// Whisper decoding knobs; ignored by other model families.
        #[serde(default)]
        whisper: Option<WhisperKnobs>,
        /// Speaker attribution (MOSS); segments then carry speaker ids.
        #[serde(default)]
        diarize: bool,
        /// Custom terms in priority order (MOSS hotwords).
        #[serde(default)]
        vocabulary: Vec<String>,
    },
    /// Several utterances in one encoder graph and one batched decode loop
    /// (transcribe.cpp `run_batch`): about twice the throughput on the GPU.
    RunBatch {
        lengths: Vec<usize>,
        #[serde(default)]
        language: Option<String>,
        #[serde(default)]
        prompt: Option<String>,
    },
    /// Speech segments of the audio that follows, from a VAD model (Silero).
    /// The VAD model has a slot of its own and stays loaded next to the
    /// transcription model.
    Vad {
        model: String,
        samples: usize,
        #[serde(default)]
        options: VadKnobs,
    },
}

/// Whisper's temperature fallback and safety gates. `None` keeps
/// transcribe.cpp's default (Whisper's own recipe).
#[derive(Debug, Default, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct WhisperKnobs {
    pub temperature: Option<f32>,
    pub temperature_inc: Option<f32>,
    pub compression_ratio_thold: Option<f32>,
    pub logprob_thold: Option<f32>,
    pub no_speech_thold: Option<f32>,
}

/// Silero `get_speech_timestamps` parameters; `None` keeps the default.
#[derive(Debug, Default, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct VadKnobs {
    pub threshold: Option<f64>,
    pub min_speech_ms: Option<i32>,
    pub min_silence_ms: Option<i32>,
    pub speech_pad_ms: Option<i32>,
    pub max_speech_ms: Option<i32>,
}

/// One utterance of a batch: its text, or why it alone failed.
#[derive(Debug, Serialize)]
pub struct BatchItem {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub text: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub language: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}

/// A transcript segment; times in ms from the start of the run's audio.
#[derive(Debug, Serialize)]
pub struct Segment {
    #[serde(rename = "startMs")]
    pub start_ms: i64,
    #[serde(rename = "endMs")]
    pub end_ms: i64,
    pub text: String,
    /// 1-based speaker id when speakers were asked for.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub speaker: Option<i32>,
}

#[derive(Debug, Serialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum Response {
    Hello {
        protocol: u32,
        version: String,
        devices: Vec<String>,
        #[serde(rename = "elapsedMs")]
        elapsed_ms: u64,
    },
    Loaded {
        backend: String,
        #[serde(rename = "loadMs")]
        load_ms: u64,
        #[serde(rename = "footprintBytes")]
        footprint_bytes: Option<u64>,
    },
    Result {
        text: String,
        language: Option<String>,
        #[serde(skip_serializing_if = "Vec::is_empty")]
        segments: Vec<Segment>,
        /// The model hit its token budget and stopped early.
        #[serde(skip_serializing_if = "std::ops::Not::not")]
        truncated: bool,
        #[serde(rename = "melMs")]
        mel_ms: f32,
        #[serde(rename = "encodeMs")]
        encode_ms: f32,
        #[serde(rename = "decodeMs")]
        decode_ms: f32,
        #[serde(rename = "footprintBytes")]
        footprint_bytes: Option<u64>,
    },
    BatchResult {
        items: Vec<BatchItem>,
        #[serde(rename = "elapsedMs")]
        elapsed_ms: u64,
        #[serde(rename = "footprintBytes")]
        footprint_bytes: Option<u64>,
    },
    /// `[start, end)` sample pairs of speech.
    VadResult {
        segments: Vec<[i64; 2]>,
        #[serde(rename = "elapsedMs")]
        elapsed_ms: u64,
    },
    Error {
        message: String,
    },
}
