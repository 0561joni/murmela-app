//! The Live dictation final pass with Cohere Transcribe (plan D7).
//!
//! The live pair streams Nemotron text while the user speaks, and Parakeet
//! writes the final text on release. When Cohere Transcribe is installed (and
//! the setting is on), Cohere writes that final text again on the GPU helper:
//! 2.7–2.8 % WER on the owner's recordings against the live pair's 3.9 %
//! (plan D7). Cohere has to be told the language, so:
//! 1. Parakeet's detected language, when it is one the user dictates in and
//!    Cohere covers;
//! 2. else the language of the text, among the user's languages;
//! 3. else no final pass: Parakeet's text stays.
//!
//! Parakeet's text also stays whenever Cohere fails or its text looks wrong
//! (empty, far shorter or far longer). The helper loads when a live
//! dictation starts and is released after ten idle minutes.
//!
//! Long dictations (plan D7b): Cohere reads up to 29 s at a time, so a long
//! dictation is decoded in windows. An `EarlyPass` follows the live audio and
//! decodes each window as soon as it is final, in the language of the live
//! text so far; at release only the last window is left (plus any window
//! whose language turns out different).
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use crate::audio_chunks::AudioChunk;

use anyhow::{anyhow, Result};

use crate::model_metadata::COHERE_LANGUAGES;
use crate::settings::AppSettings;
use crate::transcribe_helper::{GgufDecoder, RunRequest};

/// The helper is released after this long without a final pass.
const IDLE_RELEASE: Duration = Duration::from_secs(10 * 60);

struct Loaded {
    path: PathBuf,
    decoder: GgufDecoder,
    last_used: Instant,
}

static SLOT: Mutex<Option<Loaded>> = Mutex::new(None);
static REAPER: OnceLock<()> = OnceLock::new();

/// The languages the user dictates in: the setting, else macOS's preferred
/// languages (base codes, in order), else English.
pub fn dictation_languages(settings: &AppSettings) -> Vec<String> {
    let mut languages: Vec<String> = Vec::new();
    let source: Vec<String> = if settings.dictation_languages.is_empty() {
        crate::quick_translate::preferred_language_tags()
    } else {
        settings.dictation_languages.clone()
    };
    for tag in source {
        let code = base_language(&tag);
        if !code.is_empty() && !languages.contains(&code) {
            languages.push(code);
        }
    }
    if languages.is_empty() {
        languages.push("en".to_string());
    }
    languages
}

fn base_language(tag: &str) -> String {
    tag.replace('_', "-")
        .split('-')
        .next()
        .unwrap_or_default()
        .trim()
        .to_ascii_lowercase()
}

/// The language to tell Cohere, or None to keep Parakeet's text.
pub fn choose_language(parakeet: Option<&str>, text: &str, mine: &[String]) -> Option<String> {
    let usable = |code: &str| mine.iter().any(|item| item == code) && COHERE_LANGUAGES.contains(&code);
    if let Some(code) = parakeet.map(base_language) {
        if usable(&code) {
            return Some(code);
        }
    }
    text_language(text, mine).filter(|code| usable(code))
}

/// The language of `text` among `mine`, when whatlang is confident.
fn text_language(text: &str, mine: &[String]) -> Option<String> {
    use whatlang::{Detector, Lang};
    let pairs: &[(&str, Lang)] = &[
        ("en", Lang::Eng),
        ("de", Lang::Deu),
        ("fr", Lang::Fra),
        ("es", Lang::Spa),
        ("it", Lang::Ita),
        ("pt", Lang::Por),
        ("nl", Lang::Nld),
        ("pl", Lang::Pol),
        ("el", Lang::Ell),
        ("ar", Lang::Ara),
        ("ja", Lang::Jpn),
        ("zh", Lang::Cmn),
        ("vi", Lang::Vie),
        ("ko", Lang::Kor),
    ];
    let allowed: Vec<Lang> = pairs
        .iter()
        .filter(|(code, _)| mine.iter().any(|item| item == code))
        .map(|(_, lang)| *lang)
        .collect();
    if allowed.len() == 1 {
        return pairs.iter().find(|(_, lang)| *lang == allowed[0]).map(|(code, _)| code.to_string());
    }
    if allowed.is_empty() || text.chars().filter(|c| c.is_alphabetic()).count() < 12 {
        return None;
    }
    let info = Detector::with_allowlist(allowed).detect(text)?;
    (info.confidence() >= 0.5)
        .then(|| pairs.iter().find(|(_, lang)| *lang == info.lang()).map(|(code, _)| code.to_string()))
        .flatten()
}

/// Whether a dictation moves between the user's languages: at least two
/// sentences, and at least 15 % of the words, in a second language. Each
/// sentence of four words or more is judged among all of Cohere's languages
/// (so English is not forced into French for a German/French user) and only
/// counts when that language is one of `mine`.
///
/// Cohere is told one language per window. Where a window holds both, it
/// drops or translates the part in the other language (mx-l01: an English
/// sentence opening a "de" window disappeared; told "en", the German after it
/// came out in English). Parakeet needs no hint and handles the switch, so a
/// long dictation that switches keeps Parakeet's text. A short one fits in a
/// single window, where Cohere still did better on mixed clips (10 errors
/// against 14 over ten clips).
pub fn switches_language(text: &str, mine: &[String]) -> bool {
    let all: Vec<String> = COHERE_LANGUAGES.iter().map(|code| code.to_string()).collect();
    let mut words_by_language: Vec<(String, usize, usize)> = Vec::new();
    for sentence in text.split_inclusive(['.', '?', '!']) {
        let words = sentence.split_whitespace().count();
        if words < 4 {
            continue;
        }
        let Some(language) = text_language(sentence, &all).filter(|code| mine.contains(code)) else {
            continue;
        };
        match words_by_language.iter_mut().find(|(code, _, _)| *code == language) {
            Some((_, count, sentences)) => {
                *count += words;
                *sentences += 1;
            }
            None => words_by_language.push((language, words, 1)),
        }
    }
    if words_by_language.len() < 2 {
        return false;
    }
    words_by_language.sort_by(|a, b| b.1.cmp(&a.1));
    let total: usize = words_by_language.iter().map(|(_, words, _)| words).sum();
    let (_, second_words, second_sentences) = &words_by_language[1];
    *second_sentences >= 2 && *second_words * 100 >= total * 15
}

/// Whether Cohere's text can replace Parakeet's: not empty, not less than half
/// and not more than double (plus a few words) of Parakeet's length.
pub fn plausible(cohere: &str, parakeet: &str) -> bool {
    let words = |text: &str| text.split_whitespace().filter(|w| w.chars().any(char::is_alphanumeric)).count();
    let (new, old) = (words(cohere), words(parakeet));
    if new == 0 {
        return false;
    }
    if old >= 4 && new * 2 < old {
        return false;
    }
    new <= old * 2 + 5
}

/// One window Cohere has already written.
#[derive(Debug, Clone)]
struct Window {
    chunk: AudioChunk,
    language: String,
    text: String,
}

/// Cohere reads at most about 30 s at a time, so a longer dictation is cut
/// at quiet points into 18–29 s windows (the file path's rule), decoded in
/// one batch on the GPU and stitched, overlap words dropped. Windows in
/// `early` with the same range and language are not decoded again.
fn decode(decoder: &mut GgufDecoder, samples: &[f32], language: &str, early: &[Window]) -> Result<String> {
    let chunks = crate::audio_chunks::plan_audio_chunks(samples, SAMPLE_RATE);
    if chunks.len() <= 1 {
        let output = decoder.transcribe_with(
            samples,
            &RunRequest {
                language: Some(language),
                ..RunRequest::default()
            },
        )?;
        return Ok(output.text.trim().to_string());
    }
    let mut texts: Vec<Option<String>> = chunks
        .iter()
        .map(|chunk| {
            early
                .iter()
                .find(|window| window.chunk == *chunk && window.language == language)
                .map(|window| window.text.clone())
        })
        .collect();
    let missing: Vec<usize> = (0..chunks.len()).filter(|index| texts[*index].is_none()).collect();
    if !missing.is_empty() {
        let pieces: Vec<&[f32]> = missing
            .iter()
            .map(|index| &samples[chunks[*index].start_sample..chunks[*index].end_sample])
            .collect();
        for (index, output) in missing.iter().zip(decoder.transcribe_batch(&pieces, Some(language), None)?) {
            let output = output.map_err(|error| anyhow!("window failed: {error}"))?;
            texts[*index] = Some(output.text.trim().to_string());
        }
    }
    eprintln!(
        "[final-pass] {} windows, {} written while recording",
        chunks.len(),
        chunks.len() - missing.len()
    );
    Ok(stitch(&chunks, texts.into_iter().map(Option::unwrap_or_default).collect(), language))
}

fn stitch(chunks: &[AudioChunk], texts: Vec<String>, language: &str) -> String {
    let segments = chunks
        .iter()
        .zip(texts)
        .filter(|(_, text)| !text.is_empty())
        .map(|(chunk, text)| crate::asr::TranscriptSegment {
            id: format!("cohere:{}", chunk.start_sample),
            start_ms: chunk.start_ms(SAMPLE_RATE),
            end_ms: chunk.end_ms(SAMPLE_RATE),
            text,
            language_code: language.to_string(),
            segment_order: 0,
            confidence: None,
            speaker_id: None,
            speaker_ids: None,
            speaker_attribution: crate::speaker_reconciliation::SpeakerAttribution::None,
            speaker_confidence: None,
        })
        .collect();
    let stitched = crate::transcript_stitching::align_segments_to_sentences(
        crate::transcript_stitching::stitch_segments(segments),
    );
    stitched
        .iter()
        .map(|segment| segment.text.trim())
        .filter(|text| !text.is_empty())
        .collect::<Vec<_>>()
        .join(" ")
}

/// What the early pass reads from a live dictation.
pub trait LiveAudio: Send + Sync + 'static {
    /// Samples (16 kHz mono) from `from` on, and whether capture has ended.
    fn samples_since(&self, from: usize) -> (Vec<f32>, bool);
    /// The live preview text so far.
    fn preview(&self) -> String;
    fn cancelled(&self) -> bool;
}

/// A window is final once this much audio follows its start: the planner
/// looks at most 29 s ahead (plus its analysis frame), so the same window
/// comes out when the whole recording is planned at release.
const FINAL_AFTER_SAMPLES: usize = 31 * SAMPLE_RATE as usize;
const POLL: Duration = Duration::from_millis(250);

#[derive(Default)]
struct EarlyShared {
    stop: AtomicBool,
    windows: Mutex<Vec<Window>>,
}

struct EarlyGuard {
    shared: Arc<EarlyShared>,
    worker: Mutex<Option<JoinHandle<()>>>,
}

impl Drop for EarlyGuard {
    fn drop(&mut self) {
        self.shared.stop.store(true, Ordering::SeqCst);
    }
}

/// Cohere writing a live dictation's finished windows while the user speaks.
/// Stops when dropped, cancelled or finished.
#[derive(Clone)]
pub struct EarlyPass {
    guard: Arc<EarlyGuard>,
}

impl EarlyPass {
    /// Stops the worker after the window it is writing, without waiting.
    pub fn stop(&self) {
        self.guard.shared.stop.store(true, Ordering::SeqCst);
    }

    /// Stops the worker (after the window it is writing) and returns what it
    /// wrote.
    fn finish(&self) -> Vec<Window> {
        self.guard.shared.stop.store(true, Ordering::SeqCst);
        if let Some(worker) = self.guard.worker.lock().ok().and_then(|mut worker| worker.take()) {
            // Wakes it from its pause, so a short dictation does not wait for it.
            worker.thread().unpark();
            let _ = worker.join();
        }
        self.guard.shared.windows.lock().map(|windows| windows.clone()).unwrap_or_default()
    }
}

/// Starts following a live dictation, or None when the final pass is off or
/// Cohere is not installed.
pub fn start_early(models_dir: &Path, settings: &AppSettings, audio: Arc<dyn LiveAudio>) -> Option<EarlyPass> {
    if !settings.live_pair_final_pass {
        return None;
    }
    let path = crate::model_downloads::installed_cohere_path(models_dir)?;
    let mine = dictation_languages(settings);
    let shared = Arc::new(EarlyShared::default());
    let worker_shared = shared.clone();
    let worker = std::thread::Builder::new()
        .name("cohere-early".into())
        .spawn(move || follow(&path, &mine, audio.as_ref(), &worker_shared))
        .ok()?;
    Some(EarlyPass {
        guard: Arc::new(EarlyGuard {
            shared,
            worker: Mutex::new(Some(worker)),
        }),
    })
}

fn follow(path: &Path, mine: &[String], audio: &dyn LiveAudio, shared: &EarlyShared) {
    let mut samples: Vec<f32> = Vec::new();
    let mut planned_at = 0;
    loop {
        if shared.stop.load(Ordering::SeqCst) || audio.cancelled() {
            return;
        }
        let (more, finished) = audio.samples_since(samples.len());
        samples.extend_from_slice(&more);
        // From here the release path decodes the rest.
        if finished {
            return;
        }
        if samples.len() < planned_at + SAMPLE_RATE as usize || samples.len() < FINAL_AFTER_SAMPLES {
            std::thread::park_timeout(POLL);
            continue;
        }
        planned_at = samples.len();
        let chunks = crate::audio_chunks::plan_audio_chunks(&samples, SAMPLE_RATE);
        let done: Vec<AudioChunk> = shared
            .windows
            .lock()
            .map(|windows| windows.iter().map(|window| window.chunk).collect())
            .unwrap_or_default();
        let next = chunks[..chunks.len().saturating_sub(1)]
            .iter()
            .find(|chunk| chunk.start_sample + FINAL_AFTER_SAMPLES <= samples.len() && !done.contains(chunk))
            .copied();
        let Some(chunk) = next else {
            std::thread::park_timeout(POLL);
            continue;
        };
        let preview = audio.preview();
        // A dictation that switches language keeps Parakeet's text at release.
        if switches_language(&preview, mine) {
            std::thread::park_timeout(POLL);
            continue;
        }
        let Some(language) = choose_language(None, &preview, mine) else {
            std::thread::park_timeout(POLL);
            continue;
        };
        let started = Instant::now();
        let result = ensure_loaded(path).and_then(|_| {
            let mut slot = SLOT.lock().map_err(|_| anyhow!("final pass lock poisoned"))?;
            let loaded = slot.as_mut().ok_or_else(|| anyhow!("Cohere was released"))?;
            loaded.last_used = Instant::now();
            loaded.decoder.transcribe_with(
                &samples[chunk.start_sample..chunk.end_sample],
                &RunRequest {
                    language: Some(&language),
                    ..RunRequest::default()
                },
            )
        });
        match result {
            Ok(output) => {
                eprintln!(
                    "[final-pass] window {}–{} s ({language}) written while recording in {} ms",
                    chunk.start_sample / SAMPLE_RATE as usize,
                    chunk.end_sample / SAMPLE_RATE as usize,
                    started.elapsed().as_millis()
                );
                if let Ok(mut windows) = shared.windows.lock() {
                    windows.push(Window {
                        chunk,
                        language,
                        text: output.text.trim().to_string(),
                    });
                }
                // Planned again with the next second of audio.
                planned_at = 0;
            }
            Err(error) => {
                // The release path decodes it again.
                eprintln!("[final-pass] early window failed: {error:#}");
                return;
            }
        }
    }
}

const SAMPLE_RATE: u32 = 16_000;

/// Loads the helper and Cohere in the background, so a final pass at release
/// does not wait for it. Does nothing when Cohere is not installed.
pub fn prepare(models_dir: &Path, settings: &AppSettings) {
    if !settings.live_pair_final_pass {
        return;
    }
    let Some(path) = crate::model_downloads::installed_cohere_path(models_dir) else {
        return;
    };
    let _ = std::thread::Builder::new()
        .name("cohere-prepare".into())
        .spawn(move || {
            if let Err(error) = ensure_loaded(&path) {
                eprintln!("[final-pass] could not load Cohere: {error:#}");
            }
        });
}

fn ensure_loaded(path: &Path) -> Result<()> {
    let mut slot = SLOT.lock().map_err(|_| anyhow!("final pass lock poisoned"))?;
    if slot.as_ref().is_some_and(|loaded| loaded.path == path) {
        if let Some(loaded) = slot.as_mut() {
            loaded.last_used = Instant::now();
        }
        return Ok(());
    }
    let started = Instant::now();
    let decoder = GgufDecoder::load_with(path, "COHERE_INFERENCE_FAILED", false)?;
    eprintln!("[final-pass] Cohere ready in {} ms", started.elapsed().as_millis());
    *slot = Some(Loaded {
        path: path.to_path_buf(),
        decoder,
        last_used: Instant::now(),
    });
    start_reaper();
    Ok(())
}

fn start_reaper() {
    REAPER.get_or_init(|| {
        let _ = std::thread::Builder::new()
            .name("cohere-release".into())
            .spawn(|| loop {
                std::thread::sleep(Duration::from_secs(30));
                if let Ok(mut slot) = SLOT.lock() {
                    if slot
                        .as_ref()
                        .is_some_and(|loaded| loaded.last_used.elapsed() >= IDLE_RELEASE)
                    {
                        *slot = None;
                        eprintln!("[final-pass] Cohere released after {} idle minutes", IDLE_RELEASE.as_secs() / 60);
                    }
                }
            });
    });
}

/// Frees the helper now (memory pressure, model deleted).
pub fn release() {
    if let Ok(mut slot) = SLOT.lock() {
        *slot = None;
    }
}

/// The final text of a live dictation: Cohere's when it is installed, on, and
/// plausible, else Parakeet's. `samples` is the recording at 16 kHz mono.
pub fn final_text(
    models_dir: &Path,
    settings: &AppSettings,
    samples: &[f32],
    parakeet_text: &str,
    parakeet_language: Option<&str>,
    early: Option<&EarlyPass>,
) -> Option<String> {
    // Whatever was written while recording, the worker stops here.
    let early = early.map(EarlyPass::finish).unwrap_or_default();
    if !settings.live_pair_final_pass || samples.is_empty() {
        return None;
    }
    let path = crate::model_downloads::installed_cohere_path(models_dir)?;
    let mine = dictation_languages(settings);
    let Some(language) = choose_language(parakeet_language, parakeet_text, &mine) else {
        eprintln!("[final-pass] skipped: no language among {mine:?} for {parakeet_language:?}");
        return None;
    };
    if crate::audio_chunks::plan_audio_chunks(samples, SAMPLE_RATE).len() > 1
        && switches_language(parakeet_text, &mine)
    {
        eprintln!("[final-pass] skipped: a long dictation that switches language keeps Parakeet's text");
        return None;
    }
    let started = Instant::now();
    let result = ensure_loaded(&path).and_then(|_| {
        let mut slot = SLOT.lock().map_err(|_| anyhow!("final pass lock poisoned"))?;
        let loaded = slot.as_mut().ok_or_else(|| anyhow!("Cohere was released"))?;
        loaded.last_used = Instant::now();
        decode(&mut loaded.decoder, samples, &language, &early)
    });
    match result {
        Ok(text) => {
            let used = plausible(&text, parakeet_text);
            eprintln!(
                "[final-pass] Cohere {language} in {} ms; {}",
                started.elapsed().as_millis(),
                if used { "used" } else { "implausible, kept Parakeet" }
            );
            used.then_some(text)
        }
        Err(error) => {
            eprintln!("[final-pass] Cohere failed, kept Parakeet: {error:#}");
            None
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn mine(codes: &[&str]) -> Vec<String> {
        codes.iter().map(|code| code.to_string()).collect()
    }

    /// Times the final pass on real recordings, warm, the way a dictation
    /// pays it: `MURMELA_FINAL_PASS_MODELS` (a models folder with Cohere) and
    /// `MURMELA_FINAL_PASS_WAVS` (comma-separated 16 kHz WAVs).
    /// `cargo test --release --lib final_pass_on_real_recordings -- --ignored --nocapture`.
    #[test]
    #[ignore]
    fn final_pass_on_real_recordings() {
        let models = std::path::PathBuf::from(std::env::var("MURMELA_FINAL_PASS_MODELS").unwrap());
        let path = std::env::temp_dir().join(format!("murmela-final-pass-{}.sqlite", uuid::Uuid::new_v4()));
        crate::storage::initialize_database(&path).unwrap();
        let mut settings = crate::storage::get_settings_from_db_path(&path).unwrap();
        settings.dictation_languages = vec!["de".into(), "en".into(), "fr".into()];
        let started = Instant::now();
        ensure_loaded(&crate::model_downloads::installed_cohere_path(&models).expect("Cohere installed")).unwrap();
        eprintln!("[final-pass-test] load {} ms", started.elapsed().as_millis());
        for wav in std::env::var("MURMELA_FINAL_PASS_WAVS").unwrap().split(',') {
            let audio = crate::audio_preprocess::decode_wav_file(Path::new(wav)).unwrap();
            let seconds = audio.samples.len() as f64 / 16_000.0;
            let language = if wav.contains("/de-") { "de-DE" } else if wav.contains("/fr-") { "fr-FR" } else { "en-US" };
            let parakeet = "placeholder words standing in for the live text of this recording here";
            let started = Instant::now();
            let text = final_text(&models, &settings, &audio.samples, parakeet, Some(language), None);
            eprintln!(
                "[final-pass-test] {:>5.1} s audio -> {} ms: {}",
                seconds,
                started.elapsed().as_millis(),
                text.as_deref().unwrap_or("(kept Parakeet)").chars().take(70).collect::<String>()
            );
        }
        let _ = std::fs::remove_file(&path);
    }

    /// The final pass on a murmela-bench run, through `final_text` with each
    /// clip's real Live dictation text: `MURMELA_FINAL_PASS_MODELS`,
    /// `MURMELA_FINAL_PASS_RUN` (a run folder with live-pair results) and
    /// `MURMELA_FINAL_PASS_OUT` (JSON lines: clip, text, ms, used);
    /// `MURMELA_FINAL_PASS_MODE` picks the bench mode to start from (raw by default).
    #[test]
    #[ignore]
    fn final_pass_on_a_bench_run() {
        use std::io::Write;
        let models = std::path::PathBuf::from(std::env::var("MURMELA_FINAL_PASS_MODELS").unwrap());
        let run = std::path::PathBuf::from(std::env::var("MURMELA_FINAL_PASS_RUN").unwrap());
        let plan: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(run.join("plan.json")).unwrap()).unwrap();
        let mut corpus = std::path::PathBuf::from(plan["corpusPath"].as_str().unwrap());
        if corpus.is_relative() {
            corpus = std::path::PathBuf::from(std::env::var("MURMELA_FINAL_PASS_ROOT").unwrap()).join(corpus);
        }
        let mode = std::env::var("MURMELA_FINAL_PASS_MODE").unwrap_or_else(|_| "raw".into());
        let mut live = std::collections::HashMap::new();
        for line in std::fs::read_to_string(run.join("events.jsonl")).unwrap().lines() {
            let entry: serde_json::Value = serde_json::from_str(line).unwrap();
            let event = &entry["event"];
            if entry["model"] == "live-pair" && event["type"] == "clip" && event["mode"] == mode.as_str() {
                live.insert(event["clip"].as_str().unwrap().to_string(), event["text"].as_str().unwrap().to_string());
            }
        }
        let path = std::env::temp_dir().join(format!("murmela-final-pass-{}.sqlite", uuid::Uuid::new_v4()));
        crate::storage::initialize_database(&path).unwrap();
        let mut settings = crate::storage::get_settings_from_db_path(&path).unwrap();
        settings.dictation_languages = vec!["de".into(), "en".into(), "fr".into(), "es".into()];
        ensure_loaded(&crate::model_downloads::installed_cohere_path(&models).expect("Cohere installed")).unwrap();
        let mut out = std::fs::File::create(std::env::var("MURMELA_FINAL_PASS_OUT").unwrap()).unwrap();
        for clip in plan["clips"].as_array().unwrap() {
            let id = clip["id"].as_str().unwrap();
            let Some(parakeet) = live.get(id) else { continue };
            let audio = crate::audio_preprocess::decode_wav_file(&corpus.join(clip["audio"].as_str().unwrap())).unwrap();
            let started = Instant::now();
            let text = final_text(&models, &settings, &audio.samples, parakeet, None, None);
            let line = serde_json::json!({
                "clip": id,
                "text": text.clone().unwrap_or_else(|| parakeet.clone()),
                "ms": started.elapsed().as_millis() as u64,
                "used": text.is_some(),
            });
            writeln!(out, "{line}").unwrap();
        }
        let _ = std::fs::remove_file(&path);
    }

    /// Speech-like bursts with pauses of varying depth, reproducible.
    fn bursts(seconds: usize) -> Vec<f32> {
        let mut state: u32 = 12_345;
        let mut next = move || {
            state = state.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
            (state >> 8) as f32 / (1u32 << 24) as f32 - 0.5
        };
        let mut samples = Vec::with_capacity(seconds * 16_000);
        while samples.len() < seconds * 16_000 {
            let talk = 16_000 + ((next() + 0.5) * 80_000.0) as usize;
            let pause = 2_000 + ((next() + 0.5) * 12_000.0) as usize;
            let quiet = (next() + 0.5) * 0.05;
            samples.extend((0..talk).map(|_| next() * 0.6));
            samples.extend((0..pause).map(|_| next() * quiet));
        }
        samples.truncate(seconds * 16_000);
        samples
    }

    #[test]
    fn windows_final_while_recording_match_the_plan_at_release() {
        for seconds in [45, 95, 200, 299] {
            let all = bursts(seconds);
            let at_release = crate::audio_chunks::plan_audio_chunks(&all, SAMPLE_RATE);
            let mut early = 0;
            for heard in (FINAL_AFTER_SAMPLES..=all.len()).step_by(8_000) {
                let chunks = crate::audio_chunks::plan_audio_chunks(&all[..heard], SAMPLE_RATE);
                for chunk in &chunks[..chunks.len() - 1] {
                    if chunk.start_sample + FINAL_AFTER_SAMPLES <= heard {
                        assert!(at_release.contains(chunk), "{seconds} s: {chunk:?} after {heard} samples");
                        early += 1;
                    }
                }
            }
            assert!(seconds < 60 || early > 0, "{seconds} s: nothing final early");
        }
    }

    #[test]
    fn early_windows_are_reused_only_for_the_same_range_and_language() {
        let chunk = AudioChunk { start_sample: 0, end_sample: 10 };
        let early = [Window { chunk, language: "de".into(), text: "Hallo".into() }];
        let reused = |chunk: AudioChunk, language: &str| {
            early.iter().any(|window| window.chunk == chunk && window.language == language)
        };
        assert!(reused(chunk, "de"));
        assert!(!reused(chunk, "en"));
        assert!(!reused(AudioChunk { start_sample: 0, end_sample: 11 }, "de"));
    }

    /// The early pass on long recordings, fed at `MURMELA_FINAL_PASS_SPEED`×
    /// real time with the live text growing alongside (the run's Live
    /// dictation text, cut in proportion): release → text with and without
    /// early windows. Same env as `final_pass_on_a_bench_run`, plus
    /// `MURMELA_FINAL_PASS_CLIPS` (comma-separated clip ids).
    #[test]
    #[ignore]
    fn early_pass_on_long_recordings() {
        struct Paced {
            samples: Vec<f32>,
            text: String,
            started: Instant,
            speed: f64,
        }
        impl Paced {
            fn heard(&self) -> usize {
                let seconds = self.started.elapsed().as_secs_f64() * self.speed;
                ((seconds * 16_000.0) as usize).min(self.samples.len())
            }
        }
        impl LiveAudio for Paced {
            fn samples_since(&self, from: usize) -> (Vec<f32>, bool) {
                let heard = self.heard();
                (self.samples[from.min(heard)..heard].to_vec(), heard == self.samples.len())
            }
            fn preview(&self) -> String {
                let share = self.heard() as f64 / self.samples.len() as f64;
                let words: Vec<&str> = self.text.split_whitespace().collect();
                words[..(words.len() as f64 * share) as usize].join(" ")
            }
            fn cancelled(&self) -> bool {
                false
            }
        }
        let models = std::path::PathBuf::from(std::env::var("MURMELA_FINAL_PASS_MODELS").unwrap());
        let run = std::path::PathBuf::from(std::env::var("MURMELA_FINAL_PASS_RUN").unwrap());
        let speed: f64 = std::env::var("MURMELA_FINAL_PASS_SPEED").map(|v| v.parse().unwrap()).unwrap_or(1.0);
        let wanted: Vec<String> = std::env::var("MURMELA_FINAL_PASS_CLIPS").unwrap().split(',').map(String::from).collect();
        let plan: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(run.join("plan.json")).unwrap()).unwrap();
        let mut corpus = std::path::PathBuf::from(plan["corpusPath"].as_str().unwrap());
        if corpus.is_relative() {
            corpus = std::path::PathBuf::from(std::env::var("MURMELA_FINAL_PASS_ROOT").unwrap()).join(corpus);
        }
        let mut live = std::collections::HashMap::new();
        for line in std::fs::read_to_string(run.join("events.jsonl")).unwrap().lines() {
            let entry: serde_json::Value = serde_json::from_str(line).unwrap();
            let event = &entry["event"];
            if entry["model"] == "live-pair" && event["type"] == "clip" && event["mode"] == "raw" {
                live.insert(event["clip"].as_str().unwrap().to_string(), event["text"].as_str().unwrap().to_string());
            }
        }
        let path = std::env::temp_dir().join(format!("murmela-final-pass-{}.sqlite", uuid::Uuid::new_v4()));
        crate::storage::initialize_database(&path).unwrap();
        let mut settings = crate::storage::get_settings_from_db_path(&path).unwrap();
        settings.dictation_languages = vec!["de".into(), "en".into(), "fr".into(), "es".into()];
        ensure_loaded(&crate::model_downloads::installed_cohere_path(&models).expect("Cohere installed")).unwrap();
        for clip in plan["clips"].as_array().unwrap() {
            let id = clip["id"].as_str().unwrap();
            if !wanted.iter().any(|item| item == id) {
                continue;
            }
            let parakeet = live[id].clone();
            let audio = crate::audio_preprocess::decode_wav_file(&corpus.join(clip["audio"].as_str().unwrap())).unwrap();
            let started = Instant::now();
            let whole = final_text(&models, &settings, &audio.samples, &parakeet, None, None);
            let whole_ms = started.elapsed().as_millis();
            let source = Arc::new(Paced {
                samples: audio.samples.clone(),
                text: parakeet.clone(),
                started: Instant::now(),
                speed,
            });
            let early = start_early(&models, &settings, source.clone()).unwrap();
            while source.heard() < audio.samples.len() {
                std::thread::sleep(Duration::from_millis(20));
            }
            let started = Instant::now();
            let text = final_text(&models, &settings, &audio.samples, &parakeet, None, Some(&early));
            let early_ms = started.elapsed().as_millis();
            eprintln!(
                "[early-test] {id} {:.0} s: release wait {whole_ms} ms whole -> {early_ms} ms early; same text: {}",
                audio.samples.len() as f64 / 16_000.0,
                text == whole
            );
            if text != whole {
                eprintln!("  whole: {}\n  early: {}", whole.unwrap_or_default(), text.unwrap_or_default());
            }
        }
        let _ = std::fs::remove_file(&path);
    }

    /// Prints each window of `MURMELA_FINAL_PASS_WAV` as Cohere writes it in
    /// each of `MURMELA_FINAL_PASS_LANGUAGES` (comma-separated), for looking
    /// at what a window boundary or a language hint does.
    #[test]
    #[ignore]
    fn windows_of_a_recording() {
        let models = std::path::PathBuf::from(std::env::var("MURMELA_FINAL_PASS_MODELS").unwrap());
        let audio = crate::audio_preprocess::decode_wav_file(Path::new(&std::env::var("MURMELA_FINAL_PASS_WAV").unwrap())).unwrap();
        ensure_loaded(&crate::model_downloads::installed_cohere_path(&models).unwrap()).unwrap();
        let mut slot = SLOT.lock().unwrap();
        let decoder = &mut slot.as_mut().unwrap().decoder;
        for chunk in crate::audio_chunks::plan_audio_chunks(&audio.samples, SAMPLE_RATE) {
            for language in std::env::var("MURMELA_FINAL_PASS_LANGUAGES").unwrap().split(',') {
                let output = decoder
                    .transcribe_with(
                        &audio.samples[chunk.start_sample..chunk.end_sample],
                        &RunRequest { language: Some(language), ..RunRequest::default() },
                    )
                    .unwrap();
                eprintln!(
                    "[window] {:.1}–{:.1} s {language}: {}",
                    chunk.start_sample as f64 / 16_000.0,
                    chunk.end_sample as f64 / 16_000.0,
                    output.text.trim()
                );
            }
        }
    }

    #[test]
    fn a_dictation_that_moves_between_my_languages_is_recognised() {
        let both = mine(&["de", "en"]);
        let mixed = "Hallo zusammen, schön, dass ihr alle da seid. Since we have colleagues from the Boston office joining today, I'll switch between German and English. Wenn etwas unklar ist, fragt einfach nach. Let's start with the product launch and the final feature list.";
        assert!(switches_language(mixed, &both));
        // English terms inside German sentences are not a switch.
        let german = "Der Pull Request für die Datenbankmigration ist fertig. Kannst du bitte das Review bis morgen machen? Das Deployment auf Staging läuft heute Abend. Danach testen wir den Rollback noch einmal.";
        assert!(!switches_language(german, &both));
        // A single English sentence is not enough.
        let one = "Wir fangen gleich an, sobald alle da sind. Please mute your microphones when you are not speaking. Dann gehen wir die Punkte der Reihe nach durch. Am Ende sammeln wir die offenen Fragen.";
        assert!(!switches_language(one, &both));
        // Only my languages count.
        assert!(!switches_language(mixed, &mine(&["de", "fr"])));
    }

    #[test]
    fn parakeets_language_is_used_when_it_is_one_of_mine() {
        assert_eq!(choose_language(Some("de-DE"), "Hallo zusammen", &mine(&["de", "en"])), Some("de".into()));
        assert_eq!(choose_language(Some("en-US"), "Hello", &mine(&["de", "en"])), Some("en".into()));
    }

    #[test]
    fn otherwise_the_text_decides_among_my_languages() {
        let text = "Ich würde vorschlagen, dass wir dafür einen Change Request anbieten.";
        assert_eq!(choose_language(Some("nl-NL"), text, &mine(&["de", "en"])), Some("de".into()));
        assert_eq!(choose_language(None, text, &mine(&["de", "en"])), Some("de".into()));
        // One language of mine: no guessing needed.
        assert_eq!(choose_language(Some("ms"), "ok", &mine(&["fr"])), Some("fr".into()));
        // Too little text and a label that is not mine: keep Parakeet.
        assert_eq!(choose_language(Some("nl"), "Ja.", &mine(&["de", "en"])), None);
        // A language Cohere does not cover.
        assert_eq!(choose_language(Some("tr-TR"), "Merhaba", &mine(&["tr"])), None);
    }

    #[test]
    fn implausible_rewrites_keep_parakeets_text() {
        let parakeet = "we will review the progress on these action items in two weeks";
        assert!(plausible("We will review the progress on these action items in two weeks.", parakeet));
        assert!(!plausible("", parakeet));
        assert!(!plausible("We will review.", parakeet));
        assert!(!plausible(&"loop ".repeat(40), parakeet));
        assert!(plausible("Thanks.", "Thanks"));
    }

    #[test]
    fn dictation_languages_come_from_the_setting_first() {
        let path = std::env::temp_dir().join(format!("murmela-final-pass-{}.sqlite", uuid::Uuid::new_v4()));
        crate::storage::initialize_database(&path).unwrap();
        let mut settings = crate::storage::get_settings_from_db_path(&path).unwrap();
        assert!(settings.live_pair_final_pass, "on by default");
        settings.dictation_languages = vec!["de-AT".into(), "en".into(), "de".into()];
        assert_eq!(dictation_languages(&settings), ["de", "en"]);
        let _ = std::fs::remove_file(&path);
    }
}
