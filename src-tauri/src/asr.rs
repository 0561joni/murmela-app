use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicI32, Ordering};
use std::sync::{Arc, Mutex};

use anyhow::{anyhow, bail, Context, Result};
use serde::{Deserialize, Serialize};
use uuid::Uuid;

use crate::audio_chunks::{
    plan_audio_chunks, plan_audio_chunks_with_splits, split_chunk_near_middle, AudioChunk,
};
use crate::audio_preprocess;
use crate::diarization::{DiarizationStatus, DiarizationTurn, TranscriptSpeaker};
use crate::model_metadata::ModelCapabilities;
use crate::qwen_asr::QwenAsrEngine;
use crate::settings::{LanguageMode, ModelProfile};
use crate::transcript_stitching::stitch_segments;
use crate::transcribe_helper::{GgufDecoder, RunOutput, RunRequest, VadKnobs, WhisperKnobs};
use crate::transcription_policy::{
    CONTROLLED_PROMPT_MAX_CHARS, CONTROLLED_PROMPT_RESET_SILENCE_MS, DIRECT_FILE_MAX_MS,
    MAX_CHUNK_MS, MIN_SPLIT_RETRY_MS,
};
use crate::transcription_quality::repetition_reason;
use crate::transcription_progress::{set_step, Step};

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct InstalledModel {
    pub id: String,
    pub engine: String,
    pub model_name: String,
    pub variant: String,
    pub local_path: String,
    pub size_bytes: i64,
    pub is_default: bool,
    pub profile: ModelProfile,
    #[serde(default)]
    pub capabilities: ModelCapabilities,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TranscriptSegment {
    pub id: String,
    pub start_ms: i64,
    pub end_ms: i64,
    pub text: String,
    pub language_code: String,
    pub segment_order: i32,
    pub confidence: Option<f32>,
    #[serde(default)]
    pub speaker_id: Option<String>,
    #[serde(default)]
    pub speaker_ids: Option<Vec<String>>,
    #[serde(default)]
    pub speaker_attribution: crate::speaker_reconciliation::SpeakerAttribution,
    #[serde(default)]
    pub speaker_confidence: Option<f32>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TranscriptResult {
    pub job_id: String,
    pub model_name: String,
    pub full_text: String,
    pub plain_text: String,
    pub timestamped_text: String,
    pub detected_languages: Vec<String>,
    pub segments: Vec<TranscriptSegment>,
    pub quality_status: TranscriptQualityStatus,
    pub recovered_region_count: i32,
    pub warnings: Vec<TranscriptWarning>,
    #[serde(default)]
    pub diarization_status: DiarizationStatus,
    #[serde(default)]
    pub diarization_model_id: Option<String>,
    #[serde(default)]
    pub diarization_source: crate::diarization::DiarizationSource,
    #[serde(default)]
    pub diarization_warning: Option<String>,
    #[serde(default)]
    pub diarization_policy_version: Option<u32>,
    #[serde(default)]
    pub diarization_clustering_threshold: Option<f32>,
    #[serde(default)]
    pub diarization_speaker_count_hint: Option<i32>,
    #[serde(default)]
    pub speakers: Vec<TranscriptSpeaker>,
    #[serde(default)]
    pub diarization_turns: Vec<DiarizationTurn>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TranscriptQualityStatus {
    Clean,
    Recovered,
    Partial,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TranscriptWarning {
    pub start_ms: i64,
    pub end_ms: i64,
    pub reason: String,
    pub attempts: i32,
    pub outcome: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct EngineErrorPayload {
    pub code: String,
    pub message: String,
}

pub fn engine_error_payload(error: &anyhow::Error) -> EngineErrorPayload {
    let message = error.to_string();
    let code = message
        .split_once(':')
        .map(|(candidate, _)| candidate)
        .filter(|candidate| {
            !candidate.is_empty()
                && candidate
                    .chars()
                    .all(|character| character.is_ascii_uppercase() || character == '_')
        })
        .map(|candidate| candidate.to_ascii_lowercase())
        .unwrap_or_else(|| "transcription_failed".to_string());
    EngineErrorPayload { code, message }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PreviewSourceKind {
    QuickDictate,
    FileUpload,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TranscriptionPreviewRequest {
    #[serde(default)]
    pub session_id: Option<String>,
    pub source_kind: PreviewSourceKind,
    pub profile: ModelProfile,
    pub selected_model_id: Option<String>,
    pub language_mode: LanguageMode,
    pub fixed_language: Option<String>,
    pub timestamps: bool,
    pub prefer_gpu: bool,
    pub file_path: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TranscriptionPreviewResponse {
    #[serde(default)]
    pub dictation_output: Option<crate::translation::DictationOutput>,
    pub source_kind: PreviewSourceKind,
    pub resolved_model: Option<InstalledModel>,
    pub result: Option<TranscriptResult>,
    pub error: Option<EngineErrorPayload>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct FileTranscriptionRequest {
    #[serde(default)]
    pub use_context: Option<crate::model_metadata::ModelUseContext>,
    pub profile: ModelProfile,
    pub selected_model_id: Option<String>,
    pub language_mode: LanguageMode,
    pub fixed_language: Option<String>,
    pub timestamps: bool,
    pub prefer_gpu: bool,
    pub file_path: String,
    #[serde(default)]
    pub context_prompt: Option<String>,
    #[serde(default)]
    pub context_terms: Vec<String>,
}

pub trait TranscriptionEngine: Send + Sync {
    fn list_models(&self) -> Result<Vec<InstalledModel>>;
    fn refresh_from_disk(&self) -> Result<Vec<InstalledModel>>;
    fn transcribe_file(
        &self,
        request: FileTranscriptionRequest,
        progress: Option<Arc<AtomicI32>>,
    ) -> Result<TranscriptResult>;
}

#[derive(Debug)]
pub struct LocalTranscriptionEngine {
    models_dir: PathBuf,
    models: Mutex<Vec<InstalledModel>>,
    whisper: SharedWhisperEngine,
    qwen: QwenAsrEngine,
}

impl LocalTranscriptionEngine {
    pub fn new(models_dir: PathBuf, models: Vec<InstalledModel>) -> Self {
        let whisper_models = models
            .iter()
            .filter(|model| model.engine == "whisper.cpp")
            .cloned()
            .collect();
        Self {
            models_dir: models_dir.clone(),
            models: Mutex::new(models),
            whisper: SharedWhisperEngine::new(models_dir.clone(), whisper_models),
            qwen: QwenAsrEngine::new(models_dir),
        }
    }

    pub fn release_resources(&self) {
        self.whisper.invalidate_context_cache();
        self.qwen.invalidate_context_cache();
        crate::final_pass::release();
    }

    fn resolve_model(
        &self,
        selected_model_id: Option<&str>,
        profile: ModelProfile,
    ) -> Result<InstalledModel> {
        let models = self.list_models()?;
        if let Some(model_id) = selected_model_id {
            if let Some(model) = models.iter().find(|model| model.id == model_id) {
                return Ok(model.clone());
            }
            if model_id == crate::qwen_asr::QWEN_MODEL_ID
                || model_id == crate::qwen_asr::QWEN_GGUF_MODEL_ID
            {
                return Err(anyhow!(
                    "MODEL_INCOMPLETE: Qwen3-ASR is not fully installed; resume or restart its model download"
                ));
            }
        }
        models
            .iter()
            .find(|model| model.profile == profile && model.is_default && !model.capabilities.streaming_transcription)
            .or_else(|| models.iter().find(|model| model.profile == profile && !model.capabilities.streaming_transcription))
            .cloned()
            .ok_or_else(|| {
                anyhow!(
                    "MODEL_MISSING: no local model is installed for profile {}",
                    to_profile_name(profile)
                )
            })
    }
}

impl LocalTranscriptionEngine {
    /// The model a batch request will run on, with the same validation as
    /// `transcribe_file`.
    pub(crate) fn model_for_request(
        &self,
        request: &FileTranscriptionRequest,
    ) -> Result<InstalledModel> {
        if request.selected_model_id.as_deref() == Some(crate::live_pair::MODEL_ID) {
            return Err(anyhow!("MODEL_CONTEXT_UNSUPPORTED: Live dictation only works while you record, with the shortcut or the record button. Choose another engine for files."));
        }
        let model = self.resolve_model(request.selected_model_id.as_deref(), request.profile)?;
        if model.capabilities.streaming_transcription {
            return Err(anyhow!("MODEL_CONTEXT_UNSUPPORTED: Choose a model that supports this transcription workflow."));
        }
        if let Some(use_context) = request.use_context {
            if !model.capabilities.supported_contexts.contains(&use_context) {
                return Err(anyhow!(
                    "MODEL_CONTEXT_UNSUPPORTED: {} is not available for {:?}",
                    model.model_name,
                    use_context
                ));
            }
        }
        Ok(model)
    }

    /// Load the request's model into this process's cache without decoding, so
    /// the next `transcribe_file` with the same model starts immediately. Native
    /// worker engines start a fresh process per transcription and have nothing
    /// to keep warm here.
    pub fn preload(&self, request: &FileTranscriptionRequest) -> Result<()> {
        let _work = crate::shutdown::begin_work(true)?;
        let model = self.model_for_request(request)?;
        match model.engine.as_str() {
            "whisper.cpp" => {
                self.qwen.invalidate_context_cache();
                self.whisper.preload(&model, request.prefer_gpu)
            }
            "qwen3_asr_c" | crate::qwen_asr::QWEN_GGUF_ENGINE => {
                self.whisper.invalidate_context_cache();
                self.qwen.preload(&model)
            }
            _ => Ok(()),
        }
    }
}

/// Engines whose model stays loaded inside the persistent transcription worker.
pub fn engine_supports_preload(engine: &str) -> bool {
    matches!(engine, "whisper.cpp" | "qwen3_asr_c" | crate::qwen_asr::QWEN_GGUF_ENGINE)
}

impl TranscriptionEngine for LocalTranscriptionEngine {
    fn list_models(&self) -> Result<Vec<InstalledModel>> {
        Ok(self
            .models
            .lock()
            .map_err(|_| anyhow!("model registry poisoned"))?
            .clone())
    }

    fn refresh_from_disk(&self) -> Result<Vec<InstalledModel>> {
        let refreshed = discover_installed_models(&self.models_dir)?;
        *self
            .models
            .lock()
            .map_err(|_| anyhow!("model registry poisoned"))? = refreshed.clone();
        let _ = self.whisper.refresh_from_disk()?;
        self.qwen.invalidate_context_cache();
        Ok(refreshed)
    }

    fn transcribe_file(
        &self,
        mut request: FileTranscriptionRequest,
        progress: Option<Arc<AtomicI32>>,
    ) -> Result<TranscriptResult> {
        let _work = crate::shutdown::begin_work(true)?;
        let model = self.model_for_request(&request)?;
        request.selected_model_id = Some(model.id.clone());
        match model.engine.as_str() {
            "whisper.cpp" => {
                self.qwen.invalidate_context_cache();
                self.whisper.transcribe_file(request, progress)
            }
            "qwen3_asr_c" | crate::qwen_asr::QWEN_GGUF_ENGINE => {
                self.whisper.invalidate_context_cache();
                let prepared =
                    audio_preprocess::decode_audio_file(Path::new(&request.file_path))
                        .with_context(|| format!("failed to prepare {}", request.file_path))?;
                let vad_model_path =
                    crate::model_downloads::installed_vad_model_path(&self.models_dir);
                self.qwen.transcribe(
                    &model,
                    &prepared,
                    &request,
                    progress,
                    vad_model_path.as_deref(),
                )
            }
            "moss-transcribe-cpp" | "vibevoice-mlx" | crate::model_metadata::MOSS_GGUF_ENGINE => {
                self.whisper.invalidate_context_cache();
                self.qwen.invalidate_context_cache();
                crate::native_asr::transcribe_with_native_worker(
                    &model,
                    &request,
                    progress,
                    &self.models_dir,
                )
            }
            engine => Err(anyhow!(
                "MODEL_ENGINE_UNSUPPORTED: unsupported engine '{engine}'"
            )),
        }
    }
}

/// A loaded Whisper context kept alive between transcriptions so we don't pay
/// the (large) model-load + GPU-allocation cost on every dictation.
struct CachedContext {
    model_path: String,
    use_gpu: bool,
    context: Arc<WhisperContext>,
}

#[derive(Debug)]
pub struct SharedWhisperEngine {
    models_dir: PathBuf,
    models: Mutex<Vec<InstalledModel>>,
    // Single-slot cache: reused while the same (model, gpu) is requested,
    // rebuilt on change. See `obtain_context`.
    context_cache: Mutex<Option<CachedContext>>,
}

impl std::fmt::Debug for CachedContext {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("CachedContext")
            .field("model_path", &self.model_path)
            .field("use_gpu", &self.use_gpu)
            .finish()
    }
}

impl SharedWhisperEngine {
    pub fn new(models_dir: PathBuf, models: Vec<InstalledModel>) -> Self {
        Self {
            models_dir,
            models: Mutex::new(models),
            context_cache: Mutex::new(None),
        }
    }

    /// Return a loaded context for `(model, use_gpu)`, reusing the cached one
    /// when the key matches. The cache holds a single slot; switching models or
    /// GPU mode drops the previous context first to free its memory.
    fn obtain_context(&self, model: &InstalledModel, use_gpu: bool) -> Result<Arc<WhisperContext>> {
        let mut cache = self
            .context_cache
            .lock()
            .map_err(|_| anyhow!("whisper context cache poisoned"))?;
        if let Some(cached) = cache.as_ref() {
            if cached.model_path == model.local_path && cached.use_gpu == use_gpu {
                return Ok(Arc::clone(&cached.context));
            }
        }
        // Drop any previous context before allocating the new one.
        *cache = None;
        let context = Arc::new(create_whisper_context(model, use_gpu)?);
        *cache = Some(CachedContext {
            model_path: model.local_path.clone(),
            use_gpu,
            context: Arc::clone(&context),
        });
        Ok(context)
    }

    /// Load the context `transcribe_file` will ask for first (GPU when
    /// preferred and available, CPU otherwise).
    pub(crate) fn preload(&self, model: &InstalledModel, prefer_gpu: bool) -> Result<()> {
        if prefer_gpu && self.obtain_context(model, true).is_ok() {
            return Ok(());
        }
        self.obtain_context(model, false).map(|_| ())
    }

    pub(crate) fn invalidate_context_cache(&self) {
        if let Ok(mut cache) = self.context_cache.lock() {
            *cache = None;
        }
    }

    fn resolve_model(
        &self,
        selected_model_id: Option<&str>,
        profile: ModelProfile,
    ) -> Result<InstalledModel> {
        let models = self.list_models()?;
        if let Some(model_id) = selected_model_id {
            if let Some(model) = models.iter().find(|model| model.id == model_id) {
                return Ok(model.clone());
            }
        }

        models
            .iter()
            .find(|model| model.profile == profile && model.is_default)
            .or_else(|| models.iter().find(|model| model.profile == profile))
            .cloned()
            .ok_or_else(|| {
                anyhow!(
                    "MODEL_MISSING: no whisper.cpp model is installed for profile {}",
                    to_profile_name(profile)
                )
            })
    }
}

impl TranscriptionEngine for SharedWhisperEngine {
    fn list_models(&self) -> Result<Vec<InstalledModel>> {
        Ok(self
            .models
            .lock()
            .map_err(|_| anyhow!("model registry poisoned"))?
            .clone())
    }

    fn refresh_from_disk(&self) -> Result<Vec<InstalledModel>> {
        let refreshed = discover_whisper_models(&self.models_dir)?;
        *self
            .models
            .lock()
            .map_err(|_| anyhow!("model registry poisoned"))? = refreshed.clone();
        // A model file may have been replaced/removed; drop the cached context
        // so the next transcription reloads from disk.
        self.invalidate_context_cache();
        Ok(refreshed)
    }

    fn transcribe_file(
        &self,
        request: FileTranscriptionRequest,
        progress: Option<Arc<AtomicI32>>,
    ) -> Result<TranscriptResult> {
        let model = self.resolve_model(request.selected_model_id.as_deref(), request.profile)?;
        let prepared = audio_preprocess::decode_audio_file(Path::new(&request.file_path))
            .with_context(|| format!("failed to prepare {}", request.file_path))?;
        let use_gpu = request.prefer_gpu;
        let vad_model_path = crate::model_downloads::installed_vad_model_path(&self.models_dir);

        let (context, gpu_active) = if use_gpu {
            match self.obtain_context(&model, true) {
                Ok(ctx) => (ctx, true),
                Err(_) => (self.obtain_context(&model, false)?, false),
            }
        } else {
            (self.obtain_context(&model, false)?, false)
        };

        let transcript = run_whisper(
            context.as_ref(),
            &model,
            &prepared,
            &request,
            &progress,
            vad_model_path.as_deref(),
        )
        .or_else(|error| {
            if gpu_active && !crate::shutdown::is_shutting_down() {
                let cpu_context = self
                    .obtain_context(&model, false)
                    .with_context(|| format!("{}; CPU context creation also failed", error))?;
                run_whisper(
                    cpu_context.as_ref(),
                    &model,
                    &prepared,
                    &request,
                    &progress,
                    vad_model_path.as_deref(),
                )
                .with_context(|| format!("{}; CPU fallback also failed", error))
            } else {
                Err(error)
            }
        })?;
        Ok(transcript)
    }
}

pub fn discover_whisper_models(models_dir: &Path) -> Result<Vec<InstalledModel>> {
    fs::create_dir_all(models_dir)?;
    let mut models = Vec::new();
    for entry in fs::read_dir(models_dir)? {
        let entry = entry?;
        let path = entry.path();
        if !path.is_file() {
            continue;
        }
        if path.extension().and_then(|value| value.to_str()) != Some("bin") {
            continue;
        }
        let metadata = entry.metadata()?;
        if metadata.len() < 1024 * 1024 {
            continue;
        }

        let model_name = entry.file_name().to_string_lossy().to_string();
        // Any other whisper.cpp file added by hand is listed as a custom model,
        // including Tiny after its one-time retirement (use at your own risk).
        if model_name.to_ascii_lowercase().contains("silero")
            || model_name.to_ascii_lowercase().contains("vad")
        {
            continue;
        }
        let profile = profile_for_model_name(&model_name);
        models.push(InstalledModel {
            id: model_id_from_name(&model_name),
            engine: "whisper.cpp".to_string(),
            variant: to_profile_name(profile).to_string(),
            model_name,
            local_path: path.display().to_string(),
            size_bytes: metadata.len() as i64,
            is_default: is_default_model(&path),
            profile,
            capabilities: ModelCapabilities::standard_asr(),
        });
    }

    models.sort_by(|left, right| left.model_name.cmp(&right.model_name));
    Ok(models)
}

pub fn discover_installed_models(models_dir: &Path) -> Result<Vec<InstalledModel>> {
    let mut models = discover_whisper_models(models_dir)?;
    if let Some(qwen) = crate::qwen_asr::discover_model(models_dir)? {
        models.push(qwen);
    }
    if let Some(qwen) = crate::qwen_asr::discover_gguf_model(models_dir)? {
        models.push(qwen);
    }
    models.extend(crate::model_downloads::discover_native_asr_models(
        models_dir,
    ));
    models.sort_by(|left, right| left.model_name.cmp(&right.model_name));
    Ok(models)
}

/// A Whisper model behind the transcribe.cpp helper (`murmela-transcribe-worker`,
/// R4/D4): one helper process per loaded model, Metal with a CPU retry after a
/// GPU crash or hang. transcribe.cpp reads whisper.cpp's `.bin` files as they
/// are, so installed models keep working. It decodes greedily with Whisper's
/// temperature fallback; the bench showed no loss against whisper.cpp's beam
/// search on long files (plan D4).
pub(crate) struct WhisperContext {
    decoder: Mutex<GgufDecoder>,
}

impl WhisperContext {
    fn load(model: &InstalledModel, use_gpu: bool) -> Result<Self> {
        let decoder = GgufDecoder::load_with(
            Path::new(&model.local_path),
            "WHISPER_INFERENCE_FAILED",
            !use_gpu,
        )
        .with_context(|| format!("failed to load model {}", model.model_name))?;
        Ok(Self {
            decoder: Mutex::new(decoder),
        })
    }

    fn decode(&self, samples: &[f32], request: &RunRequest<'_>) -> Result<RunOutput> {
        self.decoder
            .lock()
            .map_err(|_| anyhow!("whisper decoder lock poisoned"))?
            .transcribe_with(samples, request)
    }
}

fn create_whisper_context(model: &InstalledModel, use_gpu: bool) -> Result<WhisperContext> {
    WhisperContext::load(model, use_gpu)
}

/// Whisper for the short stretches another engine could not transcribe (where
/// VibeVoice kept looping). The smallest installed Whisper model that is
/// still accurate is used: Large v3 Turbo when it is there.
pub(crate) struct WhisperFallback {
    model: InstalledModel,
    context: WhisperContext,
    vad_model_path: Option<PathBuf>,
}

impl WhisperFallback {
    pub(crate) fn load(models_dir: &Path, prefer_gpu: bool) -> Result<Self> {
        let models = discover_whisper_models(models_dir)?;
        let model = models
            .iter()
            .find(|model| model.model_name.contains("turbo"))
            .or_else(|| models.iter().find(|model| model.is_default))
            .or_else(|| models.first())
            .cloned()
            .ok_or_else(|| anyhow!("MODEL_MISSING: no Whisper model is installed"))?;
        let context = if prefer_gpu {
            create_whisper_context(&model, true).or_else(|_| create_whisper_context(&model, false))?
        } else {
            create_whisper_context(&model, false)?
        };
        Ok(Self {
            model,
            context,
            vad_model_path: crate::model_downloads::installed_vad_model_path(models_dir),
        })
    }

    /// The segments heard in `audio`, times relative to its start; none when
    /// Whisper hears no speech.
    pub(crate) fn transcribe(
        &self,
        audio: &audio_preprocess::PreparedAudio,
        request: &FileTranscriptionRequest,
    ) -> Result<Vec<TranscriptSegment>> {
        let mut request = request.clone();
        request.selected_model_id = Some(self.model.id.clone());
        request.timestamps = true;
        match run_whisper(
            &self.context,
            &self.model,
            audio,
            &request,
            &None,
            self.vad_model_path.as_deref(),
        ) {
            Ok(result) => Ok(result.segments),
            Err(error) if error.to_string().starts_with("TRANSCRIPTION_EMPTY") => Ok(Vec::new()),
            Err(error) => Err(error),
        }
    }
}

#[derive(Debug, Clone)]
struct DecodeOptions {
    temperature: f32,
    initial_prompt: Option<String>,
    repetition_watchdog: bool,
}

impl DecodeOptions {
    fn direct(initial_prompt: Option<String>) -> Self {
        Self {
            temperature: 0.0,
            initial_prompt,
            repetition_watchdog: false,
        }
    }

    fn resilient(temperature: f32, initial_prompt: Option<String>) -> Self {
        Self {
            temperature,
            initial_prompt,
            repetition_watchdog: true,
        }
    }
}

#[derive(Clone)]
struct ProgressReporter {
    progress: Arc<AtomicI32>,
    start_percent: f32,
    end_percent: f32,
}

impl ProgressReporter {
    fn full(progress: Arc<AtomicI32>) -> Self {
        Self {
            progress,
            start_percent: 0.0,
            end_percent: 100.0,
        }
    }

    fn for_range(progress: Arc<AtomicI32>, start_percent: f32, end_percent: f32) -> Self {
        Self {
            progress,
            start_percent,
            end_percent,
        }
    }

    fn report(&self, local_percent: i32) {
        let local = (local_percent as f32).clamp(0.0, 100.0) / 100.0;
        let mapped = self.start_percent + (self.end_percent - self.start_percent) * local;
        self.progress
            .fetch_max(mapped.round() as i32, Ordering::Relaxed);
    }
}

fn run_resilient_whisper(
    context: &WhisperContext,
    model: &InstalledModel,
    prepared: &audio_preprocess::PreparedAudio,
    request: &FileTranscriptionRequest,
    progress: &Option<Arc<AtomicI32>>,
    vad_model_path: Option<&Path>,
) -> Result<TranscriptResult> {
    crate::shutdown::ensure_running()?;
    set_step(Step::FindingPauses);
    // Whisper writes text into silence ("you", "Amen."), so stretches where
    // VAD hears no speech are not decoded at all (plan D4).
    let speech = vad_model_path.and_then(|path| detect_vad_speech(path, prepared).ok());
    let preferred_splits = speech
        .as_deref()
        .map(|speech| speech_boundaries(speech, prepared.samples.len()))
        .unwrap_or_default();
    let chunks = if preferred_splits.is_empty() {
        plan_audio_chunks(&prepared.samples, prepared.sample_rate_hz)
    } else {
        plan_audio_chunks_with_splits(
            &prepared.samples,
            prepared.sample_rate_hz,
            &preferred_splits,
        )
    };
    set_step(Step::Transcribing);
    if chunks.is_empty() {
        return Err(anyhow!(
            "TRANSCRIPTION_EMPTY: prepared audio had no samples"
        ));
    }

    let job_id = Uuid::new_v4().to_string();
    let total_samples = prepared.samples.len().max(1) as f32;
    let mut accepted_segments = Vec::new();
    let mut warnings = Vec::new();
    let mut prompt_allowed = true;
    let dictionary_prompt = whisper_dictionary_prompt(&request.context_terms);

    for chunk in chunks {
        if speech
            .as_deref()
            .is_some_and(|speech| !chunk_has_speech(speech, chunk))
        {
            continue;
        }
        let start_percent = chunk.start_sample as f32 / total_samples * 100.0;
        let end_percent = chunk.end_sample as f32 / total_samples * 100.0;
        let reporter = progress
            .clone()
            .map(|progress| ProgressReporter::for_range(progress, start_percent, end_percent));
        let continuity = if prompt_allowed && matches!(request.language_mode, LanguageMode::Fixed) {
            controlled_prompt(&accepted_segments, chunk.start_ms(prepared.sample_rate_hz))
        } else {
            None
        };
        let prompt = combine_whisper_prompts(dictionary_prompt.as_deref(), continuity);

        match decode_audio_chunk(
            context,
            model,
            prepared,
            request,
            chunk,
            reporter.as_ref(),
            DecodeOptions::resilient(0.0, prompt),
        ) {
            Ok(mut result) => {
                shift_segments(
                    &mut result.segments,
                    chunk.start_ms(prepared.sample_rate_hz),
                    chunk.end_ms(prepared.sample_rate_hz),
                );
                accepted_segments.extend(result.segments);
                prompt_allowed = true;
            }
            Err(primary_error) if is_recoverable_decode_error(&primary_error) => {
                match decode_audio_chunk(
                    context,
                    model,
                    prepared,
                    request,
                    chunk,
                    reporter.as_ref(),
                    DecodeOptions::resilient(0.2, None),
                ) {
                    Ok(mut result) => {
                        shift_segments(
                            &mut result.segments,
                            chunk.start_ms(prepared.sample_rate_hz),
                            chunk.end_ms(prepared.sample_rate_hz),
                        );
                        accepted_segments.extend(result.segments);
                        warnings.push(TranscriptWarning {
                            start_ms: chunk.start_ms(prepared.sample_rate_hz),
                            end_ms: chunk.end_ms(prepared.sample_rate_hz),
                            reason: clean_decode_error(&primary_error),
                            attempts: 2,
                            outcome: "recovered".to_string(),
                        });
                        prompt_allowed = false;
                    }
                    Err(retry_error) if is_recoverable_decode_error(&retry_error) => {
                        let split_recovered = recover_split_chunk(
                            context,
                            model,
                            prepared,
                            request,
                            chunk,
                            reporter.as_ref(),
                            &mut accepted_segments,
                            &mut warnings,
                            &retry_error,
                        )?;
                        if !split_recovered {
                            add_gap_segment(
                                &job_id,
                                chunk,
                                prepared.sample_rate_hz,
                                &mut accepted_segments,
                            );
                            warnings.push(TranscriptWarning {
                                start_ms: chunk.start_ms(prepared.sample_rate_hz),
                                end_ms: chunk.end_ms(prepared.sample_rate_hz),
                                reason: clean_decode_error(&retry_error),
                                attempts: 3,
                                outcome: "skipped".to_string(),
                            });
                        }
                        prompt_allowed = false;
                    }
                    Err(error) => return Err(error),
                }
            }
            Err(error) => return Err(error),
        }
    }

    if let Some(progress) = progress {
        progress.store(100, Ordering::Relaxed);
    }

    let segments = stitch_segments(accepted_segments);
    if segments.is_empty() {
        return Err(anyhow!("TRANSCRIPTION_EMPTY: whisper produced no segments"));
    }

    Ok(build_transcript_result(job_id, model, segments, warnings))
}

fn decode_audio_chunk(
    context: &WhisperContext,
    model: &InstalledModel,
    prepared: &audio_preprocess::PreparedAudio,
    request: &FileTranscriptionRequest,
    chunk: AudioChunk,
    reporter: Option<&ProgressReporter>,
    options: DecodeOptions,
) -> Result<TranscriptResult> {
    crate::shutdown::ensure_running()?;
    let chunk_audio = audio_preprocess::PreparedAudio {
        sample_rate_hz: prepared.sample_rate_hz,
        channels: prepared.channels,
        samples: prepared.samples[chunk.start_sample..chunk.end_sample].to_vec(),
    };

    // Auto language: Whisper detects the language of this (<30 s) chunk and
    // transcribes it in the same call.
    run_whisper_decode(
        context,
        model,
        &chunk_audio,
        request,
        None,
        reporter,
        options,
    )
}

pub(crate) fn detect_vad_splits(
    vad_model_path: &Path,
    prepared: &audio_preprocess::PreparedAudio,
) -> Result<Vec<usize>> {
    let speech = detect_vad_speech(vad_model_path, prepared)?;
    Ok(speech_boundaries(&speech, prepared.samples.len()))
}

/// Speech in `prepared` as `[start, end)` sample ranges: Silero v6.2 in the
/// transcribe.cpp helper, which reads whisper.cpp's `ggml-silero-v6.2.0.bin`.
pub(crate) fn detect_vad_speech(
    vad_model_path: &Path,
    prepared: &audio_preprocess::PreparedAudio,
) -> Result<Vec<(usize, usize)>> {
    crate::transcribe_helper::vad_segments(
        vad_model_path,
        &prepared.samples,
        &VadKnobs {
            min_speech_ms: Some(150),
            min_silence_ms: Some(300),
            max_speech_ms: Some(28_000),
            speech_pad_ms: Some(120),
            ..VadKnobs::default()
        },
    )
    .context("failed to analyze speech boundaries")
}

fn speech_boundaries(speech: &[(usize, usize)], total_samples: usize) -> Vec<usize> {
    let mut boundaries = Vec::new();
    for &(start, end) in speech {
        for sample in [start, end] {
            if sample > 0 && sample < total_samples {
                boundaries.push(sample);
            }
        }
    }
    boundaries.sort_unstable();
    boundaries.dedup();
    boundaries
}

/// Whether any speech range overlaps the chunk.
fn chunk_has_speech(speech: &[(usize, usize)], chunk: AudioChunk) -> bool {
    speech
        .iter()
        .any(|&(start, end)| start < chunk.end_sample && end > chunk.start_sample)
}

#[allow(clippy::too_many_arguments)]
fn recover_split_chunk(
    context: &WhisperContext,
    model: &InstalledModel,
    prepared: &audio_preprocess::PreparedAudio,
    request: &FileTranscriptionRequest,
    chunk: AudioChunk,
    reporter: Option<&ProgressReporter>,
    accepted_segments: &mut Vec<TranscriptSegment>,
    warnings: &mut Vec<TranscriptWarning>,
    source_error: &anyhow::Error,
) -> Result<bool> {
    if chunk.duration_ms(prepared.sample_rate_hz) < MIN_SPLIT_RETRY_MS * 2 {
        return Ok(false);
    }
    let Some((left, right)) =
        split_chunk_near_middle(&prepared.samples, chunk, prepared.sample_rate_hz)
    else {
        return Ok(false);
    };

    let mut recovered_any = false;
    let mut skipped_any = false;
    for piece in [left, right] {
        match decode_audio_chunk(
            context,
            model,
            prepared,
            request,
            piece,
            reporter,
            DecodeOptions::resilient(0.2, None),
        ) {
            Ok(mut result) => {
                shift_segments(
                    &mut result.segments,
                    piece.start_ms(prepared.sample_rate_hz),
                    piece.end_ms(prepared.sample_rate_hz),
                );
                accepted_segments.extend(result.segments);
                recovered_any = true;
            }
            Err(error) if is_recoverable_decode_error(&error) => {
                add_gap_segment(
                    "recovery",
                    piece,
                    prepared.sample_rate_hz,
                    accepted_segments,
                );
                warnings.push(TranscriptWarning {
                    start_ms: piece.start_ms(prepared.sample_rate_hz),
                    end_ms: piece.end_ms(prepared.sample_rate_hz),
                    reason: clean_decode_error(&error),
                    attempts: 3,
                    outcome: "skipped".to_string(),
                });
                skipped_any = true;
            }
            Err(error) => return Err(error),
        }
    }

    if recovered_any {
        warnings.push(TranscriptWarning {
            start_ms: chunk.start_ms(prepared.sample_rate_hz),
            end_ms: chunk.end_ms(prepared.sample_rate_hz),
            reason: clean_decode_error(source_error),
            attempts: 3,
            outcome: if skipped_any {
                "partially_recovered".to_string()
            } else {
                "recovered".to_string()
            },
        });
    }
    Ok(recovered_any || skipped_any)
}

fn shift_segments(segments: &mut [TranscriptSegment], offset_ms: i64, chunk_end_ms: i64) {
    for segment in segments {
        segment.start_ms = (segment.start_ms + offset_ms).clamp(offset_ms, chunk_end_ms);
        segment.end_ms = (segment.end_ms + offset_ms).clamp(segment.start_ms, chunk_end_ms);
    }
}

fn add_gap_segment(
    job_id: &str,
    chunk: AudioChunk,
    sample_rate_hz: u32,
    segments: &mut Vec<TranscriptSegment>,
) {
    let start_ms = chunk.start_ms(sample_rate_hz);
    let end_ms = chunk.end_ms(sample_rate_hz);
    segments.push(TranscriptSegment {
        id: format!("{job_id}:gap:{start_ms}"),
        start_ms,
        end_ms,
        text: format!(
            "[Unclear audio {}–{}]",
            crate::output_format::clock_ms(start_ms),
            crate::output_format::clock_ms(end_ms)
        ),
        language_code: "und".to_string(),
        segment_order: 0,
        confidence: None,
        speaker_id: None,
        speaker_ids: None,
        speaker_attribution: crate::speaker_reconciliation::SpeakerAttribution::None,
        speaker_confidence: None,
    });
}

fn controlled_prompt(segments: &[TranscriptSegment], chunk_start_ms: i64) -> Option<String> {
    let last = segments.last()?;
    if chunk_start_ms - last.end_ms > CONTROLLED_PROMPT_RESET_SILENCE_MS {
        return None;
    }

    let combined = segments
        .iter()
        .rev()
        .take(2)
        .rev()
        .map(|segment| segment.text.as_str())
        .collect::<Vec<_>>()
        .join(" ");
    let chars = combined.chars().collect::<Vec<_>>();
    let start = chars.len().saturating_sub(CONTROLLED_PROMPT_MAX_CHARS);
    let prompt = chars[start..].iter().collect::<String>().trim().to_string();
    (!prompt.is_empty()).then_some(prompt)
}

/// transcribe.cpp keeps at most 223 prompt tokens, taken from the end, so
/// the highest-priority terms go last to survive truncation. The prompt only
/// conditions the first 30 s window, and no text is carried from one window
/// into the next. About 400 characters is 100–130 tokens.
const WHISPER_DICTIONARY_PROMPT_MAX_CHARS: usize = 400;
const WHISPER_COMBINED_PROMPT_MAX_CHARS: usize = 500;

pub(crate) fn whisper_dictionary_prompt(terms: &[String]) -> Option<String> {
    let mut included: Vec<&str> = Vec::new();
    let mut length = 0usize;
    for term in terms {
        let term = term.trim();
        if term.is_empty() {
            continue;
        }
        let added = term.chars().count() + if included.is_empty() { 0 } else { 2 };
        if length + added + 1 > WHISPER_DICTIONARY_PROMPT_MAX_CHARS {
            continue;
        }
        length += added;
        included.push(term);
    }
    if included.is_empty() {
        return None;
    }
    included.reverse();
    Some(format!("{}.", included.join(", ")))
}

fn combine_whisper_prompts(dictionary: Option<&str>, continuity: Option<String>) -> Option<String> {
    match (dictionary, continuity) {
        (None, continuity) => continuity,
        (Some(dictionary), None) => Some(dictionary.to_string()),
        (Some(dictionary), Some(continuity)) => {
            let budget = WHISPER_COMBINED_PROMPT_MAX_CHARS
                .saturating_sub(dictionary.chars().count() + 1);
            let chars = continuity.chars().collect::<Vec<_>>();
            let tail = chars[chars.len().saturating_sub(budget)..]
                .iter()
                .collect::<String>();
            let tail = tail.trim();
            if tail.is_empty() {
                Some(dictionary.to_string())
            } else {
                Some(format!("{dictionary} {tail}"))
            }
        }
    }
}

fn is_recoverable_decode_error(error: &anyhow::Error) -> bool {
    let message = error.to_string();
    message.contains("DECODER_REPETITION") || is_prompt_leakage(error)
}

/// The decode returned the dictionary prompt instead of speech; decode again
/// without the prompt.
fn is_prompt_leakage(error: &anyhow::Error) -> bool {
    error.to_string().contains("PROMPT_LEAKAGE")
}

fn clean_decode_error(error: &anyhow::Error) -> String {
    let message = error.to_string();
    message
        .strip_prefix("DECODER_REPETITION: ")
        .or_else(|| message.strip_prefix("PROMPT_LEAKAGE: "))
        .unwrap_or(&message)
        .to_string()
}

pub(crate) fn build_transcript_result(
    job_id: String,
    model: &InstalledModel,
    segments: Vec<TranscriptSegment>,
    warnings: Vec<TranscriptWarning>,
) -> TranscriptResult {
    build_transcript_result_named(job_id, &model.model_name, segments, warnings)
}

pub(crate) fn build_transcript_result_named(
    job_id: String,
    model_name: &str,
    mut segments: Vec<TranscriptSegment>,
    warnings: Vec<TranscriptWarning>,
) -> TranscriptResult {
    for (index, segment) in segments.iter_mut().enumerate() {
        segment.id = format!("{job_id}:{index}");
        segment.segment_order = index as i32;
    }
    let plain_text = segments
        .iter()
        .map(|segment| segment.text.as_str())
        .collect::<Vec<_>>()
        .join(" ")
        .trim()
        .to_string();
    let timestamped_text = segments
        .iter()
        .map(|segment| {
            format!(
                "[{} - {}] {}: {}",
                crate::output_format::clock_ms(segment.start_ms),
                crate::output_format::clock_ms(segment.end_ms),
                segment.language_code,
                segment.text
            )
        })
        .collect::<Vec<_>>()
        .join("\n");
    let mut detected_languages = Vec::new();
    for segment in &segments {
        if segment.language_code != "und" && !detected_languages.contains(&segment.language_code) {
            detected_languages.push(segment.language_code.clone());
        }
    }
    let partial = warnings
        .iter()
        .any(|warning| warning.outcome == "skipped" || warning.outcome == "partially_recovered");
    let quality_status = if partial {
        TranscriptQualityStatus::Partial
    } else if warnings.is_empty() {
        TranscriptQualityStatus::Clean
    } else {
        TranscriptQualityStatus::Recovered
    };
    let recovered_region_count = warnings
        .iter()
        .filter(|warning| warning.outcome != "skipped")
        .count() as i32;

    TranscriptResult {
        job_id,
        model_name: model_name.to_string(),
        full_text: plain_text.clone(),
        plain_text,
        timestamped_text,
        detected_languages,
        segments,
        quality_status,
        recovered_region_count,
        warnings,
        diarization_status: DiarizationStatus::NotRequested,
        diarization_model_id: None,
        diarization_source: crate::diarization::DiarizationSource::None,
        diarization_warning: None,
        diarization_policy_version: None,
        diarization_clustering_threshold: None,
        diarization_speaker_count_hint: None,
        speakers: Vec::new(),
        diarization_turns: Vec::new(),
    }
}

fn run_whisper(
    context: &WhisperContext,
    model: &InstalledModel,
    prepared: &audio_preprocess::PreparedAudio,
    request: &FileTranscriptionRequest,
    progress: &Option<Arc<AtomicI32>>,
    vad_model_path: Option<&Path>,
) -> Result<TranscriptResult> {
    crate::shutdown::ensure_running()?;
    let duration_ms =
        (prepared.samples.len() as u128 * 1000 / prepared.sample_rate_hz.max(1) as u128) as i64;
    if duration_ms > MAX_CHUNK_MS && !request.timestamps {
        // A dictation longer than one window is decoded like a file: with
        // segment timestamps, Whisper's long-form decoding follows them
        // across the 30 s edge. Without them a whole sentence at the edge
        // was lost (plan D4, de-s13); past 60 s it is cut at pauses.
        let mut long = request.clone();
        long.timestamps = true;
        return run_whisper(context, model, prepared, &long, progress, vad_model_path);
    }
    if duration_ms > DIRECT_FILE_MAX_MS && request.timestamps {
        return run_resilient_whisper(context, model, prepared, request, progress, vad_model_path);
    }
    // Whisper writes text into silence and noise ("you", "Amen."); the old
    // engine dropped segments it judged 80 % silent. transcribe.cpp has no
    // per-segment score, so ask VAD first (plan D4: no speech in any noise
    // test, speech in all 202 corpus clips). A VAD failure decodes anyway.
    if let Some(Ok(speech)) = vad_model_path.map(|path| detect_vad_speech(path, prepared)) {
        if speech.is_empty() {
            bail!("TRANSCRIPTION_EMPTY: no speech found");
        }
    }
    set_step(Step::Transcribing);

    let reporter = progress.clone().map(ProgressReporter::full);
    let mut dictionary_prompt = whisper_dictionary_prompt(&request.context_terms);
    let first_attempt = match run_whisper_once(
        context,
        model,
        prepared,
        request,
        None,
        reporter.as_ref(),
        DecodeOptions::direct(dictionary_prompt.clone()),
    ) {
        Err(error) if is_prompt_leakage(&error) => {
            eprintln!("[asr] {error:#}; decoding again without the dictionary prompt");
            dictionary_prompt = None;
            run_whisper_once(
                context,
                model,
                prepared,
                request,
                None,
                reporter.as_ref(),
                DecodeOptions::direct(None),
            )?
        }
        other => other?,
    };
    if !first_attempt.segments.is_empty() {
        if request.timestamps
            && repetition_reason(
                first_attempt
                    .segments
                    .iter()
                    .map(|segment| (segment.start_ms, segment.end_ms, segment.text.as_str())),
            )
            .is_some()
        {
            return run_resilient_whisper(
                context,
                model,
                prepared,
                request,
                progress,
                vad_model_path,
            );
        }
        return Ok(first_attempt);
    }

    let detected_language = first_attempt
        .detected_languages
        .first()
        .cloned()
        .filter(|language| language != "und" && language != "unknown");

    if matches!(request.language_mode, LanguageMode::Auto) {
        if let Some(language) = detected_language.clone() {
            let retry = run_whisper_once(
                context,
                model,
                prepared,
                request,
                Some(language),
                reporter.as_ref(),
                DecodeOptions::direct(dictionary_prompt.clone()),
            )?;
            if !retry.segments.is_empty() {
                if request.timestamps
                    && repetition_reason(
                        retry.segments.iter().map(|segment| {
                            (segment.start_ms, segment.end_ms, segment.text.as_str())
                        }),
                    )
                    .is_some()
                {
                    return run_resilient_whisper(
                        context,
                        model,
                        prepared,
                        request,
                        progress,
                        vad_model_path,
                    );
                }
                return Ok(retry);
            }
        }
    }

    if !request.timestamps {
        let mut timestamp_retry_request = request.clone();
        timestamp_retry_request.timestamps = true;
        let retry = run_whisper_once(
            context,
            model,
            prepared,
            &timestamp_retry_request,
            detected_language.clone(),
            reporter.as_ref(),
            DecodeOptions::direct(dictionary_prompt.clone()),
        )?;
        if !retry.segments.is_empty() {
            return Ok(retry);
        }
    }

    Err(anyhow!("TRANSCRIPTION_EMPTY: whisper produced no segments"))
}

fn run_whisper_once(
    context: &WhisperContext,
    model: &InstalledModel,
    prepared: &audio_preprocess::PreparedAudio,
    request: &FileTranscriptionRequest,
    forced_language: Option<String>,
    progress: Option<&ProgressReporter>,
    options: DecodeOptions,
) -> Result<TranscriptResult> {
    crate::shutdown::ensure_running()?;
    run_whisper_decode(
        context,
        model,
        prepared,
        request,
        forced_language,
        progress,
        options,
    )
}

fn run_whisper_decode(
    context: &WhisperContext,
    model: &InstalledModel,
    prepared: &audio_preprocess::PreparedAudio,
    request: &FileTranscriptionRequest,
    forced_language: Option<String>,
    progress: Option<&ProgressReporter>,
    options: DecodeOptions,
) -> Result<TranscriptResult> {
    crate::shutdown::ensure_running()?;
    let language = match request.language_mode {
        // None: Whisper detects the language and transcribes in one pass.
        LanguageMode::Auto => forced_language.clone(),
        LanguageMode::Fixed => request.fixed_language.clone(),
    };
    // transcribe.cpp rejects `<|…|>` in a prompt; a dictionary entry must not
    // be able to fail the decode.
    let prompt = options
        .initial_prompt
        .as_deref()
        .map(|prompt| prompt.replace("<|", "<").replace("|>", ">"));
    let knobs = WhisperKnobs {
        // Retry with increasing temperature when a window loops or is
        // unsure (compression ratio 2.4, log-probability −1, no-speech 0.6:
        // transcribe.cpp's defaults, the ones whisper.cpp used here too).
        temperature: Some(options.temperature),
        temperature_inc: Some(0.2),
        ..WhisperKnobs::default()
    };
    let run = |prompt: Option<&str>| {
        context.decode(
            &prepared.samples,
            &RunRequest {
                language: language.as_deref(),
                prompt,
                timestamps: request.timestamps,
                whisper: Some(knobs.clone()),
                ..RunRequest::default()
            },
        )
    };
    let mut output = run(prompt.as_deref())?;
    let audio_ms = prepared.samples.len() as u64 * 1000 / prepared.sample_rate_hz.max(1) as u64;
    if prompt.is_some() && prompt_skipped_speech(&output.text, audio_ms) {
        // Started mid-sentence, a prompted Whisper can jump straight to the
        // last words of the audio (plan D4: 10 s of de-l01 became "Vielen
        // Dank."). Decode once more without the prompt and keep the fuller
        // text.
        let plain = run(None)?;
        if word_count(&plain.text) > word_count(&output.text) {
            eprintln!(
                "[asr] prompted Whisper skipped speech ({} words in {audio_ms} ms); kept the decode without the prompt",
                word_count(&output.text)
            );
            output = plain;
        }
    }
    if let Some(progress) = progress {
        progress.report(100);
    }

    let detected_language = forced_language
        .or_else(|| {
            request
                .fixed_language
                .clone()
                .filter(|_| matches!(request.language_mode, LanguageMode::Fixed))
        })
        .or(output.language)
        .map(|language| crate::output_format::normalize_language_code(Some(&language)))
        .unwrap_or_else(|| "und".to_string());

    let job_id = Uuid::new_v4().to_string();
    let duration_ms =
        (prepared.samples.len() as u128 * 1000 / prepared.sample_rate_hz.max(1) as u128) as i64;
    // Without timestamps the helper returns the text alone: one segment for
    // the whole audio.
    let pieces = if output.segments.is_empty() {
        vec![(0, duration_ms, output.text)]
    } else {
        output
            .segments
            .into_iter()
            .map(|segment| (segment.start_ms, segment.end_ms, segment.text))
            .collect()
    };
    let mut segments = Vec::new();
    for (index, (start_ms, end_ms, text)) in pieces.into_iter().enumerate() {
        let text = text.trim().to_string();
        if text.is_empty() {
            continue;
        }
        segments.push(TranscriptSegment {
            id: format!("{job_id}:{index}"),
            start_ms,
            end_ms: end_ms.max(start_ms),
            text,
            language_code: detected_language.clone(),
            segment_order: index as i32,
            // transcribe.cpp drops a whole window it judges silent (no-speech
            // gate) instead of scoring each segment.
            confidence: None,
            speaker_id: None,
            speaker_ids: None,
            speaker_attribution: crate::speaker_reconciliation::SpeakerAttribution::None,
            speaker_confidence: None,
        });
    }

    if options.repetition_watchdog {
        if let Some(reason) = repetition_reason(
            segments
                .iter()
                .map(|segment| (segment.start_ms, segment.end_ms, segment.text.as_str())),
        ) {
            return Err(anyhow!("DECODER_REPETITION: {reason}"));
        }
    }

    if options.initial_prompt.is_some() {
        let text = segments
            .iter()
            .map(|segment| segment.text.as_str())
            .collect::<Vec<_>>()
            .join(" ");
        if let Some(reason) = crate::qwen_asr::prompt_leakage_reason(&text, &request.context_terms) {
            return Err(anyhow!("PROMPT_LEAKAGE: {reason}"));
        }
    }

    let plain_text = segments
        .iter()
        .map(|s| s.text.as_str())
        .collect::<Vec<_>>()
        .join(" ")
        .trim()
        .to_string();
    let timestamped_text = segments
        .iter()
        .map(|s| {
            format!(
                "[{} - {}] {}: {}",
                crate::output_format::clock_ms(s.start_ms),
                crate::output_format::clock_ms(s.end_ms),
                s.language_code,
                s.text
            )
        })
        .collect::<Vec<_>>()
        .join("\n");
    let detected_languages = if detected_language == "und" {
        Vec::new()
    } else {
        vec![detected_language]
    };

    Ok(TranscriptResult {
        job_id,
        model_name: model.model_name.clone(),
        full_text: plain_text.clone(),
        plain_text,
        timestamped_text,
        detected_languages,
        segments,
        quality_status: TranscriptQualityStatus::Clean,
        recovered_region_count: 0,
        warnings: Vec::new(),
        diarization_status: DiarizationStatus::NotRequested,
        diarization_model_id: None,
        diarization_source: crate::diarization::DiarizationSource::None,
        diarization_warning: None,
        diarization_policy_version: None,
        diarization_clustering_threshold: None,
        diarization_speaker_count_hint: None,
        speakers: Vec::new(),
        diarization_turns: Vec::new(),
    })
}

/// Words with at least one letter or digit.
fn word_count(text: &str) -> usize {
    text.split_whitespace()
        .filter(|word| word.chars().any(char::is_alphanumeric))
        .count()
}

/// Far fewer words than speech of this length holds: under 0.6 words per
/// second over at least 4 s (speech runs at 2–3). Chunks are cut at pauses,
/// so a chunk is mostly speech; the cost of a false alarm is one more decode.
fn prompt_skipped_speech(text: &str, audio_ms: u64) -> bool {
    audio_ms >= 4_000 && (word_count(text) as u64) * 1_000 * 10 < audio_ms * 6
}

fn model_id_from_name(name: &str) -> String {
    name.to_ascii_lowercase().replace('.', "-")
}

fn profile_for_model_name(name: &str) -> ModelProfile {
    let normalized = name.to_ascii_lowercase();
    if normalized.contains("tiny") {
        ModelProfile::Fast
    } else if normalized.contains("small") {
        ModelProfile::Balanced
    } else {
        ModelProfile::Accurate
    }
}

fn is_default_model(path: &Path) -> bool {
    let name = path
        .file_name()
        .and_then(|value| value.to_str())
        .unwrap_or_default();
    matches!(
        name,
        "ggml-small.bin" | "ggml-medium.bin" | "ggml-large-v3-turbo-q5_0.bin"
    )
}

fn to_profile_name(profile: ModelProfile) -> &'static str {
    match profile {
        ModelProfile::Fast => "fast",
        ModelProfile::Balanced => "balanced",
        ModelProfile::Accurate => "accurate",
    }
}


#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn chunks_without_speech_are_recognised() {
        let speech = [(16_000, 32_000), (80_000, 96_000)];
        let chunk = |start, end| AudioChunk {
            start_sample: start,
            end_sample: end,
        };
        assert!(chunk_has_speech(&speech, chunk(0, 20_000)));
        assert!(!chunk_has_speech(&speech, chunk(32_000, 80_000)));
        assert!(chunk_has_speech(&speech, chunk(90_000, 200_000)));
        assert_eq!(speech_boundaries(&speech, 96_000), vec![16_000, 32_000, 80_000]);
    }

    #[test]
    fn a_prompted_decode_with_too_few_words_counts_as_skipped() {
        assert!(prompt_skipped_speech("Vielen Dank.", 11_600));
        assert!(!prompt_skipped_speech(
            "des Serienstarts sprechen, damit wir keine Überraschungen erleben. Wenn es Fragen gibt, meldet euch gerne direkt bei mir. Vielen Dank.",
            11_600
        ));
        assert!(!prompt_skipped_speech("Danke.", 2_000), "short clips are never judged");
        assert_eq!(word_count("Hallo — 12 Uhr, ok?"), 4);
    }

    #[test]
    fn prompt_leakage_is_retried_like_a_repetition_loop() {
        let leak = anyhow!("PROMPT_LEAKAGE: dictionary prompt leakage dominated the decoded text");
        assert!(is_recoverable_decode_error(&leak));
        assert!(is_prompt_leakage(&leak));
        assert_eq!(clean_decode_error(&leak), "dictionary prompt leakage dominated the decoded text");
        assert!(!is_prompt_leakage(&anyhow!("DECODER_REPETITION: loop")));
    }

    #[test]
    fn whisper_dictionary_prompt_is_short_and_keeps_priority_terms_last() {
        let terms: Vec<String> = (0..100).map(|i| format!("Fachbegriff{i}")).collect();
        let prompt = whisper_dictionary_prompt(&terms).unwrap();
        assert!(prompt.chars().count() <= WHISPER_DICTIONARY_PROMPT_MAX_CHARS);
        assert!(prompt.ends_with("Fachbegriff0."));
        assert!(whisper_dictionary_prompt(&[]).is_none());
        assert_eq!(
            whisper_dictionary_prompt(&["Nordwind".into(), "Casa Verde".into()]).as_deref(),
            Some("Casa Verde, Nordwind.")
        );
    }

    #[test]
    fn combined_whisper_prompt_keeps_dictionary_and_recent_context() {
        let combined =
            combine_whisper_prompts(Some("Nordwind."), Some("x".repeat(400))).unwrap();
        assert!(combined.starts_with("Nordwind. "));
        assert!(combined.chars().count() <= WHISPER_COMBINED_PROMPT_MAX_CHARS);
        assert_eq!(combine_whisper_prompts(None, None), None);
    }

    /// Decodes through the real helper: MURMELA_WHISPER_SMOKE_MODEL (an
    /// installed Whisper .bin) and MURMELA_WHISPER_SMOKE_AUDIO (speech, over
    /// 30 s to exercise the chunked dictation path).
    #[test]
    #[ignore = "requires MURMELA_WHISPER_SMOKE_MODEL, MURMELA_WHISPER_SMOKE_AUDIO and the built helper"]
    fn whisper_decodes_through_the_helper_and_releases_it() {
        let model_path = std::env::var("MURMELA_WHISPER_SMOKE_MODEL").expect("model path");
        let audio_path = std::env::var("MURMELA_WHISPER_SMOKE_AUDIO").expect("audio path");
        let dir = Path::new(&model_path).parent().unwrap();
        let models = discover_whisper_models(dir).unwrap();
        let model = models
            .iter()
            .find(|m| m.local_path == model_path)
            .unwrap()
            .clone();
        let engine = LocalTranscriptionEngine::new(dir.into(), models);
        // Optional dictionary terms, comma-separated.
        let terms: Vec<String> = std::env::var("MURMELA_WHISPER_SMOKE_TERMS")
            .map(|value| value.split(',').map(|term| term.trim().to_string()).collect())
            .unwrap_or_else(|_| vec!["Murmela".into()]);
        for (prefer_gpu, timestamps) in [(true, false), (true, true), (false, false)] {
            let result = engine
                .transcribe_file(
                    FileTranscriptionRequest {
                        use_context: Some(
                            crate::model_metadata::ModelUseContext::ShortcutDictation,
                        ),
                        profile: model.profile,
                        selected_model_id: Some(model.id.clone()),
                        language_mode: LanguageMode::Auto,
                        fixed_language: None,
                        timestamps,
                        prefer_gpu,
                        file_path: audio_path.clone(),
                        context_prompt: None,
                        context_terms: terms.clone(),
                    },
                    None,
                )
                .expect("decoding through the helper");
            eprintln!(
                "[whisper-smoke] gpu={prefer_gpu} timestamps={timestamps} {} segments: {}",
                result.segments.len(),
                result.plain_text
            );
            for segment in &result.segments {
                eprintln!(
                    "[whisper-smoke]   {:>7}–{:>7} {}",
                    segment.start_ms, segment.end_ms, segment.text
                );
            }
            assert!(!result.plain_text.trim().is_empty());
        }
        engine.release_resources();
        assert!(engine.whisper.context_cache.lock().unwrap().is_none());
    }

    fn model() -> InstalledModel {
        InstalledModel {
            id: "test-model".to_string(),
            engine: "whisper.cpp".to_string(),
            model_name: "ggml-large-v3-turbo-q5_0.bin".to_string(),
            variant: "accurate".to_string(),
            local_path: "/tmp/test-model.bin".to_string(),
            size_bytes: 1,
            is_default: true,
            profile: ModelProfile::Accurate,
            capabilities: ModelCapabilities::standard_asr(),
        }
    }

    fn segment(language: &str) -> TranscriptSegment {
        TranscriptSegment {
            id: "temporary".to_string(),
            start_ms: 1_000,
            end_ms: 2_000,
            text: "A valid sentence.".to_string(),
            language_code: language.to_string(),
            segment_order: 12,
            confidence: Some(0.9),
            speaker_id: None,
            speaker_ids: None,
            speaker_attribution: crate::speaker_reconciliation::SpeakerAttribution::None,
            speaker_confidence: None,
        }
    }

    #[test]
    fn result_metadata_distinguishes_recovery_from_partial_output() {
        let recovered = build_transcript_result(
            "job".to_string(),
            &model(),
            vec![segment("fr")],
            vec![TranscriptWarning {
                start_ms: 0,
                end_ms: 5_000,
                reason: "repetition".to_string(),
                attempts: 2,
                outcome: "recovered".to_string(),
            }],
        );
        assert_eq!(recovered.quality_status, TranscriptQualityStatus::Recovered);
        assert_eq!(recovered.recovered_region_count, 1);
        assert_eq!(recovered.detected_languages, vec!["fr"]);
        assert_eq!(recovered.segments[0].segment_order, 0);

        let partial = build_transcript_result(
            "job".to_string(),
            &model(),
            vec![segment("und")],
            vec![TranscriptWarning {
                start_ms: 0,
                end_ms: 5_000,
                reason: "repetition".to_string(),
                attempts: 3,
                outcome: "skipped".to_string(),
            }],
        );
        assert_eq!(partial.quality_status, TranscriptQualityStatus::Partial);
        assert!(partial.detected_languages.is_empty());
    }

    #[test]
    fn local_engine_routes_explicit_qwen_without_changing_whisper_default() {
        let whisper = model();
        let qwen = InstalledModel {
            id: crate::qwen_asr::QWEN_MODEL_ID.to_string(),
            engine: "qwen3_asr_c".to_string(),
            model_name: crate::qwen_asr::QWEN_MODEL_NAME.to_string(),
            variant: "1.7B BF16".to_string(),
            local_path: "/tmp/qwen-model".to_string(),
            size_bytes: crate::qwen_asr::QWEN_TOTAL_SIZE,
            is_default: false,
            profile: ModelProfile::Accurate,
            capabilities: ModelCapabilities::standard_asr(),
        };
        let engine = LocalTranscriptionEngine::new(
            PathBuf::from("/tmp/models"),
            vec![whisper.clone(), qwen.clone()],
        );
        assert_eq!(
            engine
                .resolve_model(Some(crate::qwen_asr::QWEN_MODEL_ID), ModelProfile::Accurate)
                .expect("explicit Qwen")
                .engine,
            "qwen3_asr_c"
        );
        assert_eq!(
            engine
                .resolve_model(None, ModelProfile::Accurate)
                .expect("default model")
                .id,
            whisper.id
        );
    }

    #[test]
    fn typed_engine_errors_preserve_machine_readable_codes() {
        let error = anyhow!("MODEL_BUSY: another Qwen transcription is running");
        let payload = engine_error_payload(&error);
        assert_eq!(payload.code, "model_busy");
        assert_eq!(payload.message, error.to_string());
    }

    #[test]
    fn explicit_uninstalled_qwen_does_not_silently_fall_back_to_whisper() {
        let engine = LocalTranscriptionEngine::new(PathBuf::from("/tmp/models"), vec![model()]);
        let error = engine
            .resolve_model(Some(crate::qwen_asr::QWEN_MODEL_ID), ModelProfile::Accurate)
            .expect_err("incomplete Qwen must fail");
        assert!(error.to_string().starts_with("MODEL_INCOMPLETE:"));
    }
}
