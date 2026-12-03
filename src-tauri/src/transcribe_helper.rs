//! Client for `murmela-transcribe-worker` (workers/transcribe): transcribe.cpp
//! models on the GPU, in a process of their own.
//!
//! The helper only turns one audio chunk into text (Qwen3-ASR GGUF, Whisper)
//! and finds speech with Silero VAD. Chunking at pauses, the dictionary
//! prompt, the quality checks and recovery stay in Murmela (`qwen_asr.rs`,
//! `asr.rs`).
//!
//! Safety net, after Handy's engine supervisor:
//! - every call has a deadline; a decode may take max(60 s, 10 × audio) on
//!   the GPU and max(300 s, 20 × audio) on the CPU;
//! - a GPU helper that crashes or hangs is killed and the chunk is decoded
//!   again by a fresh CPU-only helper, which then serves the rest of this
//!   process's work;
//! - the helper's stderr is drained and its last lines are kept (B3).
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::{ChildStdin, Command, Stdio};
use std::sync::mpsc;
use std::time::{Duration, Instant};

use anyhow::{anyhow, bail, Result};
use serde::{Deserialize, Serialize};

use crate::managed_process::{self, ManagedChild};

pub const EXECUTABLE: &str = "murmela-transcribe-worker";
/// Must match `PROTOCOL` in workers/transcribe/src/protocol.rs.
pub const PROTOCOL: u32 = 4;
const SAMPLE_RATE_HZ: f64 = 16_000.0;

/// Spawn plus device listing. Listing opens the GPU, which compiles ggml's
/// Metal library when the system shader cache does not hold it yet (about
/// 4–15 s after an install or update).
const HELLO_TIMEOUT: Duration = Duration::from_secs(60);
/// A slow load (cold disk, memory pressure) is slow, not hung.
const LOAD_TIMEOUT: Duration = Duration::from_secs(180);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Backend {
    Gpu,
    Cpu,
}

impl Backend {
    fn wire(self) -> &'static str {
        match self {
            Backend::Gpu => "gpu",
            Backend::Cpu => "cpu",
        }
    }

    /// How long one decode may take before the helper counts as hung. On the
    /// GPU a hang is retried on the CPU, so it is caught early; on the CPU it
    /// is never retried, so a slow Mac must not be mistaken for a hung one.
    pub fn run_deadline(self, samples: usize) -> Duration {
        let audio = Duration::from_secs_f64(samples as f64 / SAMPLE_RATE_HZ);
        let (floor, factor) = match self {
            Backend::Gpu => (Duration::from_secs(60), 10),
            Backend::Cpu => (Duration::from_secs(300), 20),
        };
        floor.max(audio * factor)
    }
}

#[derive(Debug, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
enum Response {
    Hello {
        protocol: u32,
        version: String,
        #[serde(default)]
        devices: Vec<String>,
        #[serde(rename = "elapsedMs", default)]
        elapsed_ms: u64,
    },
    Loaded {
        backend: String,
        #[serde(rename = "loadMs", default)]
        load_ms: u64,
        #[serde(rename = "footprintBytes", default)]
        footprint_bytes: Option<u64>,
    },
    Result {
        text: String,
        #[serde(default)]
        language: Option<String>,
        #[serde(default)]
        segments: Vec<HelperSegment>,
        #[serde(default)]
        truncated: bool,
        #[serde(rename = "encodeMs", default)]
        encode_ms: f32,
        #[serde(rename = "decodeMs", default)]
        decode_ms: f32,
        #[serde(rename = "footprintBytes", default)]
        footprint_bytes: Option<u64>,
    },
    BatchResult {
        items: Vec<BatchItem>,
        #[serde(rename = "elapsedMs", default)]
        elapsed_ms: u64,
        #[serde(rename = "footprintBytes", default)]
        footprint_bytes: Option<u64>,
    },
    VadResult {
        segments: Vec<[i64; 2]>,
        #[serde(rename = "elapsedMs", default)]
        elapsed_ms: u64,
    },
    Error {
        message: String,
    },
}

/// A timed piece of a Whisper transcript, ms from the start of the run.
#[derive(Debug, Clone, PartialEq, Deserialize)]
pub struct HelperSegment {
    #[serde(rename = "startMs")]
    pub start_ms: i64,
    #[serde(rename = "endMs")]
    pub end_ms: i64,
    pub text: String,
    /// 1-based speaker id, when speakers were asked for.
    #[serde(default)]
    pub speaker: Option<i32>,
}

/// Whisper's temperature fallback and safety gates; `None` keeps
/// transcribe.cpp's default (Whisper's own recipe: fallback in 0.2 steps,
/// compression ratio 2.4, log-probability −1, no-speech 0.6).
#[derive(Debug, Clone, Default, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct WhisperKnobs {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub temperature: Option<f32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub temperature_inc: Option<f32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub compression_ratio_thold: Option<f32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub logprob_thold: Option<f32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub no_speech_thold: Option<f32>,
}

/// Silero VAD parameters (`get_speech_timestamps`); `None` keeps the default.
#[derive(Debug, Clone, Default, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct VadKnobs {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub threshold: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub min_speech_ms: Option<i32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub min_silence_ms: Option<i32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub speech_pad_ms: Option<i32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub max_speech_ms: Option<i32>,
}

/// What to do with one chunk.
#[derive(Debug, Clone, Default)]
pub struct RunRequest<'a> {
    /// ISO code, or none to detect it.
    pub language: Option<&'a str>,
    pub prompt: Option<&'a str>,
    /// Segment timestamps (Whisper, MOSS).
    pub timestamps: bool,
    pub whisper: Option<WhisperKnobs>,
    /// Speaker ids on the segments (MOSS).
    pub diarize: bool,
    /// Custom terms in priority order (MOSS hotwords).
    pub vocabulary: &'a [String],
}

#[derive(Debug, Deserialize)]
struct BatchItem {
    #[serde(default)]
    text: Option<String>,
    #[serde(default)]
    language: Option<String>,
    #[serde(default)]
    error: Option<String>,
}

/// One decoded chunk.
#[derive(Debug, Clone)]
pub struct RunOutput {
    pub text: String,
    /// ISO code the model detected, when no language was forced.
    pub language: Option<String>,
    /// Timed segments, when timestamps were asked for.
    pub segments: Vec<HelperSegment>,
    /// The model hit its token budget and stopped early.
    pub truncated: bool,
}

/// Why a call failed. Only `Crashed` is worth a retry on another backend: the
/// helper died, hung or stopped speaking the protocol. `Failed` is an error the
/// helper reported itself, which the same audio would hit again.
#[derive(Debug)]
pub enum CallError {
    Crashed(String),
    Failed(String),
}

impl std::fmt::Display for CallError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            CallError::Crashed(message) | CallError::Failed(message) => f.write_str(message),
        }
    }
}

impl std::error::Error for CallError {}

/// One running helper process with at most one loaded model.
pub struct Helper {
    child: ManagedChild,
    input: ChildStdin,
    output: mpsc::Receiver<std::result::Result<Response, String>>,
    backend: Backend,
    loaded: Option<PathBuf>,
}

impl Helper {
    /// Start a helper and wait for its greeting.
    pub fn spawn(executable: &Path, backend: Backend) -> std::result::Result<Self, CallError> {
        let mut command = Command::new(executable);
        if backend == Backend::Cpu {
            // The helper then never opens the GPU, not even to list devices.
            command.arg("--cpu");
        }
        command
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        // Inside a transcription worker this is a no-op: the helper joins the
        // worker's process group and dies with it. Started by the app (the
        // Metal pre-warm), it gets a group of its own.
        managed_process::isolate(&mut command);
        let child = command
            .spawn()
            .map_err(|error| CallError::Crashed(format!("could not start the GPU helper: {error}")))?;
        let mut child = ManagedChild::new(child);
        managed_process::drain_stderr(&mut child.0, "transcribe-helper");
        let input = child
            .stdin
            .take()
            .ok_or_else(|| CallError::Crashed("GPU helper input unavailable".into()))?;
        let stdout = child
            .stdout
            .take()
            .ok_or_else(|| CallError::Crashed("GPU helper output unavailable".into()))?;
        let (tx, output) = mpsc::channel();
        std::thread::Builder::new()
            .name("transcribe-helper-out".into())
            .spawn(move || {
                use std::io::BufRead;
                for line in std::io::BufReader::new(stdout).lines() {
                    let parsed = match line {
                        Ok(line) => serde_json::from_str::<Response>(line.trim())
                            .map_err(|error| format!("unreadable GPU helper answer: {error}")),
                        Err(error) => Err(error.to_string()),
                    };
                    if tx.send(parsed).is_err() {
                        break;
                    }
                }
            })
            .map_err(|error| CallError::Crashed(error.to_string()))?;
        let mut helper = Self {
            child,
            input,
            output,
            backend,
            loaded: None,
        };
        match helper.call(b"{\"op\":\"hello\"}\n", &[], HELLO_TIMEOUT)? {
            Response::Hello {
                protocol,
                version,
                devices,
                elapsed_ms,
            } => {
                if protocol != PROTOCOL {
                    return Err(CallError::Failed(format!(
                        "GPU helper speaks protocol {protocol}, Murmela expects {PROTOCOL}"
                    )));
                }
                eprintln!(
                    "[transcribe-helper] transcribe.cpp {version} ready in {elapsed_ms} ms ({}) devices: {}",
                    backend.wire(),
                    devices.join(", ")
                );
                Ok(helper)
            }
            other => Err(CallError::Crashed(format!("unexpected GPU helper greeting: {other:?}"))),
        }
    }

    pub fn backend(&self) -> Backend {
        self.backend
    }

    /// Load a GGUF model (a no-op when it is already loaded).
    pub fn load(&mut self, model: &Path) -> std::result::Result<(), CallError> {
        if self.loaded.as_deref() == Some(model) {
            return Ok(());
        }
        self.loaded = None;
        let request = serde_json::json!({
            "op": "load",
            "model": model.to_string_lossy(),
            "backend": self.backend.wire(),
        });
        match self.call(&line(&request), &[], LOAD_TIMEOUT)? {
            Response::Loaded {
                backend,
                load_ms,
                footprint_bytes,
            } => {
                eprintln!(
                    "[transcribe-helper] model loaded on {backend} in {load_ms} ms, footprint {}",
                    footprint(footprint_bytes)
                );
                self.loaded = Some(model.to_path_buf());
                Ok(())
            }
            Response::Error { message } => Err(CallError::Failed(message)),
            other => Err(CallError::Crashed(format!("unexpected GPU helper answer: {other:?}"))),
        }
    }

    /// Decode one chunk of 16 kHz mono audio.
    pub fn run(
        &mut self,
        samples: &[f32],
        language: Option<&str>,
        prompt: Option<&str>,
    ) -> std::result::Result<RunOutput, CallError> {
        self.run_with(
            samples,
            &RunRequest {
                language,
                prompt,
                ..RunRequest::default()
            },
        )
    }

    /// Decode one chunk of 16 kHz mono audio with every option.
    pub fn run_with(
        &mut self,
        samples: &[f32],
        options: &RunRequest<'_>,
    ) -> std::result::Result<RunOutput, CallError> {
        if self.loaded.is_none() {
            return Err(CallError::Failed("no model loaded in the GPU helper".into()));
        }
        let request = serde_json::json!({
            "op": "run",
            "samples": samples.len(),
            "language": options.language,
            "prompt": options.prompt,
            "timestamps": options.timestamps,
            "whisper": options.whisper,
            "diarize": options.diarize,
            "vocabulary": options.vocabulary,
        });
        let deadline = self.backend.run_deadline(samples.len());
        match self.call(&line(&request), &le_bytes(samples), deadline)? {
            Response::Result {
                text,
                language,
                segments,
                truncated,
                encode_ms,
                decode_ms,
                footprint_bytes,
            } => {
                eprintln!(
                    "[transcribe-helper] {} ms audio: encode {encode_ms:.0} ms, decode {decode_ms:.0} ms, footprint {}",
                    (samples.len() as f64 / SAMPLE_RATE_HZ * 1000.0) as u64,
                    footprint(footprint_bytes)
                );
                Ok(RunOutput {
                    text,
                    language,
                    segments,
                    truncated,
                })
            }
            Response::Error { message } => Err(CallError::Failed(message)),
            other => Err(CallError::Crashed(format!("unexpected GPU helper answer: {other:?}"))),
        }
    }

    /// Decode several chunks in one batched GPU pass. Each chunk gets its own
    /// outcome; the outer error means the whole call failed.
    pub fn run_batch(
        &mut self,
        chunks: &[&[f32]],
        language: Option<&str>,
        prompt: Option<&str>,
    ) -> std::result::Result<Vec<std::result::Result<RunOutput, String>>, CallError> {
        if self.loaded.is_none() {
            return Err(CallError::Failed("no model loaded in the GPU helper".into()));
        }
        let lengths: Vec<usize> = chunks.iter().map(|chunk| chunk.len()).collect();
        let total: usize = lengths.iter().sum();
        let request = serde_json::json!({
            "op": "run_batch",
            "lengths": lengths,
            "language": language,
            "prompt": prompt,
        });
        let mut payload = Vec::with_capacity(total * 4);
        for sample in chunks.iter().flat_map(|chunk| chunk.iter()) {
            payload.extend_from_slice(&sample.to_le_bytes());
        }
        let deadline = self.backend.run_deadline(total);
        match self.call(&line(&request), &payload, deadline)? {
            Response::BatchResult {
                items,
                elapsed_ms,
                footprint_bytes,
            } => {
                if items.len() != chunks.len() {
                    return Err(CallError::Crashed(format!(
                        "GPU helper answered {} of {} chunks",
                        items.len(),
                        chunks.len()
                    )));
                }
                eprintln!(
                    "[transcribe-helper] batch of {} ({} ms audio) in {elapsed_ms} ms, footprint {}",
                    chunks.len(),
                    (total as f64 / SAMPLE_RATE_HZ * 1000.0) as u64,
                    footprint(footprint_bytes)
                );
                Ok(items
                    .into_iter()
                    .map(|item| match (item.text, item.error) {
                        (Some(text), None) => Ok(RunOutput {
                            text,
                            language: item.language,
                            segments: Vec::new(),
                            truncated: false,
                        }),
                        (_, Some(error)) => Err(error),
                        (None, None) => Err("GPU helper returned no text".to_string()),
                    })
                    .collect())
            }
            Response::Error { message } => Err(CallError::Failed(message)),
            other => Err(CallError::Crashed(format!("unexpected GPU helper answer: {other:?}"))),
        }
    }

    /// Speech segments of `samples` as `[start, end)` sample ranges. The VAD
    /// model gets a slot of its own in the helper and stays loaded.
    pub fn vad(
        &mut self,
        model: &Path,
        samples: &[f32],
        options: &VadKnobs,
    ) -> std::result::Result<Vec<(usize, usize)>, CallError> {
        let request = serde_json::json!({
            "op": "vad",
            "model": model.to_string_lossy(),
            "samples": samples.len(),
            "options": options,
        });
        // Silero runs at hundreds of times real time; a minute of floor
        // covers a cold model load.
        let deadline = Duration::from_secs(60).max(Duration::from_secs_f64(samples.len() as f64 / SAMPLE_RATE_HZ / 20.0));
        match self.call(&line(&request), &le_bytes(samples), deadline)? {
            Response::VadResult { segments, elapsed_ms } => {
                eprintln!(
                    "[transcribe-helper] VAD over {} ms audio in {elapsed_ms} ms",
                    (samples.len() as f64 / SAMPLE_RATE_HZ * 1000.0) as u64
                );
                Ok(segments
                .into_iter()
                .map(|[start, end]| (start.max(0) as usize, end.max(0) as usize))
                .collect())
            }
            Response::Error { message } => Err(CallError::Failed(message)),
            other => Err(CallError::Crashed(format!("unexpected GPU helper answer: {other:?}"))),
        }
    }

    fn call(
        &mut self,
        header: &[u8],
        payload: &[u8],
        timeout: Duration,
    ) -> std::result::Result<Response, CallError> {
        let crashed = |what: String| CallError::Crashed(what);
        self.input
            .write_all(header)
            .and_then(|_| self.input.write_all(payload))
            .and_then(|_| self.input.flush())
            .map_err(|error| crashed(format!("GPU helper stopped reading: {error}")))?;
        let deadline = Instant::now() + timeout;
        loop {
            if crate::shutdown::is_shutting_down() {
                let _ = self.child.kill();
                return Err(CallError::Failed("Murmela is shutting down".into()));
            }
            let wait = deadline
                .saturating_duration_since(Instant::now())
                .min(Duration::from_millis(100));
            if wait.is_zero() {
                let _ = self.child.kill();
                return Err(crashed(format!(
                    "GPU helper did not answer within {} s",
                    timeout.as_secs()
                )));
            }
            match self.output.recv_timeout(wait) {
                Ok(Ok(response)) => return Ok(response),
                Ok(Err(error)) => {
                    let _ = self.child.kill();
                    return Err(crashed(error));
                }
                Err(mpsc::RecvTimeoutError::Timeout) => {}
                Err(mpsc::RecvTimeoutError::Disconnected) => {
                    let status = self.child.try_wait().ok().flatten();
                    let _ = self.child.kill();
                    return Err(crashed(match status {
                        Some(status) => format!("GPU helper exited ({status})"),
                        None => "GPU helper closed its output".to_string(),
                    }));
                }
            }
        }
    }
}

impl Drop for Helper {
    fn drop(&mut self) {
        // Closing stdin lets the helper `_exit` at once; ManagedChild's drop
        // then reaps it (and kills it if it is stuck mid-decode).
        let _ = self.input.flush();
    }
}

fn le_bytes(samples: &[f32]) -> Vec<u8> {
    let mut payload = Vec::with_capacity(samples.len() * 4);
    for sample in samples {
        payload.extend_from_slice(&sample.to_le_bytes());
    }
    payload
}

fn line(value: &serde_json::Value) -> Vec<u8> {
    let mut bytes = serde_json::to_vec(value).expect("JSON value serializes");
    bytes.push(b'\n');
    bytes
}

fn footprint(bytes: Option<u64>) -> String {
    bytes
        .map(|bytes| format!("{:.2} GB", bytes as f64 / 1e9))
        .unwrap_or_else(|| "unknown".into())
}

/// A model behind the helper, with the GPU → CPU retry.
pub struct GgufDecoder {
    executable: PathBuf,
    model: PathBuf,
    helper: Option<Helper>,
    /// Set after a GPU crash (or when the CPU was asked for): the rest of
    /// this process's work runs on the CPU.
    gpu_failed: bool,
    /// Prefix of a failed decode's message (`QWEN_INFERENCE_FAILED`, …).
    error_code: &'static str,
}

impl GgufDecoder {
    pub fn load(model: &Path) -> Result<Self> {
        Self::load_with(model, "QWEN_INFERENCE_FAILED", false)
    }

    /// `cpu_only` starts on the CPU helper and never opens the GPU.
    pub fn load_with(model: &Path, error_code: &'static str, cpu_only: bool) -> Result<Self> {
        let executable = executable_path()
            .ok_or_else(|| anyhow!("MODEL_LOAD_FAILED: the GPU helper is missing from this Murmela build"))?;
        let mut decoder = Self {
            executable,
            model: model.to_path_buf(),
            helper: None,
            gpu_failed: cpu_only || std::env::var_os("MURMELA_TRANSCRIBE_CPU").is_some(),
            error_code,
        };
        decoder.ensure_helper().map_err(|error| match error {
            CallError::Crashed(message) | CallError::Failed(message) => {
                anyhow!("MODEL_LOAD_FAILED: {message}")
            }
        })?;
        Ok(decoder)
    }

    pub fn backend(&self) -> Backend {
        if self.gpu_failed {
            Backend::Cpu
        } else {
            Backend::Gpu
        }
    }

    fn ensure_helper(&mut self) -> std::result::Result<&mut Helper, CallError> {
        let wanted = self.backend();
        let usable = self
            .helper
            .as_mut()
            .is_some_and(|helper| helper.backend() == wanted && matches!(helper.child.try_wait(), Ok(None)));
        if !usable {
            self.helper = None;
            let mut helper = Helper::spawn(&self.executable, wanted)?;
            helper.load(&self.model)?;
            self.helper = Some(helper);
        }
        Ok(self.helper.as_mut().expect("helper started"))
    }

    pub fn transcribe(
        &mut self,
        samples: &[f32],
        language: Option<&str>,
        prompt: Option<&str>,
    ) -> Result<RunOutput> {
        self.transcribe_with(
            samples,
            &RunRequest {
                language,
                prompt,
                ..RunRequest::default()
            },
        )
    }

    pub fn transcribe_with(&mut self, samples: &[f32], options: &RunRequest<'_>) -> Result<RunOutput> {
        let code = self.error_code;
        let first = self
            .ensure_helper()
            .and_then(|helper| helper.run_with(samples, options));
        match first {
            Ok(output) => Ok(output),
            Err(CallError::Crashed(message)) if !self.gpu_failed => {
                eprintln!("[transcribe-helper] GPU run failed ({message}); retrying on the CPU");
                self.helper = None;
                self.gpu_failed = true;
                self.ensure_helper()
                    .and_then(|helper| helper.run_with(samples, options))
                    .map_err(|error| anyhow!("{code}: {error}"))
            }
            Err(error) => {
                if matches!(error, CallError::Crashed(_)) {
                    self.helper = None;
                }
                // The helper reports its own errors with the code in front.
                match error {
                    CallError::Failed(message) if message.starts_with(code) => bail!("{message}"),
                    error => bail!("{code}: {error}"),
                }
            }
        }
    }
}

impl GgufDecoder {
    /// Several chunks in one batched pass, with the same GPU → CPU retry as
    /// `transcribe`. Per-chunk failures come back individually.
    pub fn transcribe_batch(
        &mut self,
        chunks: &[&[f32]],
        language: Option<&str>,
        prompt: Option<&str>,
    ) -> Result<Vec<std::result::Result<RunOutput, String>>> {
        let code = self.error_code;
        let first = self
            .ensure_helper()
            .and_then(|helper| helper.run_batch(chunks, language, prompt));
        match first {
            Ok(outputs) => Ok(outputs),
            Err(CallError::Crashed(message)) if !self.gpu_failed => {
                eprintln!("[transcribe-helper] GPU batch failed ({message}); retrying on the CPU");
                self.helper = None;
                self.gpu_failed = true;
                self.ensure_helper()
                    .and_then(|helper| helper.run_batch(chunks, language, prompt))
                    .map_err(|error| anyhow!("{code}: {error}"))
            }
            Err(error) => {
                if matches!(error, CallError::Crashed(_)) {
                    self.helper = None;
                }
                bail!("{code}: {error}")
            }
        }
    }
}

/// How many chunks of a file go to the GPU in one batched pass. Four measured
/// 1.9× faster than one at a time for 0.5 GB more (study §8.1); on Macs with
/// less than 16 GB, two.
/// `MURMELA_TRANSCRIBE_BATCH=n` overrides it, for benchmarks.
pub fn batch_size(installed_bytes: Option<u64>) -> usize {
    if let Some(size) = std::env::var("MURMELA_TRANSCRIBE_BATCH")
        .ok()
        .and_then(|value| value.parse::<usize>().ok())
    {
        return size.clamp(1, 16);
    }
    match installed_bytes {
        Some(bytes) if bytes < 16 * 1024 * 1024 * 1024 => 2,
        _ => 4,
    }
}

impl std::fmt::Debug for GgufDecoder {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("GgufDecoder")
            .field("model", &self.model)
            .field("backend", &self.backend())
            .finish()
    }
}

/// One CPU-only helper per process for voice activity detection: it never
/// opens the GPU and keeps the VAD model loaded between files.
static VAD_HELPER: std::sync::Mutex<Option<Helper>> = std::sync::Mutex::new(None);

/// Speech in `samples` (16 kHz mono) as `[start, end)` sample ranges, from
/// the Silero model at `model`.
pub fn vad_segments(model: &Path, samples: &[f32], options: &VadKnobs) -> Result<Vec<(usize, usize)>> {
    let mut slot = VAD_HELPER
        .lock()
        .map_err(|_| anyhow!("VAD helper lock poisoned"))?;
    let alive = slot
        .as_mut()
        .is_some_and(|helper| matches!(helper.child.try_wait(), Ok(None)));
    if !alive {
        let executable = executable_path()
            .ok_or_else(|| anyhow!("VAD_FAILED: the GPU helper is missing from this Murmela build"))?;
        *slot = Some(Helper::spawn(&executable, Backend::Cpu).map_err(|error| anyhow!("VAD_FAILED: {error}"))?);
    }
    let helper = slot.as_mut().expect("VAD helper started");
    match helper.vad(model, samples, options) {
        Ok(segments) => Ok(segments),
        Err(error) => {
            if matches!(error, CallError::Crashed(_)) {
                *slot = None;
            }
            bail!("VAD_FAILED: {error}")
        }
    }
}

/// Where the helper lives: inside the app bundle, or a development build.
pub fn executable_path() -> Option<PathBuf> {
    let exe_dir = std::env::current_exe()
        .ok()
        .and_then(|exe| exe.parent().map(Path::to_path_buf));
    candidate_paths(
        std::env::var_os("MURMELA_TRANSCRIBE_WORKER").map(PathBuf::from),
        exe_dir.as_deref(),
        Path::new(env!("CARGO_MANIFEST_DIR")),
    )
    .into_iter()
    .find(|path| path.is_file())
}

fn candidate_paths(
    override_path: Option<PathBuf>,
    exe_dir: Option<&Path>,
    manifest_dir: &Path,
) -> Vec<PathBuf> {
    let mut paths = Vec::new();
    paths.extend(override_path);
    if let Some(dir) = exe_dir {
        // Murmela.app/Contents/MacOS/../Resources/workers/transcribe/
        paths.push(dir.join("../Resources/workers/transcribe").join(EXECUTABLE));
    }
    if cfg!(debug_assertions) {
        paths.push(manifest_dir.join("bundle/transcribe").join(EXECUTABLE));
        paths.push(manifest_dir.join("../workers/transcribe/target/release").join(EXECUTABLE));
    }
    paths
}

/// The first GPU run of a new helper binary compiles ggml's Metal library
/// (seconds) and each kernel on first use (another 0.3–0.5 s). macOS caches
/// both per binary, so this is paid once after each install or update. When
/// dictation runs in the helper (the GGUF Qwen, or Whisper since R4/D4) and
/// the helper changed since the last warm-up, pay it in the background at
/// launch: load the dictation model and decode one second of silence.
pub fn prewarm_for(state: &crate::app_state::AppState) {
    let Ok(settings) = crate::storage::get_settings(state) else {
        return;
    };
    let models_dir = state.translation.models_dir();
    let Some(model) = dictation_helper_model(
        &models_dir,
        [
            settings.shortcut_dictation_selected_model_id.as_deref(),
            settings.quick_dictate_selected_model_id.as_deref(),
        ],
    ) else {
        return;
    };
    let Some(executable) = executable_path() else {
        return;
    };
    let marker = models_dir.join(".transcribe-metal-warm");
    let Some(stamp) = binary_stamp(&executable) else {
        return;
    };
    if std::fs::read_to_string(&marker).is_ok_and(|done| done == stamp) {
        return;
    }
    let _ = std::thread::Builder::new()
        .name("transcribe-prewarm".into())
        .spawn(move || {
            let started = Instant::now();
            let warmed = Helper::spawn(&executable, Backend::Gpu).and_then(|mut helper| {
                helper.load(&model)?;
                helper.run(&[0.0; 16_000], None, None)
            });
            match warmed {
                Ok(_) => {
                    let _ = std::fs::write(&marker, &stamp);
                    eprintln!(
                        "[transcribe-helper] Metal pre-warm done in {} ms",
                        started.elapsed().as_millis()
                    );
                }
                Err(error) => eprintln!("[transcribe-helper] Metal pre-warm failed: {error}"),
            }
        });
}

/// The helper model dictation will load first: the GGUF Qwen or a Whisper
/// model when one is selected, the default Whisper model when none is.
fn dictation_helper_model(models_dir: &Path, selected: [Option<&str>; 2]) -> Option<PathBuf> {
    let whisper = crate::asr::discover_whisper_models(models_dir).unwrap_or_default();
    let default_whisper = || {
        whisper
            .iter()
            .find(|model| model.is_default && model.profile == crate::settings::ModelProfile::Accurate)
            .or_else(|| whisper.iter().find(|model| model.is_default))
            .map(|model| PathBuf::from(&model.local_path))
    };
    if selected.iter().all(Option::is_none) {
        return default_whisper();
    }
    selected.into_iter().flatten().find_map(|id| {
        if id == crate::qwen_asr::QWEN_GGUF_MODEL_ID {
            crate::qwen_asr::discover_gguf_model(models_dir)
                .ok()
                .flatten()
                .map(|model| PathBuf::from(model.local_path))
        } else {
            whisper
                .iter()
                .find(|model| model.id == id)
                .map(|model| PathBuf::from(&model.local_path))
        }
    })
}

/// Size and modification time: changes with every build of the helper.
fn binary_stamp(executable: &Path) -> Option<String> {
    let metadata = std::fs::metadata(executable).ok()?;
    let modified = metadata
        .modified()
        .ok()?
        .duration_since(std::time::UNIX_EPOCH)
        .ok()?;
    Some(format!("{}-{}", metadata.len(), modified.as_secs()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn batches_shrink_on_smaller_macs() {
        let gb = 1024 * 1024 * 1024;
        assert_eq!(batch_size(Some(8 * gb)), 2);
        assert_eq!(batch_size(Some(16 * gb)), 4);
        assert_eq!(batch_size(None), 4);
    }

    #[test]
    fn batch_answers_keep_per_chunk_failures() {
        let answer: Response = serde_json::from_str(
            r#"{"type":"batch_result","items":[{"text":"a","language":"de"},{"error":"bad"}],"elapsedMs":5}"#,
        )
        .unwrap();
        match answer {
            Response::BatchResult { items, .. } => {
                assert_eq!(items[0].text.as_deref(), Some("a"));
                assert_eq!(items[1].error.as_deref(), Some("bad"));
            }
            other => panic!("unexpected {other:?}"),
        }
    }

    #[test]
    fn deadlines_scale_with_audio_and_keep_their_floor() {
        let second = 16_000;
        assert_eq!(Backend::Gpu.run_deadline(second), Duration::from_secs(60));
        assert_eq!(Backend::Gpu.run_deadline(30 * second), Duration::from_secs(300));
        assert_eq!(Backend::Cpu.run_deadline(second), Duration::from_secs(300));
        assert_eq!(Backend::Cpu.run_deadline(60 * second), Duration::from_secs(1_200));
    }

    #[test]
    fn the_bundled_helper_comes_before_development_builds() {
        let paths = candidate_paths(
            None,
            Some(Path::new("/Applications/Murmela.app/Contents/MacOS")),
            Path::new("/src/src-tauri"),
        );
        assert_eq!(
            paths[0],
            Path::new("/Applications/Murmela.app/Contents/MacOS/../Resources/workers/transcribe/murmela-transcribe-worker")
        );
        let with_override = candidate_paths(Some(PathBuf::from("/tmp/helper")), None, Path::new("/src"));
        assert_eq!(with_override[0], Path::new("/tmp/helper"));
    }

    #[test]
    fn answers_parse_and_unknown_fields_are_ignored() {
        let result: Response = serde_json::from_str(
            r#"{"type":"result","text":"Hallo","language":"de","melMs":1.0,"encodeMs":2.0,"decodeMs":3.0,"footprintBytes":5}"#,
        )
        .unwrap();
        assert!(matches!(result, Response::Result { ref text, .. } if text == "Hallo"));
        let error: Response = serde_json::from_str(r#"{"type":"error","message":"x"}"#).unwrap();
        assert!(matches!(error, Response::Error { .. }));
    }

    /// Runs against the real helper and model when both are present:
    /// MURMELA_TRANSCRIBE_TEST_MODEL=/path/Qwen3-ASR-1.7B-Q6_K.gguf
    #[test]
    #[ignore]
    fn real_helper_decodes_and_survives_a_gpu_crash() {
        let model = PathBuf::from(std::env::var("MURMELA_TRANSCRIBE_TEST_MODEL").unwrap());
        let wav = std::env::var("MURMELA_TRANSCRIBE_TEST_WAV").unwrap();
        let audio = crate::audio_preprocess::decode_wav_file(Path::new(&wav)).unwrap();
        assert_eq!(audio.sample_rate_hz, 16_000);
        let mut decoder = GgufDecoder::load(&model).unwrap();
        let first = decoder.transcribe(&audio.samples, None, None).unwrap();
        assert!(!first.text.trim().is_empty());
        assert_eq!(decoder.backend(), Backend::Gpu);
        drop(decoder);
        // A GPU helper that aborts mid-run: the decoder retries on the CPU.
        std::env::set_var("MURMELA_TRANSCRIBE_FAULT", "gpu-abort");
        let mut decoder = GgufDecoder::load(&model).unwrap();
        let second = decoder.transcribe(&audio.samples, None, None).unwrap();
        std::env::remove_var("MURMELA_TRANSCRIBE_FAULT");
        assert_eq!(decoder.backend(), Backend::Cpu);
        assert!(!second.text.trim().is_empty());
    }
}
