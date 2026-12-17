use std::sync::atomic::{AtomicBool, AtomicI64, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use anyhow::{anyhow, Result};
use serde::{Deserialize, Serialize};
use std::str::FromStr;
use tauri::{AppHandle, Emitter};
use tauri_plugin_global_shortcut::{GlobalShortcutExt, Shortcut, ShortcutState};

use crate::asr::{FileTranscriptionRequest, TranscriptionEngine};
use crate::audio_capture::RecordingController;
use crate::desktop_shell::{DesktopShellController, DictationOverlayPayload, OverlayPhase};
use crate::insertion::{
    detect_frontmost_paste_target, InsertionOutcome, InsertionReport, PasteTarget,
};
use crate::settings::{AppSettings, ShortcutMode};
use crate::sound::SoundPlayer;
use crate::storage;
use crate::system_volume::VolumeDucker;
use crate::vocabulary;

const QUICK_DICTATE_STATUS_EVENT: &str = "quick-dictate-status";
pub const DICTATION_STATS_EVENT: &str = "dictation-stats";

/// Adds a finished dictation to the Murmelmeter and tells every window.
pub fn record_dictation_stats(
    app: &AppHandle,
    db_path: &std::path::Path,
    text: &str,
    duration_ms: i64,
) {
    match storage::record_dictation_stats(db_path, text, duration_ms) {
        Ok(stats) => {
            let _ = app.emit(DICTATION_STATS_EVENT, stats);
        }
        Err(error) => eprintln!("[dictation] stats update failed: {error:#}"),
    }
}

/// Whether the text holds any letter or digit (any script).
fn has_words(text: &str) -> bool {
    text.chars().any(char::is_alphanumeric)
}

/// "blah blah blah" (any case, three or more, light punctuation): the one
/// dictation that earns a wink instead of a plain "Pasted".
fn is_blah_blah(text: &str) -> bool {
    let words: Vec<String> = text
        .split_whitespace()
        .map(|word| {
            word.trim_matches(|c: char| !c.is_alphanumeric())
                .to_lowercase()
        })
        .filter(|word| !word.is_empty())
        .collect();
    words.len() >= 3 && words.iter().all(|word| word == "blah" || word == "bla")
}
/// Shortcut dictation stops and transcribes automatically at five minutes,
/// matching the live dictation limit. The overlay warns 30 seconds before.
pub(crate) const DICTATION_CAPTURE_LIMIT_MS: u64 = 300_000;
const DICTATION_LIMIT_WARNING_MS: u64 = 270_000;
/// Long enough to read a result chip; short enough not to block the next dictation.
const RESULT_CHIP_HOLD: Duration = Duration::from_millis(1800);
/// How long the pill names a microphone that changed since the last dictation.
const MICROPHONE_NOTICE_HOLD: Duration = Duration::from_millis(2500);
const LAST_MICROPHONE_KEY: &str = "last_input_device";

/// Secure Input can stay on for minutes, so the notice is shown once each
/// time it is found on, not at every press while it lasts.
static SECURE_INPUT_TOLD: Mutex<Option<Option<i32>>> = Mutex::new(None);

/// `holder`: `None` when Secure Input is off, else the holding process (if
/// known). True the first time it is found on, or on with another holder.
fn should_tell_secure_input(holder: Option<Option<i32>>) -> bool {
    let Ok(mut told) = SECURE_INPUT_TOLD.lock() else {
        return holder.is_some();
    };
    match holder {
        None => {
            *told = None;
            false
        }
        Some(pid) => told.replace(pid) != Some(pid),
    }
}
const SECURE_INPUT_NOTICE_HOLD: Duration = Duration::from_millis(4000);

/// "Secure Input in 1Password · Esc won't cancel": what stops working while
/// an app holds Secure Input. 🌐 / Right ⌥ alone still arrive; key presses
/// (Esc, the arrows, other shortcuts) do not.
fn secure_input_notice(app: Option<&str>, arrows: bool) -> String {
    let effect = if arrows { "Esc and 🌐+arrows won't work" } else { "Esc won't cancel" };
    match app.map(str::trim).filter(|app| !app.is_empty()) {
        Some(app) => {
            let short: String = app.chars().take(20).collect();
            let short = if short.chars().count() < app.chars().count() {
                format!("{}…", short.trim_end())
            } else {
                short
            };
            format!("Secure Input in {short} · {effect}")
        }
        None => format!("Secure Input is on · {effect}"),
    }
}

/// Whether to name the microphone: only when an earlier dictation used
/// another one.
fn microphone_changed(previous: Option<&str>, device: &str) -> bool {
    previous.is_some_and(|previous| previous != device)
}

/// "Mic · AirPods Pro", shortened so the pill stays one line.
fn microphone_notice(device: &str) -> String {
    let name = device.trim();
    let short: String = name.chars().take(32).collect();
    if short.chars().count() < name.chars().count() {
        format!("Mic · {}…", short.trim_end())
    } else {
        format!("Mic · {short}")
    }
}
const ERROR_CHIP_HOLD: Duration = Duration::from_millis(3500);
const NOTICE_CHIP_HOLD: Duration = Duration::from_millis(2200);

/// What a registered global shortcut does.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ShortcutRole {
    Dictation,
    CycleLanguage,
    PasteLast,
    QuickTranslate,
}
impl ShortcutRole {
    fn label(self) -> &'static str {
        match self {
            Self::Dictation => "Dictation",
            Self::CycleLanguage => "language switching",
            Self::PasteLast => "pasting the last dictation",
            Self::QuickTranslate => "translating selected text",
        }
    }
}

/// Escape cancels a running shortcut dictation; it is registered only while
/// one is listening or transcribing.
const CANCEL_SHORTCUT: &str = "Escape";

/// Validates the shortcuts Murmela registers and rejects two roles sharing one
/// key combination (in any modifier order).
fn shortcut_set(entries: &[(ShortcutRole, &str)]) -> Result<Vec<(ShortcutRole, String)>> {
    let mut parsed: Vec<(ShortcutRole, u32)> = Vec::new();
    for (role, value) in entries {
        let id = Shortcut::from_str(value)?.id();
        if let Some((other, _)) = parsed.iter().find(|(_, other_id)| *other_id == id) {
            let first = other.label();
            let second = role.label();
            let first = first[..1].to_uppercase() + &first[1..];
            return Err(anyhow!("{first} and {second} need different shortcuts."));
        }
        parsed.push((*role, id));
    }
    Ok(entries
        .iter()
        .map(|(role, value)| (*role, (*value).to_owned()))
        .collect())
}

/// A short, plain reason for the overlay chip; the full message stays in the app.
fn overlay_reason(message: &str) -> &'static str {
    let lower = message.to_ascii_lowercase();
    if message.contains("TRANSCRIPTION_EMPTY") {
        "No speech heard"
    } else if message.contains("MODEL_MISSING") || message.contains("MODEL_CONTEXT_UNSUPPORTED") {
        "No dictation engine · open Murmela"
    } else if message.contains("LIVE_PAIR_SETUP") {
        "Engine not ready · open Murmela"
    } else if lower.contains("microphone")
        || lower.contains("input device")
        || lower.contains("capture")
        || lower.contains("recording worker")
    {
        "Microphone isn't working"
    } else if lower.contains("translation") {
        "Translation failed · open Murmela"
    } else if lower.contains("still transcribing") {
        "Still on the last one…"
    } else if lower.contains("recording is already active") {
        "Recording in the app"
    } else if lower.contains("timed out") {
        "Took too long · try again"
    } else {
        "Didn't work · open Murmela"
    }
}

fn cycle_key_transition(pressed: &AtomicBool, event: ShortcutState) -> bool {
    match event {
        ShortcutState::Released => {
            pressed.store(false, Ordering::SeqCst);
            false
        }
        ShortcutState::Pressed => !pressed.swap(true, Ordering::SeqCst),
    }
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum QuickDictationState {
    Idle,
    Listening,
    Processing,
    Inserted,
    ClipboardOnly,
    Error,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct QuickDictationStatusResponse {
    pub state: QuickDictationState,
    pub registered_shortcut: Option<String>,
    pub shortcut_mode: ShortcutMode,
    pub is_registered: bool,
    pub last_transcript_text: Option<String>,
    pub last_transcript_id: Option<String>,
    pub last_recording_path: Option<String>,
    pub last_error_message: Option<String>,
    pub last_model_name: Option<String>,
    pub last_insert_outcome: Option<InsertionOutcome>,
    pub last_insert_warning: Option<String>,
    pub last_duration_ms: Option<i64>,
    pub can_retry_streaming: bool,
}

impl Default for QuickDictationStatusResponse {
    fn default() -> Self {
        Self {
            state: QuickDictationState::Idle,
            registered_shortcut: None,
            shortcut_mode: ShortcutMode::PushToTalk,
            is_registered: false,
            last_transcript_text: None,
            last_transcript_id: None,
            last_recording_path: None,
            last_error_message: None,
            last_model_name: None,
            last_insert_outcome: None,
            last_insert_warning: None,
            last_duration_ms: None,
            can_retry_streaming: false,
        }
    }
}

#[derive(Clone)]
pub struct QuickDictationController {
    app: AppHandle,
    engine: Arc<dyn TranscriptionEngine>,
    recording_controller: RecordingController,
    db_path: std::path::PathBuf,
    desktop_shell: DesktopShellController,
    sound_player: Arc<Option<SoundPlayer>>,
    status: Arc<Mutex<QuickDictationStatusResponse>>,
    is_suspended: Arc<Mutex<bool>>,
    registered_shortcut: Arc<Mutex<Option<String>>>,
    paste_target: Arc<Mutex<Option<PasteTarget>>>,
    volume: Arc<VolumeDucker>,
    // Bumped on every `begin_listening`. The overlay-level poller captures the
    // generation it was spawned for and exits as soon as it is superseded, so
    // exactly one poller runs at a time (no zombie threads on intensive use).
    poller_generation: Arc<AtomicU64>,
    // Unix-millis timestamp of the last state transition, used by the watchdog
    // to detect a dictation that has been stuck in Listening/Processing.
    state_since_ms: Arc<AtomicI64>,
    translation: crate::translation::TranslationService,
    shortcut_pair: Arc<Mutex<Vec<(ShortcutRole, String)>>>,
    // Serializes registering and releasing the Escape cancel key.
    cancel_key: Arc<Mutex<()>>,
    // Text of the most recent shortcut dictation, kept for "Paste last dictation"
    // even after a later attempt fails or hears nothing.
    /// The last dictation and when it was made ("Paste last", tray recents).
    last_output: Arc<Mutex<Option<(String, Instant)>>>,
    cycle_pressed: Arc<AtomicBool>,
    live: Arc<Mutex<Option<LiveDictation>>>,
    /// Live dictation behind the record button on the Dictate screen.
    record_live: Arc<Mutex<Option<RecordButtonLive>>>,
    // Batch-model ASR admitted and loaded at press time (see `early_asr`).
    early: Arc<Mutex<Option<crate::early_asr::EarlyAsr>>>,
    recovery: Arc<Mutex<Option<LiveRecovery>>>,
    /// Resident live-pair helper; owned here, not by the processing queue.
    live_pair: crate::live_pair::LivePair,
    /// Event tap for the one-key shortcut (🌐 fn or Right ⌥), started on first use.
    key_tap: Arc<Mutex<Option<crate::key_gesture::tap::KeyTap>>>,
    /// Whether key + → / ← switches the output language (translation is on).
    language_combo: Arc<AtomicBool>,
    /// The current dictation was started from the app's own window (the
    /// Translate screen's microphone): its text stays in the app, unpasted.
    in_app: Arc<AtomicBool>,
    /// When the one-key shortcut went down, for a press that may become
    /// push-to-talk; the dictation's start timing counts from here.
    key_down_at: Arc<Mutex<Option<std::time::Instant>>>,
    /// A press that came while the previous dictation was still being
    /// transcribed; it starts when that one is done.
    queued_press: Arc<Mutex<Option<std::time::Instant>>>,
    /// When the current recording started, for the double-Esc rule.
    listening_since: Arc<Mutex<Option<std::time::Instant>>>,
    /// The first Esc of a double press on a long recording.
    first_esc: Arc<Mutex<Option<std::time::Instant>>>,
}

/// A press during transcription is kept this long at most.
const QUEUED_PRESS_LIMIT: Duration = Duration::from_secs(30);
/// Recordings longer than this need Esc twice to be discarded.
const DOUBLE_ESC_AFTER: Duration = Duration::from_secs(10);
/// The second Esc must follow the first within this window.
const DOUBLE_ESC_WINDOW: Duration = Duration::from_millis(1500);

/// Whether this Esc discards the dictation: always for a short recording; for
/// a long one only as the second press within `DOUBLE_ESC_WINDOW`.
fn esc_discards(recording_for: Option<Duration>, previous_esc_ago: Option<Duration>) -> bool {
    match recording_for {
        Some(length) if length > DOUBLE_ESC_AFTER => {
            previous_esc_ago.is_some_and(|ago| ago <= DOUBLE_ESC_WINDOW)
        }
        _ => true,
    }
}

/// Runs one-key gestures in order on a worker thread, off the event tap.
struct GestureSink {
    actions: Mutex<std::sync::mpsc::Sender<crate::key_gesture::Action>>,
    status: Arc<Mutex<QuickDictationStatusResponse>>,
    language_combo: Arc<AtomicBool>,
    recording: RecordingController,
    is_suspended: Arc<Mutex<bool>>,
    key_down_at: Arc<Mutex<Option<std::time::Instant>>>,
}

impl GestureSink {
    fn new(controller: QuickDictationController) -> Self {
        use crate::key_gesture::{Action, Arrow};
        let (tx, rx) = std::sync::mpsc::channel::<Action>();
        let status = controller.status.clone();
        let language_combo = controller.language_combo.clone();
        let recording = controller.recording_controller.clone();
        let is_suspended = controller.is_suspended.clone();
        let key_down_at = controller.key_down_at.clone();
        thread::Builder::new()
            .name("murmela-key-actions".into())
            .spawn(move || {
                for action in rx {
                    if controller.is_suspended.lock().map(|value| *value).unwrap_or(true) {
                        continue;
                    }
                    let result = match action {
                        Action::StartHold | Action::StartHandsFree => controller.begin_listening(),
                        Action::StopHold | Action::StopHandsFree => controller.finish_dictation(),
                        Action::Cycle(arrow) => {
                            let changed = match arrow {
                                Arrow::Next => controller.translation.cycle(),
                                Arrow::Previous => controller.translation.cycle_back(),
                            };
                            if let Err(error) = changed {
                                let _ = controller.app.emit("dictation-mode-error", error.to_string());
                            }
                            Ok(())
                        }
                    };
                    if let Err(error) = result {
                        eprintln!("[dictation] key gesture failed: {error}");
                        if matches!(action, Action::StartHold | Action::StartHandsFree) {
                            controller.explain_rejected_press(&error);
                        }
                    }
                }
            })
            .expect("key action thread");
        Self {
            actions: Mutex::new(tx),
            status,
            language_combo,
            recording,
            is_suspended,
            key_down_at,
        }
    }
}

impl crate::key_gesture::tap::Sink for GestureSink {
    fn act(&self, action: crate::key_gesture::Action) {
        if let Ok(sender) = self.actions.lock() {
            let _ = sender.send(action);
        }
    }
    fn dictating(&self) -> bool {
        self.status
            .lock()
            .map(|status| status.state == QuickDictationState::Listening)
            .unwrap_or(false)
    }
    fn language_combo_enabled(&self) -> bool {
        self.language_combo.load(Ordering::SeqCst)
    }
    /// Opens the microphone while the key is still being told apart from a
    /// tap (`HOLD_DELAY`), so push-to-talk records from the moment the key
    /// went down. A tap closes it again; nothing it heard is kept.
    fn prime(&self, likely: bool) {
        if let Ok(mut key_down_at) = self.key_down_at.lock() {
            *key_down_at = likely.then(std::time::Instant::now);
        }
        let idle = self
            .status
            .lock()
            .map(|status| {
                !matches!(
                    status.state,
                    QuickDictationState::Listening | QuickDictationState::Processing
                )
            })
            .unwrap_or(false);
        let suspended = self.is_suspended.lock().map(|value| *value).unwrap_or(true);
        // Never open the microphone from the lock screen or another user's session.
        if likely && idle && !suspended && !crate::session_state::session_locked() {
            self.recording.arm();
        } else if !likely {
            self.recording.disarm();
        }
    }
}

#[derive(Clone)]
struct LiveDictation {
    session_id: String,
    settings: AppSettings,
    vocabulary: Vec<vocabulary::VocabularyTerm>,
    handle: LiveHandle,
    /// Cohere writing finished windows while the user speaks (plan D7b).
    early_cohere: Option<crate::final_pass::EarlyPass>,
}

/// A record-button recording that Live dictation follows while it runs. The
/// recording itself is the button's; past five minutes or after a helper
/// failure the live text gives up and the file is transcribed at stop.
struct RecordButtonLive {
    live: LiveDictation,
    /// Set when the live text gave up; the recording goes on.
    gave_up: Arc<AtomicBool>,
    cancelled: Arc<AtomicBool>,
    /// The stopped recording, once the button stopped it.
    recording: Option<crate::audio_capture::RecordingResult>,
}

/// Where the Cohere final pass reads the dictation from.
enum FinalPassAudio<'a> {
    /// A live dictation: the session's audio and Cohere's early windows.
    Live(&'a crate::live_pair::LiveSession, Option<&'a crate::final_pass::EarlyPass>),
    /// A retried dictation, from its recording.
    Recording(&'a str),
}

/// A streaming shortcut dictation on the live pair.
#[derive(Clone)]
enum LiveHandle {
    Pair(crate::live_pair::LiveSession),
}
impl LiveHandle {
    fn activate(&self) {
        match self {
            Self::Pair(handle) => handle.activate(),
        }
    }
    fn cancel(&self) {
        match self {
            Self::Pair(handle) => handle.cancel(),
        }
    }
    fn model_name(&self) -> &'static str {
        match self {
            Self::Pair(_) => crate::live_pair::MODEL_NAME,
        }
    }
}

enum LiveEngine {
    Pair {
        config: crate::live_pair::Config,
        language: String,
    },
}
#[derive(Clone)]
struct LiveRecovery {
    recording: crate::audio_capture::RecordingResult,
    settings: AppSettings,
    vocabulary: Vec<vocabulary::VocabularyTerm>,
}

impl QuickDictationController {
    #[allow(clippy::too_many_arguments)]
    pub fn new(
        app: AppHandle,
        engine: Arc<dyn TranscriptionEngine>,
        recording_controller: RecordingController,
        db_path: std::path::PathBuf,
        desktop_shell: DesktopShellController,
        sound_player: Arc<Option<SoundPlayer>>,
        translation: crate::translation::TranslationService,
        live_pair: crate::live_pair::LivePair,
    ) -> Self {
        Self {
            app,
            translation,
            live_pair,
            shortcut_pair: Default::default(),
            cancel_key: Default::default(),
            last_output: Default::default(),
            cycle_pressed: Default::default(),
            live: Default::default(),
            record_live: Default::default(),
            early: Default::default(),
            recovery: Default::default(),
            engine,
            recording_controller,
            db_path,
            desktop_shell,
            sound_player,
            status: Arc::new(Mutex::new(QuickDictationStatusResponse::default())),
            is_suspended: Arc::new(Mutex::new(false)),
            registered_shortcut: Arc::new(Mutex::new(None)),
            paste_target: Arc::new(Mutex::new(None)),
            volume: Arc::new(VolumeDucker::new()),
            poller_generation: Arc::new(AtomicU64::new(0)),
            state_since_ms: Arc::new(AtomicI64::new(chrono::Utc::now().timestamp_millis())),
            key_tap: Default::default(),
            language_combo: Default::default(),
            in_app: Default::default(),
            key_down_at: Default::default(),
            queued_press: Default::default(),
            listening_since: Default::default(),
            first_esc: Default::default(),
        }
    }

    /// Starts, retargets or pauses the one-key shortcut for `settings.shortcut`.
    fn sync_key_gesture(&self, settings: &AppSettings, paused: bool) -> Result<()> {
        use crate::key_gesture::tap::{Key, KeyTap};
        use crate::key_gesture::{FN_KEY, RIGHT_OPTION_KEY};
        self.language_combo.store(
            settings.translation_enabled && crate::translation::platform_supported(),
            Ordering::SeqCst,
        );
        let key = match settings.shortcut.as_str() {
            FN_KEY => Some(Key::Fn),
            RIGHT_OPTION_KEY => Some(Key::RightOption),
            _ => None,
        }
        .filter(|_| !paused);
        let mut tap = self
            .key_tap
            .lock()
            .map_err(|_| anyhow!("Shortcut state unavailable"))?;
        if key.is_some() && tap.is_none() {
            // Creating the tap without Accessibility access makes macOS show
            // its "control this computer" prompt with no context. The app
            // explains the permission first; readiness polling starts the
            // tap once it is granted.
            if !crate::insertion::accessibility_trusted() {
                anyhow::bail!(
                    "KEY_TAP_UNAVAILABLE: Allow Murmela under Privacy & Security → {} to dictate with the 🌐 or Right ⌥ key.",
                    crate::permissions::control_permission_name()
                );
            }
            *tap = Some(KeyTap::start(GestureSink::new(self.clone()))?);
        }
        if let Some(tap) = tap.as_ref() {
            tap.set_key(key);
        }
        Ok(())
    }

    pub fn status(&self) -> QuickDictationStatusResponse {
        self.status
            .lock()
            .map(|status| status.clone())
            .unwrap_or_default()
    }

    fn register_pair(&self, pair: &[(ShortcutRole, String)]) -> Result<()> {
        for (role, shortcut) in pair.iter() {
            let role = *role;
            let controller = self.clone();
            self.app.global_shortcut().on_shortcut(
                shortcut.as_str(),
                move |_app, _shortcut, event| {
                    if controller
                        .is_suspended
                        .lock()
                        .map(|value| *value)
                        .unwrap_or(true)
                    {
                        return;
                    }
                    match role {
                        ShortcutRole::CycleLanguage => {
                            if cycle_key_transition(&controller.cycle_pressed, event.state()) {
                                if let Err(error) = controller.translation.cycle() {
                                    let _ = controller
                                        .app
                                        .emit("dictation-mode-error", error.to_string());
                                }
                            }
                        }
                        // On release, so the held modifiers do not reach the paste.
                        ShortcutRole::PasteLast => {
                            if event.state() == ShortcutState::Released {
                                let controller = controller.clone();
                                thread::spawn(move || {
                                    if let Err(error) = controller.paste_last() {
                                        eprintln!("[dictation] paste last failed: {error:#}");
                                    }
                                });
                            }
                        }
                        // On release, so the held modifiers do not reach the ⌘C.
                        ShortcutRole::QuickTranslate => {
                            if event.state() == ShortcutState::Released {
                                let app = controller.app.clone();
                                thread::spawn(move || {
                                    crate::quick_translate::trigger_from_shortcut(&app)
                                });
                            }
                        }
                        ShortcutRole::Dictation => {
                            if let Err(error) =
                                controller.handle_shortcut_event(event.state(), event.id)
                            {
                                eprintln!("[dictation] shortcut failed: {error}");
                                controller.explain_rejected_press(&error);
                            }
                        }
                    }
                },
            )?;
        }
        Ok(())
    }
    /// Keep the live-pair helper resident exactly while it is the selected,
    /// installed shortcut model.
    pub fn sync_live_pair(&self) {
        let Ok(settings) = storage::get_settings_from_db_path(&self.db_path) else {
            return;
        };
        self.sync_live_pair_with(&settings);
    }
    fn sync_live_pair_with(&self, settings: &AppSettings) {
        let live = Some(crate::live_pair::MODEL_ID);
        if settings.shortcut_dictation_selected_model_id.as_deref() != live
            && settings.quick_dictate_selected_model_id.as_deref() != live
        {
            self.live_pair.configure(None);
            return;
        }
        match crate::live_pair::config_for(&self.app, &self.translation.models_dir(), settings) {
            Ok(config) => self.live_pair.configure(Some(config)),
            Err(error) => self.live_pair.report_setup_error(error.to_string()),
        }
    }

    pub fn sync_shortcut_registration(&self) -> Result<QuickDictationStatusResponse> {
        let settings = storage::get_settings_from_db_path(&self.db_path)?;
        self.sync_live_pair_with(&settings);
        // A settings/model change must not leave a previous helper resident.
        self.translation.processing_queue().evict_idle();
        let mut registered = self
            .shortcut_pair
            .lock()
            .map_err(|_| anyhow!("Shortcut state unavailable"))?;
        let one_key = crate::key_gesture::is_key_gesture(&settings.shortcut);
        let mut entries = Vec::new();
        if !one_key {
            entries.push((ShortcutRole::Dictation, settings.shortcut.as_str()));
        }
        if settings.translation_enabled && crate::translation::platform_supported() {
            entries.push((
                ShortcutRole::CycleLanguage,
                settings.translation_cycle_shortcut.as_str(),
            ));
        }
        if !settings.paste_last_shortcut.trim().is_empty() {
            entries.push((ShortcutRole::PasteLast, settings.paste_last_shortcut.as_str()));
        }
        if let Some(shortcut) = crate::quick_translate::registered_shortcut(&settings) {
            entries.push((ShortcutRole::QuickTranslate, shortcut));
        }
        let next = shortcut_set(&entries)?;
        if *self
            .is_suspended
            .lock()
            .map_err(|_| anyhow!("Shortcut state unavailable"))?
        {
            return Ok(self.status());
        }
        let previous = registered.clone();
        self.app.global_shortcut().unregister_all()?;
        if let Err(error) = self.register_pair(&next) {
            let _ = self.app.global_shortcut().unregister_all();
            if let Err(restore) = self.register_pair(&previous) {
                let _ = self.app.global_shortcut().unregister_all();
                registered.clear();
                self.update_status(|status| status.is_registered = false)?;
                return Err(anyhow!(
                    "{error}; could not restore previous shortcuts: {restore}"
                ));
            }
            return Err(error);
        }
        *registered = next;
        self.cycle_pressed.store(false, Ordering::SeqCst);
        if let Err(error) = self.sync_key_gesture(&settings, false) {
            self.update_status(|status| {
                status.registered_shortcut = Some(settings.shortcut.clone());
                status.is_registered = false;
                status.last_error_message = Some(error.to_string());
            })?;
            // Missing Accessibility is the normal state of a fresh install,
            // not a failure: the app asks for it, and readiness polling
            // starts the key listener once it is granted.
            if !crate::insertion::accessibility_trusted() {
                return Ok(self.status());
            }
            return Err(error);
        }
        *self
            .registered_shortcut
            .lock()
            .map_err(|_| anyhow!("Shortcut state unavailable"))? = Some(settings.shortcut.clone());
        self.update_status(|status| {
            status.registered_shortcut = Some(settings.shortcut.clone());
            status.shortcut_mode = settings.shortcut_mode;
            status.is_registered = true;
            status.last_error_message = None;
        })?;
        // Re-registering cleared every shortcut, including a live Escape key.
        self.sync_cancel_key();
        Ok(self.status())
    }

    pub fn suspend_shortcut_registration(&self) -> Result<QuickDictationStatusResponse> {
        if self.translation.snapshot().busy {
            return Err(anyhow!(
                "Finish or cancel dictation before changing shortcuts."
            ));
        }
        let registration = self
            .shortcut_pair
            .lock()
            .map_err(|_| anyhow!("Shortcut state unavailable"))?;
        self.cycle_pressed.store(false, Ordering::SeqCst);
        if let Ok(mut suspended) = self.is_suspended.lock() {
            *suspended = true;
        }
        if let Ok(settings) = storage::get_settings_from_db_path(&self.db_path) {
            let _ = self.sync_key_gesture(&settings, true);
        }
        if let Err(error) = self.app.global_shortcut().unregister_all() {
            if let Ok(mut suspended) = self.is_suspended.lock() {
                *suspended = false;
            }
            let _ = self.app.global_shortcut().unregister_all();
            if let Err(restore) = self.register_pair(&registration) {
                self.update_status(|status| status.is_registered = false)?;
                return Err(anyhow!("{error}; restoring shortcuts failed: {restore}"));
            }
            return Err(error.into());
        }
        self.update_status(|status| {
            status.is_registered = false;
        })?;
        Ok(self.status())
    }

    pub fn resume_shortcut_registration(&self) -> Result<QuickDictationStatusResponse> {
        if let Ok(mut suspended) = self.is_suspended.lock() {
            *suspended = false;
        }
        self.sync_shortcut_registration()
    }

    fn handle_shortcut_event(
        &self,
        shortcut_state: ShortcutState,
        _shortcut_id: u32,
    ) -> Result<()> {
        let settings = storage::get_settings_from_db_path(&self.db_path)?;
        match settings.shortcut_mode {
            ShortcutMode::PushToTalk => match shortcut_state {
                ShortcutState::Pressed => self.begin_listening(),
                ShortcutState::Released => self.finish_dictation(),
            },
            ShortcutMode::Toggle => {
                if shortcut_state == ShortcutState::Pressed {
                    if self.status().state == QuickDictationState::Listening {
                        self.finish_dictation()
                    } else {
                        self.begin_listening()
                    }
                } else {
                    Ok(())
                }
            }
        }
    }

    fn begin_listening(&self) -> Result<()> {
        // A one-key press started its clock when the key went down.
        let pressed = self
            .key_down_at
            .lock()
            .ok()
            .and_then(|mut key_down_at| key_down_at.take())
            .filter(|at| at.elapsed() < Duration::from_secs(2))
            .unwrap_or_else(std::time::Instant::now);
        self.begin_listening_as(false, pressed)
    }

    /// Starts a dictation from the app's own window. The text streams to the
    /// overlay as usual and ends in `last_transcript_text` instead of being
    /// pasted. Returns the session id the overlay events carry.
    pub fn start_in_app(&self) -> Result<String> {
        if self.status().state == QuickDictationState::Listening {
            return Err(anyhow!("A dictation is already running."));
        }
        self.begin_listening_as(true, std::time::Instant::now())?;
        Ok(self.translation.current()?.id)
    }

    pub fn finish_in_app(&self) -> Result<()> {
        self.finish_dictation()
    }

    fn begin_listening_as(&self, in_app: bool, pressed: std::time::Instant) -> Result<()> {
        let result = self.begin_listening_inner(in_app, pressed);
        if result.is_err() {
            // A microphone opened ahead of this press is not needed.
            self.recording_controller.disarm();
        }
        result
    }

    fn begin_listening_inner(&self, in_app: bool, pressed: std::time::Instant) -> Result<()> {
        let _work = crate::shutdown::begin_work(true)?;
        // The key tap and global shortcuts still fire on the lock screen and
        // in a switched-away session; nothing may record there.
        if !in_app && crate::session_state::session_locked() {
            eprintln!("[dictation] shortcut ignored: the screen is locked or the session is inactive");
            return Ok(());
        }
        match self.status().state {
            QuickDictationState::Listening => return Ok(()),
            QuickDictationState::Processing if !in_app => {
                // Keep the press and start once the current text is in. A
                // second press (a toggle shortcut) takes it back.
                let mut queued = self
                    .queued_press
                    .lock()
                    .map_err(|_| anyhow!("Dictation state unavailable"))?;
                if queued.take().is_none() {
                    *queued = Some(std::time::Instant::now());
                    eprintln!("[dictation] press kept: starts when the current dictation is done");
                }
                return Ok(());
            }
            QuickDictationState::Processing => {
                return Err(anyhow!("Dictation is still transcribing."))
            }
            _ => {}
        }
        if self
            .recording_controller
            .status()
            .map(|status| {
                matches!(
                    status.state,
                    crate::audio_capture::RecordingOverlayState::Listening
                )
            })
            .unwrap_or(false)
        {
            return Err(anyhow!("Another recording is already active."));
        }

        let mut session = self.translation.begin()?;
        if in_app {
            // The app's text box takes the words as spoken; it translates them itself.
            session.mode = crate::translation::OutputMode::Original;
        }
        let generation = {
            let _status = self
                .status
                .lock()
                .map_err(|_| anyhow!("Dictation state unavailable"))?;
            self.poller_generation.fetch_add(1, Ordering::SeqCst) + 1
        };
        let reservation = self.translation.guard(&session);
        let settings = Some(storage::get_settings_from_db_path(&self.db_path)?);
        let selected = settings
            .as_ref()
            .and_then(|s| s.shortcut_dictation_selected_model_id.as_deref());
        let live_setup = if selected == Some(crate::live_pair::MODEL_ID) {
            // No queue admission: the models are resident, so pressing the
            // shortcut only resets streaming state.
            let settings = settings.as_ref().unwrap().clone();
            let setup = crate::live_pair::config_for(
                &self.app,
                &self.translation.models_dir(),
                &settings,
            )
            .and_then(|config| Ok((config, crate::live_pair::source_language(&settings)?)));
            let (config, language) = setup.inspect_err(|error| {
                let _ = self.set_error(error.to_string());
            })?;
            let terms = vocabulary::list_vocabulary_terms_from_db_path(&self.db_path)?;
            Some((settings, terms, LiveEngine::Pair { config, language }))
        } else {
            None
        };
        let early_request = match (&live_setup, &settings) {
            (None, Some(settings)) => self.early_asr_request(settings),
            _ => None,
        };
        if let Some(player) = self.sound_player.as_ref().as_ref() {
            player.begin_capture(
                settings
                    .as_ref()
                    .map(|settings| settings.sounds_enabled)
                    .unwrap_or(false),
            )?;
        }

        // The microphone opens first: everything else waits until it records.
        let capture = match self.recording_controller.start() {
            Ok(capture) => capture,
            Err(error) => {
                if let Some(player) = self.sound_player.as_ref().as_ref() {
                    player.finish_capture(false, true);
                }
                // Surface the failure (overlay "Failed" + status + log) so a wedged
                // microphone never silently swallows the dictation, then reset.
                let _ = self.set_error(error.to_string());
                return Err(error);
            }
        };
        crate::sound::announce_when_live(self.sound_player.clone(), &self.recording_controller, pressed);

        if settings
            .as_ref()
            .map(|settings| settings.volume_ducking_enabled)
            .unwrap_or(false)
        {
            self.duck_system_volume();
        }

        if let Ok(mut paste_target) = self.paste_target.lock() {
            *paste_target = if in_app { None } else { detect_frontmost_paste_target() };
        }
        self.in_app.store(in_app, Ordering::SeqCst);

        session.recording_id = capture.current_session_id.clone();
        if let Some(id) = &session.recording_id {
            self.translation.bind_recording(id.clone(), None);
        }
        *self
            .recovery
            .lock()
            .map_err(|_| anyhow!("Recovery state unavailable"))? = None;
        if crate::shutdown::is_shutting_down() {
            let _ = self.recording_controller.cancel();
            self.restore_system_volume();
            return Ok(());
        }
        self.desktop_shell
            .set_overlay_payload(DictationOverlayPayload {
                phase: OverlayPhase::Listening,
                audio_level: 0.0,
                session_id: Some(session.id.clone()),
                // The live pair is resident, so it listens at once.
                streaming_state: live_setup.as_ref().map(|(_, _, engine)| match engine {
                    LiveEngine::Pair { .. } => crate::desktop_shell::StreamingState::Listening,
                }),
                ..Default::default()
            })?;
        if let Ok(mut since) = self.listening_since.lock() {
            *since = Some(std::time::Instant::now());
        }
        if let Ok(mut first) = self.first_esc.lock() {
            *first = None;
        }
        self.announce_at_start(session.id.clone(), capture.active_input_device.clone());
        self.update_status(|status| {
            status.state = QuickDictationState::Listening;
            status.last_error_message = None;
            status.last_transcript_text = None;
            status.last_transcript_id = None;
            status.last_insert_outcome = None;
            status.last_insert_warning = None;
            status.can_retry_streaming = false;
        })?;
        // Bump the generation so any previous poller exits, then start the one
        // poller that belongs to this listening session.
        self.spawn_overlay_level_poller(generation, session.id.clone());
        if let Some((settings, terms, engine)) = live_setup {
            let tap = match self.recording_controller.live_tap() {
                Ok(tap) => tap,
                Err(error) => {
                    let _ = self.recording_controller.cancel();
                    let _ = self.set_error_owned(error.to_string(), generation);
                    return Err(error);
                }
            };
            let controller = self.clone();
            let owner = session.clone();
            let stop = Arc::new(move || {
                if controller.poller_generation.load(Ordering::SeqCst) == generation
                    && controller.translation.ensure_active(&owner).is_ok()
                {
                    let _ = controller.finish_dictation();
                }
            });
            // Cohere loads while the user speaks, ready for the final pass (plan D7).
            crate::final_pass::prepare(&self.translation.models_dir(), &settings);
            let handle = match engine {
                LiveEngine::Pair { config, language } => {
                    LiveHandle::Pair(crate::live_pair::start(
                        session.id.clone(),
                        tap,
                        session.cancelled.clone(),
                        self.live_pair.clone(),
                        config,
                        self.desktop_shell.clone(),
                        language,
                        stop,
                    )?)
                }
            };
            let early_cohere = match &handle {
                LiveHandle::Pair(pair) => crate::final_pass::start_early(
                    &self.translation.models_dir(),
                    &settings,
                    Arc::new(pair.clone()),
                ),
            };
            *self
                .live
                .lock()
                .map_err(|_| anyhow!("Live dictation state unavailable"))? = Some(LiveDictation {
                session_id: session.id.clone(),
                settings,
                vocabulary: terms,
                handle: handle.clone(),
                early_cohere,
            });
            handle.activate();
        }
        if let Some(request) = early_request {
            // Without a tap the model is still loaded; only the
            // while-recording transcription of long dictations is skipped.
            let tap = self.recording_controller.observe_tap().ok();
            match crate::early_asr::EarlyAsr::start(
                self.translation.clone(),
                session.clone(),
                tap,
                request,
                std::env::temp_dir(),
            ) {
                Ok(early) => match self.early.lock() {
                    Ok(mut slot) => *slot = Some(early),
                    Err(_) => early.cancel(),
                },
                Err(error) => eprintln!("[dictation] early model loading unavailable: {error:#}"),
            }
        }
        reservation.disarm();
        Ok(())
    }

    /// The ASR request for a batch-model shortcut dictation, built from the
    /// settings at press time. `None` when the selected model has nothing to
    /// load ahead of release (or cannot run); release then decides as before.
    fn early_asr_request(&self, settings: &AppSettings) -> Option<FileTranscriptionRequest> {
        let vocabulary_prompt = vocabulary::build_asr_prompt_from_db_path(&self.db_path)
            .ok()
            .flatten();
        let request = shortcut_asr_request(settings, vocabulary_prompt.as_ref(), String::new());
        match self.translation.batch_model_for(&request) {
            Ok(model) if crate::asr::engine_supports_preload(&model.engine) => Some(request),
            Ok(_) => None,
            Err(error) => {
                eprintln!("[dictation] model cannot be loaded early: {error:#}");
                None
            }
        }
    }

    fn take_early(&self, session_id: &str) -> Option<crate::early_asr::EarlyAsr> {
        let mut early = self.early.lock().ok()?;
        if early
            .as_ref()
            .is_some_and(|early| early.session_id() == session_id)
        {
            early.take()
        } else {
            None
        }
    }

    fn finish_dictation(&self) -> Result<()> {
        // Released before a kept press could start (push-to-talk let go
        // during the previous transcription): nothing to record.
        if self.status().state != QuickDictationState::Listening {
            if let Ok(mut queued) = self.queued_press.lock() {
                if queued.take().is_some() {
                    eprintln!("[dictation] kept press released before it started");
                }
            }
        }
        let Ok(session) = self.translation.current() else {
            return Ok(());
        };
        let generation = self.translation.with_active(&session, || {
            let mut status = self
                .status
                .lock()
                .map_err(|_| anyhow!("Dictation state unavailable"))?;
            if status.state != QuickDictationState::Listening {
                return Ok(None);
            }
            status.state = QuickDictationState::Processing;
            status.last_error_message = None;
            self.state_since_ms.store(chrono::Utc::now().timestamp_millis(), Ordering::SeqCst);
            drop(status);
            self.restore_system_volume();
            self.desktop_shell
                .processing_for_session(&session.id, "Finishing", false)?;
            self.update_status(|_| {})?;
            Ok(Some(self.poller_generation.load(Ordering::SeqCst)))
        })?;
        let Some(generation) = generation else {
            return Ok(());
        };

        let work = crate::shutdown::begin_work(true)?;
        let controller = self.clone();
        thread::spawn(move || {
            let _work = work;
            controller.finish_and_report(generation, session);
            drop(_work);
            controller.start_queued_press();
        });
        Ok(())
    }

    /// Runs the finishing worker and reports a failure on the overlay.
    fn finish_and_report(&self, generation: u64, session: crate::translation::DictationSession) {
        let controller = self;
        {
            if let Err(error) = controller.finish_dictation_worker(generation, session) {
                if controller.poller_generation.load(Ordering::SeqCst) != generation {
                    return;
                }
                eprintln!("[dictation] finish worker failed: {error:?}");
                // Silence is not a failure: say so neutrally instead of an error chip.
                if error.to_string().contains("TRANSCRIPTION_EMPTY") {
                    controller.restore_system_volume();
                    let _ = controller.update_status(|status| {
                        status.state = QuickDictationState::Idle;
                    });
                    let _ = controller.desktop_shell.flash(
                        OverlayPhase::Notice,
                        "No speech heard",
                        NOTICE_CHIP_HOLD,
                    );
                    return;
                }
                let _ = controller.set_error_owned(error.to_string(), generation);
            }
        }
    }

    /// Starts a press kept during the last transcription (see
    /// `begin_listening_inner`), unless it was released or is too old.
    fn start_queued_press(&self) {
        let queued = self.queued_press.lock().ok().and_then(|mut queued| queued.take());
        let Some(at) = queued else { return };
        if at.elapsed() > QUEUED_PRESS_LIMIT {
            return;
        }
        if let Err(error) = self.begin_listening_as(false, std::time::Instant::now()) {
            eprintln!("[dictation] kept press could not start: {error:#}");
            self.explain_rejected_press(&error);
        }
    }

    fn finish_dictation_worker(
        &self,
        generation: u64,
        session: crate::translation::DictationSession,
    ) -> Result<()> {
        let _session_guard = self.translation.guard(&session);
        if self.poller_generation.load(Ordering::SeqCst) != generation {
            return Ok(());
        }
        let in_app = self.in_app.load(Ordering::SeqCst);
        let recording = match self.recording_controller.stop_owned(
            session
                .recording_id
                .as_deref()
                .ok_or_else(|| anyhow!("Missing capture identity"))?,
        ) {
            Ok(result) => result,
            Err(error) => {
                if let Some(early) = self.take_early(&session.id) {
                    early.cancel();
                }
                if let Ok(mut live) = self.live.lock() {
                    if live
                        .as_ref()
                        .is_some_and(|live| live.session_id == session.id)
                    {
                        if let Some(live) = live.take() {
                            live.handle.cancel();
                        }
                    }
                }
                return Err(error);
            }
        };

        if self.poller_generation.load(Ordering::SeqCst) != generation {
            return Ok(());
        }
        let live = {
            let mut live = self
                .live
                .lock()
                .map_err(|_| anyhow!("Live dictation state unavailable"))?;
            if live
                .as_ref()
                .is_some_and(|live| live.session_id == session.id)
            {
                live.take()
            } else {
                None
            }
        };
        if live.is_some() {
            self.translation
                .phase(&session, "streaming_finishing", "Finishing")?;
        }
        let settings = match &live {
            Some(live) => live.settings.clone(),
            None => storage::get_settings_from_db_path(&self.db_path)?,
        };
        // Keep recovery material even when streaming failed before stop. Retry
        // is explicit and must use a copy action rather than the old paste target.
        self.translation.with_active(&session, || {
            self.update_status(|status| {
                status.last_recording_path = Some(recording.file_path.clone());
                status.last_duration_ms = Some(recording.duration_ms);
            })
        })?;
        if let Some(player) = self.sound_player.as_ref().as_ref() {
            player.finish_capture(settings.sounds_enabled, false);
        }
        let resolved_model_name = if let Some(live) = &live {
            Some(live.handle.model_name().into())
        } else {
            resolve_model_name(self.engine.as_ref(), &settings)?
        };
        let _permit;
        // Set when the live pair failed and a batch engine stepped in.
        let mut engine_notice: Option<String> = None;
        let corrected = if let Some(LiveDictation {
            handle: LiveHandle::Pair(handle),
            settings: live_settings,
            vocabulary: terms,
            early_cohere,
            ..
        }) = &live
        {
            let finished = handle.finish(&recording.session_id, recording.sample_count);
            // A failed or silent live result is not the end of the dictation
            // when another installed engine can transcribe the recording.
            let needs_fallback = match &finished {
                Err(_) => true,
                // Silence stays silent: Whisper would invent "Thank you."
                Ok(done) => {
                    done.text.trim().is_empty()
                        && recording.duration_ms >= LIVE_EMPTY_FALLBACK_MS
                        && recording_has_speech(std::path::Path::new(&recording.file_path))
                }
            };
            let fallback = needs_fallback
                .then(|| batch_fallback_model(self.engine.as_ref()))
                .flatten();
            if let Some(model) = fallback {
                match &finished {
                    Err(error) => {
                        eprintln!(
                            "[dictation] live pair failed ({error:#}); transcribing with {}",
                            model.model_name
                        );
                        handle.cancel();
                    }
                    Ok(_) => eprintln!(
                        "[dictation] live pair heard nothing in {} ms; transcribing with {}",
                        recording.duration_ms, model.model_name
                    ),
                }
                self.translation.ensure_active(&session)?;
                self.translation
                    .phase(&session, "transcribing", "Transcribing")?;
                let vocabulary_prompt = vocabulary::build_asr_prompt_from_db_path(&self.db_path)?;
                let mut request = shortcut_asr_request(
                    live_settings,
                    vocabulary_prompt.as_ref(),
                    recording.file_path.clone(),
                );
                request.selected_model_id = Some(model.id.clone());
                let (permit, warm_worker) = self.translation.acquire_for_asr(&session)?;
                _permit = permit;
                let transcript =
                    self.translation
                        .transcribe(&session, request, &_permit, warm_worker)?;
                engine_notice = Some(fallback_notice(&model));
                vocabulary::correct_transcript_with_terms(terms, transcript)?
            } else {
                let completed = match finished {
                    Ok(completed) => completed,
                    Err(error) => {
                        let _ = self.translation.with_active(&session, || {
                            *self
                                .recovery
                                .lock()
                                .map_err(|_| anyhow!("Recovery unavailable"))? = Some(LiveRecovery {
                                recording: recording.clone(),
                                settings: live_settings.clone(),
                                vocabulary: terms.clone(),
                            });
                            self.update_status(|status| status.can_retry_streaming = true)?;
                            Ok(())
                        });
                        handle.cancel();
                        return Err(error);
                    }
                };
                self.translation.ensure_active(&session)?;
                // The helper holds no admission; translation still must not run
                // beside another heavy job.
                if session.mode != crate::translation::OutputMode::Original {
                    _permit = self.translation.acquire(&session)?;
                }
                let text = self.cohere_final_text(
                    live_settings,
                    FinalPassAudio::Live(handle, early_cohere.as_ref()),
                    completed.text,
                    completed.language.as_deref(),
                    terms,
                );
                vocabulary::correct_transcript_with_terms(
                    terms,
                    crate::live_pair::transcript(
                        &session.id,
                        text,
                        recording.duration_ms,
                        completed.language,
                        completed.warning,
                    ),
                )?
            }
        } else {
            // The model was admitted and loaded at press time; take over the
            // worker (and anything already transcribed). If that preparation
            // failed, fall back to loading on release.
            let prepared = match self.take_early(&session.id) {
                Some(early) => {
                    self.translation
                        .phase(&session, "waiting", "Waiting for local processing…")?;
                    match early.finish(&self.translation, &session) {
                        Ok(handoff) => Some(handoff),
                        Err(error) => {
                            self.translation.ensure_active(&session)?;
                            eprintln!(
                                "[dictation] early model unavailable, loading on release: {error:#}"
                            );
                            None
                        }
                    }
                }
                None => None,
            };
            let vocabulary_prompt = vocabulary::build_asr_prompt_from_db_path(&self.db_path)?;
            if let Some(prompt) = &vocabulary_prompt {
                eprintln!(
                    "[dictation] dictionary prompt enabled: included={} truncated={}",
                    prompt.included_count, prompt.truncated_count
                );
            }
            let request = shortcut_asr_request(
                &settings,
                vocabulary_prompt.as_ref(),
                recording.file_path.clone(),
            );
            let transcript = if let Some(handoff) = prepared {
                self.translation
                    .phase(&session, "transcribing", "Transcribing")?;
                let (transcript, permit) = crate::early_asr::complete(
                    &self.translation,
                    &session,
                    request,
                    handoff,
                    &std::env::temp_dir(),
                )?;
                _permit = permit;
                transcript
            } else {
                let (permit, warm_worker) = self.translation.acquire_for_asr(&session)?;
                _permit = permit;
                self.translation
                    .transcribe(&session, request, &_permit, warm_worker)?
            };

            match vocabulary::correct_transcript_result(&self.db_path, transcript) {
                Ok(result) => result,
                Err(error) => {
                    return Err(error);
                }
            }
        };
        // Fillers and long stutters out, after vocabulary correction and
        // before translation (plan E1).
        let corrected = if settings.remove_fillers {
            crate::text_cleanup::tidy_dictation(corrected)
        } else {
            corrected
        };
        // Spoken times and dates in digits ("at 9:30", "22. September").
        let corrected = crate::spoken_numbers::digits_for_dictation(corrected);
        // Paragraphs in long dictations (plan E6).
        let corrected = if settings.paragraph_breaks {
            crate::text_cleanup::paragraphs_for(corrected, recording.duration_ms)
        } else {
            corrected
        };

        if self.poller_generation.load(Ordering::SeqCst) != generation {
            return Ok(());
        }
        self.translation.with_active(&session, || {
            self.desktop_shell
                .finalize_stream_text(&session.id, corrected.plain_text.clone())
        })?;
        let output = self
            .translation
            .process(&session, &corrected, recording.duration_ms)?;
        self.translation.ensure_active(&session)?;
        let translated = session.mode != crate::translation::OutputMode::Original;
        let mut saved_transcript_id = output.transcript_id.clone();
        // A translation that failed its checks twice falls back to the original.
        let fallback_warning = (output.status != "completed" && output.fallback_to_original)
            .then(|| {
                output
                    .error_message
                    .clone()
                    .unwrap_or_else(|| "Translation check failed. The original was used.".into())
            });
        if output.status != "completed" && fallback_warning.is_none() {
            self.translation.with_active(&session, || {
                self.update_status(|status| {
                    status.last_transcript_text = Some(corrected.plain_text.clone());
                    status.last_transcript_id = saved_transcript_id.clone();
                })
            })?;
            return Err(anyhow!(output
                .error_message
                .unwrap_or_else(|| "Translation failed.".into())));
        }
        let output_text = if fallback_warning.is_some() {
            corrected.plain_text.clone()
        } else {
            output.output_text.unwrap_or_default()
        };
        // Silence or noise can come back as a lone "." or "?": nothing to paste.
        if !has_words(&output_text) {
            self.translation.with_active(&session, || {
                self.update_status(|status| status.state = QuickDictationState::Idle)?;
                self.desktop_shell
                    .flash(OverlayPhase::Notice, "No speech heard", NOTICE_CHIP_HOLD)
            })?;
            return Ok(());
        }
        if let Ok(mut last) = self.last_output.lock() {
            *last = Some((output_text.clone(), Instant::now()));
        }
        self.translation.ensure_active(&session)?;
        if in_app {
            // The app shows the text itself (and keeps it in its own Library
            // entry): nothing to paste, save or flash.
            self.translation.with_active(&session, || {
                self.desktop_shell
                    .set_overlay_payload(DictationOverlayPayload::default())?;
                self.update_status(|status| {
                    status.state = QuickDictationState::Idle;
                    status.last_transcript_text = Some(output_text.clone());
                    status.last_transcript_id = None;
                    status.last_recording_path = Some(recording.file_path.clone());
                    status.last_error_message = None;
                    status.last_model_name = resolved_model_name.clone();
                    status.last_insert_outcome = None;
                    status.last_insert_warning = fallback_warning.clone();
                    status.last_duration_ms = Some(recording.duration_ms);
                })
            })?;
            crate::sound::notify(
                &self.app,
                crate::sound::FeedbackCue::Complete,
                &format!("dictation:{}", recording.file_path),
            );
            self.refresh_tray_recents();
            record_dictation_stats(&self.app, &self.db_path, &output_text, recording.duration_ms);
            return Ok(());
        }
        // History is written after the paste, so the text reaches the app
        // first; a reset after the paste still keeps the entry.
        // The pasted text may end with a space (plan E7); History keeps it without.
        let insert_report = match self.perform_insertion(
            crate::text_cleanup::with_trailing_space(&output_text, settings.trailing_space),
            settings.insert_behavior,
            generation,
            &session,
        ) {
            Ok(outcome) => outcome,
            Err(error) => {
                if self.poller_generation.load(Ordering::SeqCst) != generation {
                    return Ok(());
                }
                self.translation.ensure_active(&session)?;
                if saved_transcript_id.is_none() && !translated && session.save_history {
                    saved_transcript_id = self
                        .translation
                        .with_active(&session, || {
                            storage::save_quick_dictation_transcript(
                                &self.db_path,
                                &corrected,
                                recording.duration_ms,
                            )
                        })
                        .ok()
                        .map(|s| s.id);
                }
                self.translation.with_active(&session, || {
                    self.update_status(|status| {
                        status.last_transcript_text = Some(output_text.clone());
                        status.last_transcript_id = saved_transcript_id.clone();
                        status.last_recording_path = Some(recording.file_path.clone());
                        status.last_model_name = resolved_model_name.clone();
                        status.last_duration_ms = Some(recording.duration_ms);
                    })
                })?;
                return Err(error);
            }
        };
        let insert_outcome = insert_report.outcome;
        let insert_outcome_is_pasted = matches!(insert_outcome, InsertionOutcome::Pasted);

        if saved_transcript_id.is_none() && !translated && session.save_history {
            saved_transcript_id = self
                .translation
                .with_active(&session, || {
                    storage::save_quick_dictation_transcript(
                        &self.db_path,
                        &corrected,
                        recording.duration_ms,
                    )
                })
                .ok()
                .map(|s| s.id);
        }
        if self.poller_generation.load(Ordering::SeqCst) != generation {
            return Ok(());
        }

        let next_state = match insert_outcome {
            InsertionOutcome::Pasted => QuickDictationState::Inserted,
            InsertionOutcome::ClipboardOnly => QuickDictationState::ClipboardOnly,
        };
        let result_phase = match insert_outcome {
            InsertionOutcome::Pasted => OverlayPhase::Inserted,
            InsertionOutcome::ClipboardOnly => OverlayPhase::ClipboardOnly,
        };
        self.translation.with_active(&session, || {
            self.update_status(|status| {
                status.state = next_state;
                status.last_transcript_text = Some(output_text.clone());
                status.last_transcript_id = saved_transcript_id.clone();
                status.last_recording_path = Some(recording.file_path.clone());
                status.last_error_message = None;
                status.last_model_name = resolved_model_name.clone();
                status.last_insert_outcome = Some(insert_outcome);
                status.last_insert_warning = insert_report
                    .warning
                    .map(|warning| warning.message())
                    .or_else(|| fallback_warning.clone());
                status.last_duration_ms = Some(recording.duration_ms);
            })
        })?;
        // Flash the result on the overlay so users get feedback even when
        // they're focused on a different app (the in-window toast can't reach
        // them there). The hide is scheduled in `schedule_idle_reset`.
        self.translation.with_active(&session, || {
            self.desktop_shell
                .set_overlay_payload(DictationOverlayPayload {
                    phase: result_phase,
                    audio_level: 0.0,
                    status_text: insert_report
                        .warning
                        .map(|warning| warning.overlay_label().to_string())
                        .or_else(|| engine_notice.clone())
                        .or_else(|| {
                            fallback_warning
                                .as_ref()
                                .map(|_| "Original pasted · translation check failed".to_string())
                        })
                        .or_else(|| {
                            (!settings.serious_mode
                                && insert_outcome_is_pasted
                                && is_blah_blah(&output_text))
                            .then(|| "Very profound. Pasted anyway. 😉".to_string())
                        }),
                    duration_limit_reached: recording.duration_ms as u64
                        >= DICTATION_CAPTURE_LIMIT_MS - 1_000,
                    ..Default::default()
                })
        })?;
        crate::sound::notify(
            &self.app,
            crate::sound::FeedbackCue::Complete,
            &format!("dictation:{}", recording.file_path),
        );
        self.schedule_idle_reset();
        self.refresh_tray_recents();
        record_dictation_stats(&self.app, &self.db_path, &output_text, recording.duration_ms);
        Ok(())
    }

    /// Pastes on the dictation's worker thread. It used to run on the main
    /// thread, which froze Murmela's interface for every paste and made a
    /// paste into Murmela's own window insert the old clipboard: the ⌘V could
    /// only be handled after the clipboard had been restored.
    /// Live dictation's final text: Cohere's rewrite when it is installed,
    /// on and plausible, else Parakeet's (plan D7).
    /// Starts Live dictation on the record button's recording when it is the
    /// button's engine. Words then stream to the pill and the Dictate screen
    /// as for the shortcut. Returns whether it started.
    pub fn start_record_button_live(&self, session: &crate::translation::DictationSession) -> Result<bool> {
        self.cancel_record_button_live();
        let settings = storage::get_settings_from_db_path(&self.db_path)?;
        if settings.quick_dictate_selected_model_id.as_deref() != Some(crate::live_pair::MODEL_ID) {
            return Ok(false);
        }
        let models_dir = self.translation.models_dir();
        let config = crate::live_pair::config_for(&self.app, &models_dir, &settings)?;
        let language = crate::live_pair::source_language(&settings)?;
        let terms = vocabulary::list_vocabulary_terms_from_db_path(&self.db_path)?;
        // Not `live_tap`: that would end the button's recording at five minutes.
        let tap = self.recording_controller.observe_tap()?;
        let cancelled = Arc::new(AtomicBool::new(false));
        let gave_up = Arc::new(AtomicBool::new(false));
        let stop = {
            let cancelled = cancelled.clone();
            let gave_up = gave_up.clone();
            let shell = self.desktop_shell.clone();
            let id = session.id.clone();
            Arc::new(move || {
                gave_up.store(true, Ordering::SeqCst);
                cancelled.store(true, Ordering::SeqCst);
                shell.drop_stream(&id);
            })
        };
        crate::final_pass::prepare(&models_dir, &settings);
        let handle = crate::live_pair::start(
            session.id.clone(),
            tap,
            cancelled.clone(),
            self.live_pair.clone(),
            config,
            self.desktop_shell.clone(),
            language,
            stop,
        )?;
        let early_cohere = crate::final_pass::start_early(&models_dir, &settings, Arc::new(handle.clone()));
        *self
            .record_live
            .lock()
            .map_err(|_| anyhow!("Live dictation state unavailable"))? = Some(RecordButtonLive {
            live: LiveDictation {
                session_id: session.id.clone(),
                settings,
                vocabulary: terms,
                handle: LiveHandle::Pair(handle.clone()),
                early_cohere,
            },
            gave_up,
            cancelled,
            recording: None,
        });
        handle.activate();
        Ok(true)
    }

    /// Hands the stopped recording to the record button's live session.
    pub fn record_button_stopped(&self, recording: &crate::audio_capture::RecordingResult) {
        if let Ok(mut live) = self.record_live.lock() {
            if let Some(live) = live.as_mut() {
                live.recording = Some(recording.clone());
            }
        }
    }

    pub fn cancel_record_button_live(&self) {
        let taken = self.record_live.lock().ok().and_then(|mut live| live.take());
        if let Some(live) = taken {
            live.cancelled.store(true, Ordering::SeqCst);
            if let Some(early) = &live.live.early_cohere {
                early.stop();
            }
        }
    }

    /// The record button's text from Live dictation (and Cohere), with the
    /// Dictionary applied. `None` when there was no live session for this
    /// dictation, or it gave up: the caller transcribes the file instead.
    pub fn finish_record_button_live(
        &self,
        session: &crate::translation::DictationSession,
    ) -> Option<crate::asr::TranscriptResult> {
        let taken = self.record_live.lock().ok().and_then(|mut live| {
            live.as_ref()
                .is_some_and(|live| live.live.session_id == session.id)
                .then(|| live.take())
                .flatten()
        })?;
        let LiveHandle::Pair(handle) = &taken.live.handle;
        let give_up = |why: &str| {
            eprintln!("[record-button] live dictation {why}; transcribing the recording");
            taken.cancelled.store(true, Ordering::SeqCst);
            if let Some(early) = &taken.live.early_cohere {
                early.stop();
            }
            None
        };
        let Some(recording) = taken.recording.clone() else {
            return give_up("has no stopped recording");
        };
        if taken.gave_up.load(Ordering::SeqCst) {
            return give_up("stopped early (five-minute limit or a helper failure)");
        }
        let completed = match handle.finish(&recording.session_id, recording.sample_count) {
            Ok(done) => done,
            Err(error) => return give_up(&format!("failed ({error:#})")),
        };
        // Silence stays silent, but speech the live pair missed goes to a file engine.
        if completed.text.trim().is_empty()
            && recording.duration_ms >= LIVE_EMPTY_FALLBACK_MS
            && recording_has_speech(std::path::Path::new(&recording.file_path))
        {
            return give_up("heard nothing");
        }
        let live = &taken.live;
        let text = self.cohere_final_text(
            &live.settings,
            FinalPassAudio::Live(handle, live.early_cohere.as_ref()),
            completed.text,
            completed.language.as_deref(),
            &live.vocabulary,
        );
        vocabulary::correct_transcript_with_terms(
            &live.vocabulary,
            crate::live_pair::transcript(
                &session.id,
                text,
                recording.duration_ms,
                completed.language,
                completed.warning,
            ),
        )
        .inspect_err(|error| eprintln!("[record-button] Dictionary correction failed: {error:#}"))
        .ok()
    }

    fn cohere_final_text(
        &self,
        settings: &crate::settings::AppSettings,
        audio: FinalPassAudio<'_>,
        parakeet_text: String,
        language: Option<&str>,
        terms: &[vocabulary::VocabularyTerm],
    ) -> String {
        let early = match audio {
            FinalPassAudio::Live(_, early) => early,
            FinalPassAudio::Recording(_) => None,
        };
        let finish_early = || {
            // Frees the GPU now rather than when the dictation is dropped.
            if let Some(early) = early {
                early.stop();
            }
        };
        if !settings.live_pair_final_pass || parakeet_text.trim().is_empty() {
            finish_early();
            return parakeet_text;
        }
        let models_dir = self.translation.models_dir();
        if crate::model_downloads::installed_cohere_path(&models_dir).is_none() {
            finish_early();
            return parakeet_text;
        }
        let samples = match audio {
            // The audio the live pair heard, which the early windows were cut from.
            FinalPassAudio::Live(session, _) => session.samples(),
            FinalPassAudio::Recording(path) => match crate::audio_preprocess::decode_wav_file(std::path::Path::new(path)) {
                Ok(audio) => audio.samples,
                Err(error) => {
                    eprintln!("[final-pass] recording unreadable, kept Parakeet: {error:#}");
                    return parakeet_text;
                }
            },
        };
        match crate::final_pass::final_text(&models_dir, settings, &samples, &parakeet_text, language, early) {
            Some(cohere) => {
                // Cohere knows no vocabulary: a term only Parakeet heard right
                // is taken from its text.
                let language = language.map(|code| code.split(['-', '_']).next().unwrap_or(code));
                let (text, rescued) = vocabulary::rescue_terms(&cohere, &parakeet_text, terms, language);
                if !rescued.is_empty() {
                    eprintln!("[final-pass] {} Dictionary terms taken from the live text", rescued.len());
                }
                text
            }
            None => parakeet_text,
        }
    }

    fn perform_insertion(
        &self,
        text: String,
        behavior: crate::settings::InsertBehavior,
        generation: u64,
        session: &crate::translation::DictationSession,
    ) -> Result<InsertionReport> {
        let paste_target = self
            .paste_target
            .lock()
            .ok()
            .and_then(|target| target.clone());
        let is_current = || -> Result<()> {
            if crate::shutdown::is_shutting_down()
                || self.poller_generation.load(Ordering::SeqCst) != generation
            {
                return Err(anyhow!("Dictation was reset."));
            }
            self.translation.ensure_active(session)
        };
        is_current()?;
        self.translation.with_active(session, || {
            self.desktop_shell
                .set_overlay_payload(DictationOverlayPayload::default())
        })?;
        crate::insertion::insert_text(&self.app, &text, behavior, paste_target.as_ref(), is_current)
    }

    /// Explicit recovery returns text for the user to copy. It never uses the
    /// original application's paste target or changes the clipboard.
    pub fn retry_streaming(&self) -> Result<QuickDictationStatusResponse> {
        let _work = crate::shutdown::begin_work(true)?;
        let recovery = self
            .recovery
            .lock()
            .map_err(|_| anyhow!("Recovery unavailable"))?
            .clone()
            .ok_or_else(|| anyhow!("No failed live recording is available."))?;
        let session = self.translation.begin()?;
        let _guard = self.translation.guard(&session);
        let generation = {
            let _status = self
                .status
                .lock()
                .map_err(|_| anyhow!("Dictation state unavailable"))?;
            self.poller_generation.fetch_add(1, Ordering::SeqCst) + 1
        };
        let result = (|| -> Result<()> {
            let prepared = crate::audio_preprocess::decode_audio_file(std::path::Path::new(
                &recovery.recording.file_path,
            ))?;
            if prepared.samples.len() > crate::live_pair::MAX_SAMPLES {
                return Err(anyhow!("LIVE_PAIR_LIMIT: This recording exceeds five minutes."));
            }
            let count = prepared.samples.len();
            let tap =
                crate::audio_capture::CaptureTap::from_recording(session.id.clone(), prepared);
            self.translation.with_active(&session, || {
                self.update_status(|status| {
                    status.state = QuickDictationState::Processing;
                    status.last_error_message = None;
                })?;
                self.desktop_shell
                    .set_overlay_payload(DictationOverlayPayload {
                        session_id: Some(session.id.clone()),
                        phase: OverlayPhase::Processing,
                        streaming_state: Some(crate::desktop_shell::StreamingState::Preparing),
                        ..Default::default()
                    })
            })?;
            self.translation.phase(
                &session,
                "streaming_finishing",
                "Retrying live transcription",
            )?;
            let _permit;
            let source = {
                // The same live session handling, fed from the stored recording.
                let handle = crate::live_pair::start(
                    session.id.clone(),
                    tap,
                    session.cancelled.clone(),
                    self.live_pair.clone(),
                    crate::live_pair::config_for(
                        &self.app,
                        &self.translation.models_dir(),
                        &recovery.settings,
                    )?,
                    self.desktop_shell.clone(),
                    crate::live_pair::source_language(&recovery.settings)?,
                    Arc::new(|| {}),
                )?;
                handle.activate();
                let completion = match handle.finish(&session.id, count) {
                    Ok(done) => done,
                    Err(error) => {
                        handle.cancel();
                        return Err(error);
                    }
                };
                self.translation.ensure_active(&session)?;
                if session.mode != crate::translation::OutputMode::Original {
                    _permit = self.translation.acquire(&session)?;
                }
                let text = self.cohere_final_text(
                    &recovery.settings,
                    FinalPassAudio::Recording(&recovery.recording.file_path),
                    completion.text,
                    completion.language.as_deref(),
                    &recovery.vocabulary,
                );
                vocabulary::correct_transcript_with_terms(
                    &recovery.vocabulary,
                    crate::live_pair::transcript(
                        &session.id,
                        text,
                        recovery.recording.duration_ms,
                        completion.language,
                        completion.warning,
                    ),
                )?
            };
            let source = if recovery.settings.remove_fillers {
                crate::text_cleanup::tidy_dictation(source)
            } else {
                source
            };
            let source = crate::spoken_numbers::digits_for_dictation(source);
            let source = if recovery.settings.paragraph_breaks {
                crate::text_cleanup::paragraphs_for(source, recovery.recording.duration_ms)
            } else {
                source
            };
            let output =
                self.translation
                    .process(&session, &source, recovery.recording.duration_ms)?;
            self.translation.ensure_active(&session)?;
            if output.status != "completed" {
                return Err(anyhow!(output.error_message.unwrap_or_else(|| {
                    "Translation failed. The original text is available.".into()
                })));
            }
            let mut saved = output.transcript_id;
            if session.mode == crate::translation::OutputMode::Original && session.save_history {
                saved = Some(
                    self.translation
                        .with_active(&session, || {
                            storage::save_quick_dictation_transcript(
                                &self.db_path,
                                &source,
                                recovery.recording.duration_ms,
                            )
                        })?
                        .id,
                );
            }
            self.translation.with_active(&session, || {
                self.update_status(|status| {
                    status.state = QuickDictationState::Idle;
                    status.last_transcript_text = output.output_text.clone();
                    status.last_transcript_id = saved.clone();
                    status.last_model_name = Some(crate::live_pair::MODEL_NAME.into());
                    status.last_error_message = None;
                    status.last_insert_outcome = None;
                    status.last_insert_warning = None;
                    status.can_retry_streaming = false;
                })?;
                *self
                    .recovery
                    .lock()
                    .map_err(|_| anyhow!("Recovery unavailable"))? = None;
                self.desktop_shell.set_overlay_payload(Default::default())
            })?;
            Ok(())
        })();
        if let Err(error) = result {
            let _ = self.set_error_owned(error.to_string(), generation);
            return Err(error);
        }
        Ok(self.status())
    }

    fn spawn_overlay_level_poller(&self, generation: u64, session_id: String) {
        let controller = self.clone();
        thread::spawn(move || {
            let started = std::time::Instant::now();
            let mut warned = false;
            // Exit as soon as this poller is superseded by a newer listening
            // session OR the state leaves Listening. Both guards together make
            // it impossible to accumulate zombie pollers under intensive use.
            while controller.poller_generation.load(Ordering::SeqCst) == generation
                && controller.status().state == QuickDictationState::Listening
            {
                let level = controller.recording_controller.input_level().unwrap_or(0.0);
                let _ = controller.desktop_shell.update_level(&session_id, level);
                // Live dictation sessions enforce the same limit in their own stream.
                let live = controller
                    .live
                    .lock()
                    .map(|live| live.is_some())
                    .unwrap_or(false);
                let elapsed_ms = started.elapsed().as_millis() as u64;
                if !live && !warned && elapsed_ms >= DICTATION_LIMIT_WARNING_MS {
                    warned = true;
                    let _ = controller
                        .desktop_shell
                        .set_listening_notice(&session_id, "30 s left · 5-minute limit");
                }
                if !live && elapsed_ms >= DICTATION_CAPTURE_LIMIT_MS {
                    controller.desktop_shell.stream_duration_limit(&session_id);
                    if let Err(error) = controller.finish_dictation() {
                        eprintln!("[dictation] limit finish failed: {error:?}");
                    }
                    break;
                }
                thread::sleep(Duration::from_millis(100));
            }
        });
    }

    fn schedule_idle_reset(&self) {
        let revision = self.desktop_shell.overlay_revision();
        let generation = self.poller_generation.load(Ordering::SeqCst);
        let transition = self.state_since_ms.load(Ordering::SeqCst);
        self.schedule_idle_reset_at(revision, generation, transition, RESULT_CHIP_HOLD);
    }
    fn schedule_idle_reset_at(
        &self,
        revision: u64,
        generation: u64,
        transition: i64,
        hold: Duration,
    ) {
        let controller = self.clone();
        thread::spawn(move || {
            thread::sleep(hold);
            if controller.poller_generation.load(Ordering::SeqCst) != generation
                || controller.state_since_ms.load(Ordering::SeqCst) != transition
            {
                return;
            }
            let current = controller.status();
            if matches!(
                current.state,
                QuickDictationState::Inserted
                    | QuickDictationState::ClipboardOnly
                    | QuickDictationState::Error
            ) {
                let _ = controller
                    .desktop_shell
                    .set_overlay_if_revision(revision, DictationOverlayPayload::default());
                if let Err(error) = controller.update_status(|status| {
                    if controller.poller_generation.load(Ordering::SeqCst) == generation
                        && controller.state_since_ms.load(Ordering::SeqCst) == transition
                        && matches!(
                            status.state,
                            QuickDictationState::Inserted
                                | QuickDictationState::ClipboardOnly
                                | QuickDictationState::Error
                        )
                    {
                        status.state = QuickDictationState::Idle;
                    }
                }) {
                    eprintln!("[dictation] failed to reset to idle: {error:?}");
                }
            }
        });
    }

    fn set_error(&self, message: String) -> Result<()> {
        self.set_error_owned(message, self.poller_generation.load(Ordering::SeqCst))
    }
    fn set_error_owned(&self, message: String, generation: u64) -> Result<()> {
        let mut status = self
            .status
            .lock()
            .map_err(|_| anyhow!("Dictation state unavailable"))?;
        if self.poller_generation.load(Ordering::SeqCst) != generation {
            return Ok(());
        }
        self.restore_system_volume();
        if let Some(player) = self.sound_player.as_ref().as_ref() {
            player.finish_capture(false, true);
        }
        crate::sound::notify(
            &self.app,
            crate::sound::FeedbackCue::Error,
            &format!(
                "dictation-error:{}",
                self.state_since_ms.load(Ordering::SeqCst)
            ),
        );
        self.desktop_shell
            .set_overlay_payload(DictationOverlayPayload {
                phase: OverlayPhase::Failed,
                audio_level: 0.0,
                status_text: Some(overlay_reason(&message).into()),
                ..Default::default()
            })?;
        status.state = QuickDictationState::Error;
        status.last_error_message = Some(message);
        let transition = chrono::Utc::now().timestamp_millis();
        self.state_since_ms.store(transition, Ordering::SeqCst);
        let revision = self.desktop_shell.overlay_revision();
        self.app.emit(QUICK_DICTATE_STATUS_EVENT, status.clone())?;
        drop(status);
        self.sync_cancel_key();
        // Auto-hide the error chip too — longer than a success, so the reason
        // can be read.
        self.schedule_idle_reset_at(revision, generation, transition, ERROR_CHIP_HOLD);
        Ok(())
    }

    fn update_status(
        &self,
        mut apply: impl FnMut(&mut QuickDictationStatusResponse),
    ) -> Result<()> {
        let next_status = {
            let mut status = self
                .status
                .lock()
                .map_err(|_| anyhow!("quick dictation status unavailable"))?;
            let previous_state = status.state;
            apply(&mut status);
            let changed = status.state != previous_state;
            if changed {
                // Stamp every transition so the watchdog can tell how long the
                // controller has been parked in Listening/Processing.
                self.state_since_ms.store(chrono::Utc::now().timestamp_millis(), Ordering::SeqCst);
            }
            (status.clone(), changed)
        };
        let (next_status, changed) = next_status;
        self.app.emit(QUICK_DICTATE_STATUS_EVENT, next_status)?;
        if changed {
            self.sync_cancel_key();
        }
        Ok(())
    }

    fn duck_system_volume(&self) {
        self.volume.duck();
    }

    fn restore_system_volume(&self) {
        self.volume.restore();
    }

    /// Stop capture and insertion without re-registering shortcuts.
    pub fn prepare_shutdown(&self) {
        self.translation.cancel();
        if let Some(live) = self.live.lock().ok().and_then(|mut live| live.take()) {
            live.handle.cancel();
        }
        self.live_pair.shutdown();
        self.translation.processing_queue().evict_idle();
        self.poller_generation.fetch_add(1, Ordering::SeqCst);
        let _ = self.suspend_shortcut_registration();
        let _ = self.recording_controller.cancel();
        if let Some(player) = self.sound_player.as_ref().as_ref() {
            player.finish_capture(false, true);
        }
        self.restore_system_volume();
        // Quitting must not leave the Mac ducked.
        self.volume.flush(Duration::from_secs(2));
        let _ = self.update_status(|status| status.state = QuickDictationState::Idle);
        let _ = self
            .desktop_shell
            .set_overlay_payload(DictationOverlayPayload::default());
    }

    /// Force the controller back to a clean Idle state, abandoning any wedged
    /// recording worker and tearing down overlay/volume side effects. Used by
    /// both the manual reset command and the watchdog.
    pub fn force_reset(&self) -> Result<QuickDictationStatusResponse> {
        self.translation.cancel();
        if let Some(live) = self.live.lock().ok().and_then(|mut live| live.take()) {
            live.handle.cancel();
        }
        self.translation.processing_queue().evict_idle();
        if crate::shutdown::is_shutting_down() {
            return Ok(self.status());
        }
        // Supersede any running poller and drop a possibly-wedged worker.
        self.poller_generation.fetch_add(1, Ordering::SeqCst);
        let _ = self.recording_controller.cancel();
        self.recording_controller.recover();
        if let Some(player) = self.sound_player.as_ref().as_ref() {
            player.finish_capture(false, true);
        }
        self.restore_system_volume();
        let _ = self
            .desktop_shell
            .set_overlay_payload(DictationOverlayPayload::default());
        self.update_status(|status| {
            status.state = QuickDictationState::Idle;
        })?;
        // Re-arm the shortcut in case registration was affected.
        let _ = self.sync_shortcut_registration();
        Ok(self.status())
    }

    /// Registers Escape while a shortcut dictation is listening or
    /// transcribing, and releases it afterwards so other apps keep their Esc.
    fn sync_cancel_key(&self) {
        let controller = self.clone();
        // Off the caller's thread: shortcut registration hops to the main
        // thread, and this can be reached from a shortcut handler.
        thread::spawn(move || {
            let Ok(_serial) = controller.cancel_key.lock() else {
                return;
            };
            let suspended = controller.is_suspended.lock().map(|value| *value).unwrap_or(true);
            let active = !suspended
                && matches!(
                    controller.status().state,
                    QuickDictationState::Listening | QuickDictationState::Processing
                );
            let shortcuts = controller.app.global_shortcut();
            let registered = shortcuts.is_registered(CANCEL_SHORTCUT);
            if active && !registered {
                let handler = controller.clone();
                if let Err(error) = shortcuts.on_shortcut(CANCEL_SHORTCUT, move |_app, _shortcut, event| {
                    if event.state() == ShortcutState::Pressed {
                        let handler = handler.clone();
                        thread::spawn(move || {
                            if let Err(error) = handler.cancel_active() {
                                eprintln!("[dictation] cancel failed: {error:#}");
                            }
                        });
                    }
                }) {
                    eprintln!("[dictation] Escape cancel unavailable: {error}");
                }
            } else if !active && registered {
                let _ = shortcuts.unregister(CANCEL_SHORTCUT);
            }
        });
    }

    /// Cancels a listening or transcribing shortcut dictation. Nothing is
    /// pasted, and the overlay confirms it.
    pub fn cancel_active(&self) -> Result<()> {
        let state = self.status().state;
        if !matches!(
            state,
            QuickDictationState::Listening | QuickDictationState::Processing
        ) {
            return Ok(());
        }
        // A stray Esc must not throw away a long dictation: past 10 s it
        // takes a second Esc within 1.5 s.
        let now = std::time::Instant::now();
        let recording_for = self
            .listening_since
            .lock()
            .ok()
            .and_then(|since| since.map(|since| now.saturating_duration_since(since)));
        {
            let mut first = self
                .first_esc
                .lock()
                .map_err(|_| anyhow!("Dictation state unavailable"))?;
            let previous_ago = first.map(|at| now.saturating_duration_since(at));
            if !esc_discards(recording_for, previous_ago) {
                *first = Some(now);
                drop(first);
                self.hint_second_esc(state);
                return Ok(());
            }
            *first = None;
        }
        if let Ok(mut queued) = self.queued_press.lock() {
            *queued = None;
        }
        self.translation.cancel();
        if let Some(live) = self.live.lock().ok().and_then(|mut live| live.take()) {
            live.handle.cancel();
        }
        if let Some(early) = self.early.lock().ok().and_then(|mut early| early.take()) {
            early.cancel();
        }
        // Supersede the poller and any finishing worker for this session.
        self.poller_generation.fetch_add(1, Ordering::SeqCst);
        let _ = self.recording_controller.cancel();
        if let Some(player) = self.sound_player.as_ref().as_ref() {
            player.finish_capture(false, true);
        }
        self.restore_system_volume();
        self.update_status(|status| {
            status.state = QuickDictationState::Idle;
            status.last_error_message = None;
        })?;
        self.desktop_shell
            .flash(OverlayPhase::Notice, "Canceled · nothing pasted", NOTICE_CHIP_HOLD)
    }

    /// Explains a shortcut press that could not start a dictation, unless the
    /// failure already showed its own error chip.
    /// Shows "Press Esc again to discard" for the double-Esc window.
    fn hint_second_esc(&self, state: QuickDictationState) {
        let Ok(session) = self.translation.current() else { return };
        const HINT: &str = "Press Esc again to discard";
        if state == QuickDictationState::Listening {
            let _ = self.desktop_shell.set_listening_notice(&session.id, HINT);
            let shell = self.desktop_shell.clone();
            let first_esc = self.first_esc.clone();
            thread::spawn(move || {
                thread::sleep(DOUBLE_ESC_WINDOW);
                // Gone unless a newer first Esc started another window.
                let expired = first_esc.lock().ok().is_some_and(|first| {
                    first.is_none_or(|at| at.elapsed() >= DOUBLE_ESC_WINDOW)
                });
                if expired {
                    let _ = shell.clear_listening_notice(&session.id);
                }
            });
        } else {
            let _ = self
                .desktop_shell
                .processing_for_session(&session.id, HINT, false);
        }
    }

    fn explain_rejected_press(&self, error: &anyhow::Error) {
        let state = self.status().state;
        if state == QuickDictationState::Error {
            return;
        }
        let reason = overlay_reason(&error.to_string());
        if state == QuickDictationState::Processing {
            if let Ok(true) = self.desktop_shell.annotate_processing(reason) {
                return;
            }
        }
        let _ = self
            .desktop_shell
            .flash(OverlayPhase::Notice, reason, NOTICE_CHIP_HOLD);
    }

    /// The text "Paste last dictation" uses: this session's last dictation,
    /// otherwise the newest saved one.
    fn last_dictation_text(&self) -> Option<String> {
        self.last_output
            .lock()
            .ok()
            .and_then(|last| last.as_ref().map(|(text, _)| text.clone()))
            .filter(|text| !text.trim().is_empty())
            .or_else(|| {
                storage::recent_quick_dictations(&self.db_path, 1)
                    .ok()?
                    .into_iter()
                    .next()
                    .map(|(_, text)| text)
            })
    }

    /// Pastes the last dictation again into the app in front, for when the
    /// first paste landed nowhere.
    pub fn paste_last(&self) -> Result<()> {
        if matches!(
            self.status().state,
            QuickDictationState::Listening | QuickDictationState::Processing
        ) {
            return self.desktop_shell.flash(
                OverlayPhase::Notice,
                "Finish the current dictation first",
                NOTICE_CHIP_HOLD,
            );
        }
        let Some(text) = self.last_dictation_text() else {
            return self
                .desktop_shell
                .flash(OverlayPhase::Notice, "Nothing to paste yet", NOTICE_CHIP_HOLD);
        };
        let settings = storage::get_settings_from_db_path(&self.db_path)?;
        crate::insertion::wait_for_modifier_release(Duration::from_millis(1500));
        let target = detect_frontmost_paste_target();
        // Both callers (its shortcut and the menu bar item) run this on their
        // own thread; the paste must not run on the main thread (see
        // `perform_insertion`).
        let text = crate::text_cleanup::with_trailing_space(&text, settings.trailing_space);
        let report = crate::insertion::insert_text(
            &self.app,
            &text,
            settings.insert_behavior,
            target.as_ref(),
            || Ok(()),
        )?;
        let (phase, label) = match (report.outcome, report.warning) {
            (InsertionOutcome::Pasted, _) => (OverlayPhase::Inserted, "Pasted last dictation"),
            (InsertionOutcome::ClipboardOnly, Some(warning)) => {
                (OverlayPhase::ClipboardOnly, warning.overlay_label())
            }
            (InsertionOutcome::ClipboardOnly, None) => {
                (OverlayPhase::ClipboardOnly, "Copied last dictation")
            }
        };
        self.desktop_shell.flash(phase, label, RESULT_CHIP_HOLD)
    }

    pub fn copy_last(&self) -> Result<()> {
        match self.last_dictation_text() {
            Some(text) => self.copy_to_clipboard(&text, "Copied last dictation"),
            None => self
                .desktop_shell
                .flash(OverlayPhase::Notice, "Nothing to copy yet", NOTICE_CHIP_HOLD),
        }
    }

    /// Copies one entry of the tray's Recent dictations.
    pub fn copy_recent(&self, id: &str) -> Result<()> {
        match self.desktop_shell.tray_recent_text(id) {
            Some(text) => self.copy_to_clipboard(&text, "Copied"),
            None => Ok(()),
        }
    }

    fn copy_to_clipboard(&self, text: &str, label: &str) -> Result<()> {
        use tauri_plugin_clipboard_manager::ClipboardExt;
        self.app.clipboard().write_text(text.to_string())?;
        self.desktop_shell
            .flash(OverlayPhase::ClipboardOnly, label, RESULT_CHIP_HOLD)
    }

    /// Updates the tray's Recent dictations from saved history (or, with
    /// history off, this session's last dictation only).
    pub fn refresh_tray_recents(&self) {
        let saved = storage::get_settings_from_db_path(&self.db_path)
            .map(|settings| settings.save_history)
            .unwrap_or(false);
        let mut recents = if saved {
            storage::recent_quick_dictations(&self.db_path, 5).unwrap_or_default()
        } else {
            Vec::new()
        };
        if recents.is_empty() {
            if let Some(text) = self
                .last_output
                .lock()
                .ok()
                .and_then(|last| last.as_ref().map(|(text, _)| text.clone()))
            {
                recents.push(("last".into(), text));
            }
        }
        self.desktop_shell.set_tray_recents(recents);
    }

    /// Short notices in place of "Listening" at the start of a dictation, one
    /// after the other:
    /// - Secure Input is on, so Esc and 🌐+arrows will not reach Murmela (once
    ///   per app holding it, per launch);
    /// - the microphone is not the one used last time ("Mic · AirPods Pro"),
    ///   so a dictation into the wrong microphone is noticed at once. The first
    ///   dictation ever says nothing.
    fn announce_at_start(&self, session_id: String, device: Option<String>) {
        let db_path = self.db_path.clone();
        let shell = self.desktop_shell.clone();
        let arrows = self.language_combo.load(Ordering::SeqCst);
        std::thread::spawn(move || {
            let mut notices: Vec<(String, Duration)> = Vec::new();
            let secure = crate::session_state::secure_input();
            if let Some(secure) = &secure {
                eprintln!("[dictation] Secure Input is on: {secure:?}");
            }
            if should_tell_secure_input(secure.as_ref().map(|secure| secure.pid)) {
                if let Some(secure) = secure {
                    notices.push((secure_input_notice(secure.app.as_deref(), arrows), SECURE_INPUT_NOTICE_HOLD));
                }
            }
            if let Some(device) = device {
                let previous = storage::get_app_value(&db_path, LAST_MICROPHONE_KEY).ok().flatten();
                if previous.as_deref() != Some(device.as_str()) {
                    if let Err(error) = storage::set_app_value(&db_path, LAST_MICROPHONE_KEY, &device) {
                        eprintln!("[dictation] could not remember the microphone: {error:#}");
                    }
                }
                if microphone_changed(previous.as_deref(), &device) {
                    notices.push((microphone_notice(&device), MICROPHONE_NOTICE_HOLD));
                }
            }
            for (notice, hold) in notices {
                if shell.set_listening_notice(&session_id, &notice).is_err() {
                    return;
                }
                std::thread::sleep(hold);
                let _ = shell.clear_listening_notice_if(&session_id, &notice);
            }
        });
    }

    /// Forgets the in-memory last dictation once it is older than the
    /// Library keeps dictations.
    pub fn forget_last_dictation_older_than(&self, age: Duration) {
        let forgot = match self.last_output.lock() {
            Ok(mut last) if last.as_ref().is_some_and(|(_, at)| at.elapsed() >= age) => {
                *last = None;
                true
            }
            _ => false,
        };
        if forgot {
            self.refresh_tray_recents();
        }
    }

    /// Forgets the in-memory last dictation, e.g. after history was deleted.
    pub fn forget_last_dictation(&self) {
        if let Ok(mut last) = self.last_output.lock() {
            *last = None;
        }
        self.refresh_tray_recents();
    }

    /// Spawn the single watchdog thread that auto-recovers a dictation stuck in
    /// Listening or Processing for longer than `STUCK_THRESHOLD`. This is the
    /// last-resort safety net behind the worker-level self-healing.
    pub fn spawn_watchdog(&self) {
        const STUCK_THRESHOLD_MS: i64 = 90_000;
        const POLL_INTERVAL: Duration = Duration::from_secs(5);
        let controller = self.clone();
        thread::spawn(move || loop {
            thread::sleep(POLL_INTERVAL);
            let state = controller.status().state;
            let phase = controller.translation.snapshot().stage;
            // Live capture has sample-progress checks, a five-minute cap, and
            // separate loading/finalization deadlines in its streaming service.
            if controller
                .live
                .lock()
                .map(|live| live.is_some())
                .unwrap_or(false)
            {
                continue;
            }
            if matches!(
                phase.as_str(),
                "waiting" | "transcribing" | "loading" | "translating" | "streaming_finishing"
            ) {
                continue;
            }
            let is_active = matches!(
                state,
                QuickDictationState::Listening | QuickDictationState::Processing
            );
            if !is_active {
                continue;
            }
            // Listening ends by itself at the five-minute limit; only treat it
            // as stuck well after that, so long dictations are never discarded.
            let threshold = if state == QuickDictationState::Listening {
                DICTATION_CAPTURE_LIMIT_MS as i64 + 30_000
            } else {
                STUCK_THRESHOLD_MS
            };
            let since = controller.state_since_ms.load(Ordering::SeqCst);
            if chrono::Utc::now().timestamp_millis() - since >= threshold {
                eprintln!(
                    "[dictation] watchdog: stuck in {:?} for too long — forcing reset",
                    state
                );
                if let Err(error) = controller.force_reset() {
                    eprintln!("[dictation] watchdog reset failed: {error:?}");
                }
            }
        });
    }
}

/// A live result this long with no words is retried with a batch engine when
/// the recording holds speech; shorter presses are usually just silence.
const LIVE_EMPTY_FALLBACK_MS: i64 = 1_500;

/// Whether the saved recording has a frame loud enough to be speech
/// (`sound::speech_started` over the whole file). Unreadable files count as
/// silent.
fn recording_has_speech(path: &std::path::Path) -> bool {
    crate::audio_preprocess::decode_wav_file(path)
        .map(|audio| crate::sound::speech_started(&audio.samples, audio.sample_rate_hz, audio.channels))
        .unwrap_or(false)
}

/// The installed engine that steps in when the live pair fails: Qwen3-ASR
/// (the GPU build first), else Whisper. None when neither can run shortcut dictation.
pub fn batch_fallback_model(engine: &dyn TranscriptionEngine) -> Option<crate::asr::InstalledModel> {
    let models = engine.list_models().ok()?;
    pick_batch_fallback(&models)
}

fn pick_batch_fallback(models: &[crate::asr::InstalledModel]) -> Option<crate::asr::InstalledModel> {
    let rank = |model: &crate::asr::InstalledModel| match model.engine.as_str() {
        crate::qwen_asr::QWEN_GGUF_ENGINE => Some(0),
        "qwen3_asr_c" => Some(1),
        "whisper.cpp" => Some(2),
        _ => None,
    };
    models
        .iter()
        .filter(|model| {
            rank(model).is_some()
                && storage::selection_usable(
                    models,
                    Some(&model.id),
                    crate::model_metadata::ModelUseContext::ShortcutDictation,
                )
        })
        .min_by_key(|model| rank(model))
        .cloned()
}

/// Overlay line when a batch engine stood in for the live pair.
fn fallback_notice(model: &crate::asr::InstalledModel) -> String {
    let name = if model.engine.starts_with("qwen3_asr") { "Qwen" } else { "Whisper" };
    format!("Live engine failed · used {name}")
}

/// The batch ASR request for a shortcut dictation.
fn shortcut_asr_request(
    settings: &AppSettings,
    vocabulary_prompt: Option<&vocabulary::VocabularyPrompt>,
    file_path: String,
) -> FileTranscriptionRequest {
    FileTranscriptionRequest {
        use_context: Some(crate::model_metadata::ModelUseContext::ShortcutDictation),
        profile: settings.shortcut_dictation_model_profile,
        selected_model_id: settings.shortcut_dictation_selected_model_id.clone(),
        language_mode: settings.language_mode,
        fixed_language: settings.fixed_language.clone(),
        timestamps: false,
        prefer_gpu: settings.gpu_enabled,
        file_path,
        context_prompt: vocabulary_prompt.map(|prompt| prompt.text.clone()),
        context_terms: vocabulary_prompt
            .map(|prompt| prompt.terms.clone())
            .unwrap_or_default(),
    }
}

fn resolve_model_name(
    engine: &dyn TranscriptionEngine,
    settings: &AppSettings,
) -> Result<Option<String>> {
    let models = engine.list_models()?;
    Ok(
        if let Some(model_id) = settings.shortcut_dictation_selected_model_id.as_deref() {
            models
                .iter()
                .find(|model| model.id == model_id)
                .map(|model| model.model_name.clone())
        } else {
            models
                .iter()
                .find(|model| {
                    model.profile == settings.shortcut_dictation_model_profile && model.is_default
                })
                .or_else(|| {
                    models
                        .iter()
                        .find(|model| model.profile == settings.shortcut_dictation_model_profile)
                })
                .map(|model| model.model_name.clone())
        },
    )
}

#[cfg(test)]
mod microphone_notice_tests {
    use super::*;

    #[test]
    fn secure_input_names_the_app_and_what_stops_working() {
        assert_eq!(secure_input_notice(Some("1Password"), false), "Secure Input in 1Password · Esc won't cancel");
        assert_eq!(
            secure_input_notice(Some("Terminal"), true),
            "Secure Input in Terminal · Esc and 🌐+arrows won't work"
        );
        assert_eq!(secure_input_notice(None, false), "Secure Input is on · Esc won't cancel");
        assert_eq!(
            secure_input_notice(Some("A Very Long Password Manager Name"), false),
            "Secure Input in A Very Long Password… · Esc won't cancel"
        );
    }

    #[test]
    fn secure_input_is_told_once_each_time_it_comes_on() {
        assert!(!should_tell_secure_input(None));
        assert!(should_tell_secure_input(Some(Some(41))), "found on");
        assert!(!should_tell_secure_input(Some(Some(41))), "still on: no repeat");
        assert!(should_tell_secure_input(Some(Some(77))), "another app holds it");
        assert!(!should_tell_secure_input(None), "off again");
        assert!(should_tell_secure_input(Some(Some(77))), "on again: told again");
        assert!(should_tell_secure_input(Some(None)), "holder unknown");
        assert!(!should_tell_secure_input(Some(None)));
        let _ = should_tell_secure_input(None);
    }

    #[test]
    fn the_microphone_is_named_only_when_it_changed() {
        assert!(!microphone_changed(None, "MacBook Pro Microphone"));
        assert!(!microphone_changed(Some("AirPods Pro"), "AirPods Pro"));
        assert!(microphone_changed(Some("MacBook Pro Microphone"), "AirPods Pro"));
        assert_eq!(microphone_notice(" AirPods Pro "), "Mic · AirPods Pro");
        assert_eq!(
            microphone_notice("Scarlett 2i2 USB Audio Interface 4th Gen Input"),
            "Mic · Scarlett 2i2 USB Audio Interface…"
        );
    }
}

#[cfg(test)]
mod translation_shortcut_tests {
    use super::*;
    #[test]
    fn parsed_shortcut_conflicts_ignore_modifier_order() {
        let error = shortcut_set(&[
            (ShortcutRole::Dictation, "CmdOrCtrl+Shift+Right"),
            (ShortcutRole::CycleLanguage, "Shift+CmdOrCtrl+Right"),
        ])
        .unwrap_err();
        assert_eq!(
            error.to_string(),
            "Dictation and language switching need different shortcuts."
        );
        assert!(shortcut_set(&[
            (ShortcutRole::CycleLanguage, "Ctrl+Alt+V"),
            (ShortcutRole::PasteLast, "Alt+Ctrl+V"),
        ])
        .is_err());
        assert_eq!(
            shortcut_set(&[
                (ShortcutRole::Dictation, "CmdOrCtrl+Shift+Space"),
                (ShortcutRole::CycleLanguage, crate::translation::DEFAULT_SHORTCUT),
                (ShortcutRole::PasteLast, crate::settings::DEFAULT_PASTE_LAST_SHORTCUT),
            ])
            .unwrap()
            .len(),
            3
        );
        assert!(Shortcut::from_str(CANCEL_SHORTCUT).is_ok());
    }
    fn installed(id: &str, engine: &str) -> crate::asr::InstalledModel {
        crate::asr::InstalledModel {
            id: id.into(),
            engine: engine.into(),
            model_name: id.into(),
            variant: String::new(),
            local_path: String::new(),
            size_bytes: 0,
            is_default: false,
            profile: crate::settings::ModelProfile::Fast,
            capabilities: crate::model_metadata::capabilities_for_model(id, engine),
        }
    }

    #[test]
    fn a_failed_live_dictation_falls_back_to_qwen_then_whisper() {
        let live = installed(crate::live_pair::MODEL_ID, crate::live_pair::ENGINE);
        let whisper = installed("ggml-large-v3-turbo-q5_0-bin", "whisper.cpp");
        let qwen = installed(crate::qwen_asr::QWEN_MODEL_ID, "qwen3_asr_c");
        let pick = |models: Vec<crate::asr::InstalledModel>| pick_batch_fallback(&models).map(|m| m.engine);
        assert_eq!(pick(vec![live.clone(), whisper.clone(), qwen.clone()]).as_deref(), Some("qwen3_asr_c"));
        let gguf = installed(crate::qwen_asr::QWEN_GGUF_MODEL_ID, crate::qwen_asr::QWEN_GGUF_ENGINE);
        assert_eq!(
            pick(vec![live.clone(), whisper.clone(), qwen.clone(), gguf.clone()]).as_deref(),
            Some(crate::qwen_asr::QWEN_GGUF_ENGINE),
            "the GPU build is the fastest stand-in"
        );
        assert_eq!(fallback_notice(&gguf), "Live engine failed · used Qwen");
        assert_eq!(pick(vec![live.clone(), whisper.clone()]).as_deref(), Some("whisper.cpp"));
        assert_eq!(pick(vec![live.clone()]), None, "nothing to fall back to: manual retry");
        assert_eq!(fallback_notice(&qwen), "Live engine failed · used Qwen");
        assert_eq!(fallback_notice(&whisper), "Live engine failed · used Whisper");
    }

    #[test]
    fn an_empty_live_result_falls_back_only_when_the_recording_holds_speech() {
        let dir = std::env::temp_dir().join(format!("murmela-speech-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let write = |name: &str, level: f32| {
            let path = dir.join(name);
            let spec = hound::WavSpec {
                channels: 1,
                sample_rate: 16_000,
                bits_per_sample: 32,
                sample_format: hound::SampleFormat::Float,
            };
            let mut writer = hound::WavWriter::create(&path, spec).unwrap();
            for i in 0..32_000 {
                let hiss = ((i * 7919) % 200) as f32 / 100_000.0 - 0.001;
                let voice = if (12_000..20_000).contains(&i) {
                    level * (i as f32 * 0.05).sin()
                } else {
                    0.0
                };
                writer.write_sample(hiss + voice).unwrap();
            }
            writer.finalize().unwrap();
            path
        };
        assert!(!recording_has_speech(&write("silent.wav", 0.0)));
        assert!(recording_has_speech(&write("spoken.wav", 0.1)));
        assert!(!recording_has_speech(&dir.join("missing.wav")));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_long_recording_needs_two_escapes_close_together() {
        let s = Duration::from_secs;
        let ms = Duration::from_millis;
        assert!(esc_discards(None, None), "no recording start known");
        assert!(esc_discards(Some(s(4)), None), "short recording: one Esc");
        assert!(!esc_discards(Some(s(30)), None), "long: the first Esc only warns");
        assert!(esc_discards(Some(s(30)), Some(ms(700))), "second Esc in time");
        assert!(!esc_discards(Some(s(30)), Some(ms(2500))), "too late: warns again");
    }

    #[test]
    fn punctuation_alone_is_not_a_dictation() {
        for empty in ["", "  ", ".", "?", "…", "!!", " - ", "。"] {
            assert!(!has_words(empty), "{empty:?}");
        }
        for kept in ["5", "ok.", "Ja", "日本", "€5"] {
            assert!(has_words(kept), "{kept:?}");
        }
    }

    #[test]
    fn only_blah_blah_blah_earns_the_wink() {
        assert!(is_blah_blah("Blah blah blah."));
        assert!(is_blah_blah("bla, bla, bla, blah!"));
        assert!(!is_blah_blah("blah blah"));
        assert!(!is_blah_blah("blah blah blah and so on"));
        assert!(!is_blah_blah(""));
    }
    #[test]
    fn overlay_reasons_are_short_and_specific() {
        assert_eq!(overlay_reason("TRANSCRIPTION_EMPTY: whisper produced no segments"), "No speech heard");
        assert_eq!(
            overlay_reason("MODEL_MISSING: no whisper.cpp model is installed for profile balanced"),
            "No dictation engine · open Murmela"
        );
        assert_eq!(overlay_reason("No default microphone is available"), "Microphone isn't working");
        assert_eq!(overlay_reason("Dictation is still transcribing."), "Still on the last one…");
        assert_eq!(overlay_reason("Another recording is already active."), "Recording in the app");
        assert_eq!(overlay_reason("something odd"), "Didn't work · open Murmela");
        for message in ["TRANSCRIPTION_EMPTY", "MODEL_MISSING", "microphone", "translation", "timed out", "x"] {
            assert!(overlay_reason(message).chars().count() <= 36);
        }
    }
    #[test]
    fn holding_the_language_key_cycles_only_once() {
        let pressed = AtomicBool::new(false);
        assert!(cycle_key_transition(&pressed, ShortcutState::Pressed));
        assert!(!cycle_key_transition(&pressed, ShortcutState::Pressed));
        assert!(!cycle_key_transition(&pressed, ShortcutState::Released));
        assert!(cycle_key_transition(&pressed, ShortcutState::Pressed));
    }
}
