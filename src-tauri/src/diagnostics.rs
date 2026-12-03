//! Diagnostics the user may attach to "Send feedback": what a bug report
//! needs without back-and-forth (plan item 9). Collected only when the user
//! ticks "Include diagnostics", shown in full before sending, and sent only
//! with the message. Nothing here is kept or sent otherwise.
//!
//! It holds no transcripts, recordings or Dictionary terms. Microphone names
//! can include a person's name ("Ada's AirPods"), and worker error lines may
//! quote what a native library printed, which is why the user sees all of it
//! first.
use std::process::Command;

use crate::app_state::AppState;
use crate::asr::TranscriptionEngine;
use crate::settings::{InsertBehavior, ShortcutMode};

/// Everything the report shows, gathered first so the text is testable.
#[derive(Debug, Clone, Default)]
pub struct Facts {
    pub app_version: String,
    pub macos: String,
    pub mac_model: String,
    pub chip: String,
    pub memory_gb: Option<u64>,
    pub dictation_engine: Option<String>,
    pub record_engine: Option<String>,
    pub file_engine: Option<String>,
    pub installed_engines: Vec<String>,
    pub final_pass: String,
    pub gpu: bool,
    pub language: String,
    pub translation: String,
    pub shortcut: String,
    pub shortcut_mode: String,
    pub shortcut_registered: bool,
    pub insert: String,
    pub microphones: Vec<(String, bool)>,
    pub preferred_microphone: Option<String>,
    pub last_microphone: Option<String>,
    pub microphone_permission: String,
    pub control_permission: (String, bool),
    pub secure_input: Option<String>,
    pub launch_at_login: bool,
    pub worker_failures: Vec<crate::managed_process::WorkerFailure>,
}

pub fn collect(state: &AppState, app_version: &str) -> Facts {
    let mut facts = Facts {
        app_version: app_version.to_string(),
        macos: command("sw_vers", &["-productVersion"])
            .map(|version| match command("sw_vers", &["-buildVersion"]) {
                Some(build) => format!("{version} ({build})"),
                None => version,
            })
            .unwrap_or_else(|| "unknown".into()),
        mac_model: command("sysctl", &["-n", "hw.model"]).unwrap_or_else(|| "unknown".into()),
        chip: command("sysctl", &["-n", "machdep.cpu.brand_string"]).unwrap_or_else(|| "unknown".into()),
        memory_gb: crate::memory_pressure::installed_bytes().map(|bytes| bytes / 1_073_741_824),
        microphones: crate::audio_capture::list_input_devices()
            .unwrap_or_default()
            .into_iter()
            .map(|device| (device.name, device.is_default))
            .collect(),
        last_microphone: crate::storage::get_app_value(&state.db_path, "last_input_device").ok().flatten(),
        microphone_permission: format!("{:?}", crate::permissions::microphone_permission()),
        control_permission: (
            crate::permissions::control_permission_name().to_string(),
            crate::insertion::accessibility_trusted(),
        ),
        secure_input: crate::session_state::secure_input()
            .map(|secure| secure.app.unwrap_or_else(|| "an unknown app".into())),
        shortcut_registered: state.dictation_controller.status().is_registered,
        worker_failures: crate::managed_process::recent_failures(),
        ..Facts::default()
    };
    let Ok(settings) = crate::storage::get_settings(state) else {
        facts.final_pass = "settings unreadable".into();
        return facts;
    };
    let models = state.engine.list_models().unwrap_or_default();
    let name_of = |id: Option<&str>| {
        id.map(|id| {
            models
                .iter()
                .find(|model| model.id == id)
                .map(|model| format!("{} ({id})", model.model_name))
                .unwrap_or_else(|| format!("{id} (not installed)"))
        })
    };
    let cohere = crate::model_downloads::installed_cohere_path(&state.models_dir).is_some();
    facts.dictation_engine = name_of(settings.shortcut_dictation_selected_model_id.as_deref());
    facts.record_engine = name_of(settings.quick_dictate_selected_model_id.as_deref());
    facts.file_engine = name_of(settings.file_transcribe_selected_model_id.as_deref());
    facts.installed_engines = models.iter().map(|model| model.id.clone()).collect();
    facts.final_pass = match (cohere, settings.live_pair_final_pass) {
        (false, _) => "Cohere not installed".into(),
        (true, true) => "Cohere installed, on".into(),
        (true, false) => "Cohere installed, off".into(),
    };
    facts.gpu = settings.gpu_enabled;
    facts.language = match settings.fixed_language.as_deref() {
        Some(code) if matches!(settings.language_mode, crate::settings::LanguageMode::Fixed) => format!("fixed: {code}"),
        _ => "automatic".into(),
    };
    facts.translation = if settings.translation_enabled {
        format!("on ({})", settings.translation_model_id)
    } else {
        "off".into()
    };
    facts.shortcut = settings.shortcut.clone();
    facts.shortcut_mode = match settings.shortcut_mode {
        ShortcutMode::PushToTalk => "hold to talk".into(),
        ShortcutMode::Toggle => "press to start and stop".into(),
    };
    facts.insert = match settings.insert_behavior {
        InsertBehavior::Paste => "paste".into(),
        InsertBehavior::ClipboardOnly => "copy only".into(),
    };
    facts.preferred_microphone = settings.preferred_input_device.clone();
    facts.launch_at_login = settings.launch_at_login_enabled;
    facts
}

/// The report, as the user sees it and as it is sent.
pub fn report(facts: &Facts) -> String {
    let yes = |on: bool| if on { "yes" } else { "no" };
    let mut lines = vec![
        "Murmela diagnostics".to_string(),
        String::new(),
        format!("Murmela {} · macOS {}", facts.app_version, facts.macos),
        format!(
            "Mac: {} · {} · {}",
            facts.mac_model,
            facts.chip,
            facts.memory_gb.map_or("memory unknown".into(), |gb| format!("{gb} GB"))
        ),
        String::new(),
        "Engines".to_string(),
        format!("  Dictation shortcut: {}", facts.dictation_engine.as_deref().unwrap_or("none")),
        format!("  Record button: {}", facts.record_engine.as_deref().unwrap_or("none")),
        format!("  Files: {}", facts.file_engine.as_deref().unwrap_or("none")),
        format!("  Installed: {}", if facts.installed_engines.is_empty() { "none".into() } else { facts.installed_engines.join(", ") }),
        format!("  Final text: {}", facts.final_pass),
        format!("  Graphics chip: {}", if facts.gpu { "on" } else { "off" }),
        format!("  Language: {}", facts.language),
        format!("  Translation: {}", facts.translation),
        String::new(),
        "Shortcut".to_string(),
        format!("  {} · {} · listening: {}", facts.shortcut, facts.shortcut_mode, yes(facts.shortcut_registered)),
        format!("  Then: {}", facts.insert),
        String::new(),
        "Microphones".to_string(),
    ];
    if facts.microphones.is_empty() {
        lines.push("  none found".into());
    }
    for (name, default) in &facts.microphones {
        lines.push(format!("  {name}{}", if *default { " (system default)" } else { "" }));
    }
    lines.push(format!(
        "  Chosen in Murmela: {}",
        facts.preferred_microphone.as_deref().unwrap_or("system default")
    ));
    lines.push(format!("  Used last: {}", facts.last_microphone.as_deref().unwrap_or("unknown")));
    lines.push(String::new());
    lines.push("Permissions".into());
    lines.push(format!("  Microphone: {}", facts.microphone_permission));
    lines.push(format!("  {}: {}", facts.control_permission.0, if facts.control_permission.1 { "allowed" } else { "not allowed" }));
    lines.push(format!(
        "  Secure Input: {}",
        facts.secure_input.as_ref().map_or("off".into(), |app| format!("on, held by {app}"))
    ));
    lines.push(format!("  Open at login: {}", yes(facts.launch_at_login)));
    lines.push(String::new());
    if facts.worker_failures.is_empty() {
        lines.push("Engine errors since Murmela started: none".into());
    } else {
        lines.push("Engine errors since Murmela started".into());
        for failure in &facts.worker_failures {
            lines.push(format!("  {} at {}:", failure.worker, failure.at));
            for line in &failure.lines {
                lines.push(format!("    {line}"));
            }
        }
    }
    lines.join("\n")
}

fn command(program: &str, args: &[&str]) -> Option<String> {
    let output = Command::new(program).args(args).output().ok()?;
    let text = String::from_utf8_lossy(&output.stdout).trim().to_string();
    (output.status.success() && !text.is_empty()).then_some(text)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_report_names_what_a_bug_report_needs_and_no_content() {
        let facts = Facts {
            app_version: "1.4.0".into(),
            macos: "27.2 (27C51)".into(),
            mac_model: "Mac15,6".into(),
            chip: "Apple M3 Pro".into(),
            memory_gb: Some(18),
            dictation_engine: Some("Live pair (live-pair)".into()),
            installed_engines: vec!["live-pair".into(), "qwen3-asr-1.7b-q6-k".into()],
            final_pass: "Cohere installed, on".into(),
            gpu: true,
            language: "automatic".into(),
            translation: "off".into(),
            shortcut: "Fn".into(),
            shortcut_mode: "hold to talk".into(),
            shortcut_registered: true,
            insert: "paste".into(),
            microphones: vec![("MacBook Pro Microphone".into(), true), ("AirPods Pro".into(), false)],
            last_microphone: Some("AirPods Pro".into()),
            microphone_permission: "Granted".into(),
            control_permission: ("Device Control and Data Access".into(), true),
            secure_input: Some("1Password".into()),
            launch_at_login: false,
            worker_failures: vec![crate::managed_process::WorkerFailure {
                worker: "transcribe-helper",
                at: "2026-12-02 14:03".into(),
                lines: vec!["GGML_ASSERT(x) failed".into()],
            }],
            ..Facts::default()
        };
        let text = report(&facts);
        for expected in [
            "Murmela 1.4.0 · macOS 27.2 (27C51)",
            "Mac: Mac15,6 · Apple M3 Pro · 18 GB",
            "Dictation shortcut: Live pair (live-pair)",
            "Record button: none",
            "Installed: live-pair, qwen3-asr-1.7b-q6-k",
            "Final text: Cohere installed, on",
            "Fn · hold to talk · listening: yes",
            "MacBook Pro Microphone (system default)",
            "Chosen in Murmela: system default",
            "Used last: AirPods Pro",
            "Device Control and Data Access: allowed",
            "Secure Input: on, held by 1Password",
            "transcribe-helper at 2026-12-02 14:03:",
            "    GGML_ASSERT(x) failed",
        ] {
            assert!(text.contains(expected), "missing {expected:?} in\n{text}");
        }
        assert!(report(&Facts::default()).contains("Engine errors since Murmela started: none"));
    }
}
