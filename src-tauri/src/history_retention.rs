//! Deletes saved dictations and Translate history after the period the user
//! chose ("Keep the Library": never delete, 1, 7, 30, 90 or 365 days). File
//! and meeting transcripts are included only when the user says so, because
//! they are documents someone made on purpose.
//!
//! Deleted rows are overwritten (`secure_delete`) and the WAL is emptied, as
//! for a manual delete. A meeting's audio goes with the existing sweep for
//! recordings no transcript uses; files the user transcribed are never
//! touched, since the Library only points at them.
use std::path::{Path, PathBuf};
use std::time::Duration;

use anyhow::Result;
use chrono::{DateTime, Utc};

use crate::settings::AppSettings;

/// How often the sweep runs while Murmela is open.
const SWEEP_EVERY: Duration = Duration::from_secs(60 * 60);

#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct Purged {
    pub dictations: usize,
    pub documents: usize,
    pub translations: usize,
}

impl Purged {
    pub fn any(&self) -> bool {
        self.dictations + self.documents + self.translations > 0
    }
}

/// Deletes what is older than the retention period at `now`.
pub fn purge(db_path: &Path, settings: &AppSettings, now: DateTime<Utc>) -> Result<Purged> {
    if settings.history_retention_days <= 0 {
        return Ok(Purged::default());
    }
    let cutoff = (now - chrono::Duration::days(settings.history_retention_days)).to_rfc3339();
    let expired = if settings.history_retention_all {
        "julianday(created_at) < julianday(?1)"
    } else {
        "source_type = 'quick_dictate' AND julianday(created_at) < julianday(?1)"
    };
    let connection = crate::storage::open_connection_by_path(db_path)?;
    crate::text_translation::ensure_schema(&connection)?;
    let transaction = connection.unchecked_transaction()?;
    let mut purged = Purged::default();
    {
        let mut counts = transaction.prepare(&format!(
            "SELECT source_type, count(*) FROM transcripts WHERE {expired} GROUP BY source_type"
        ))?;
        let rows = counts.query_map([&cutoff], |row| Ok((row.get::<_, String>(0)?, row.get::<_, i64>(1)?)))?;
        for row in rows {
            let (kind, count) = row?;
            if kind == "quick_dictate" {
                purged.dictations += count as usize;
            } else {
                purged.documents += count as usize;
            }
        }
    }
    if purged.dictations + purged.documents > 0 {
        // Children first: older databases may lack the cascading keys.
        for table in [
            "transcript_segments",
            "transcript_speakers",
            "diarization_turns",
            "source_files",
            "transcript_translations",
        ] {
            transaction.execute(
                &format!("DELETE FROM {table} WHERE transcript_id IN (SELECT id FROM transcripts WHERE {expired})"),
                [&cutoff],
            )?;
        }
        transaction.execute(&format!("DELETE FROM transcripts WHERE {expired}"), [&cutoff])?;
    }
    purged.translations = transaction.execute(
        "DELETE FROM text_translations WHERE julianday(created_at) < julianday(?1)",
        [&cutoff],
    )?;
    transaction.commit()?;
    if purged.any() {
        crate::storage::clear_deleted_from_log(&connection);
    }
    Ok(purged)
}

/// Runs the purge now and tidies what depends on it: the menu-bar recents,
/// the last dictation kept in memory for "Paste last", meeting audio.
pub fn purge_now(
    db_path: &Path,
    meetings_dir: &Path,
    dictation: &crate::dictation::QuickDictationController,
) -> Result<Purged> {
    let settings = crate::storage::get_settings_from_db_path(db_path)?;
    let purged = purge(db_path, &settings, Utc::now())?;
    if settings.history_retention_days > 0 {
        let age = Duration::from_secs(settings.history_retention_days as u64 * 24 * 60 * 60);
        dictation.forget_last_dictation_older_than(age);
    }
    if purged.any() {
        eprintln!(
            "[history] deleted after {} days: {} dictations, {} file or meeting transcripts, {} translations",
            settings.history_retention_days, purged.dictations, purged.documents, purged.translations
        );
        dictation.refresh_tray_recents();
    }
    if purged.documents > 0 {
        crate::meeting::remove_unused_recordings(meetings_dir, db_path)?;
    }
    Ok(purged)
}

/// Purges at launch and then every hour.
pub fn spawn_sweeper(db_path: PathBuf, meetings_dir: PathBuf, dictation: crate::dictation::QuickDictationController) {
    let _ = std::thread::Builder::new()
        .name("history-retention".into())
        .spawn(move || loop {
            if let Err(error) = purge_now(&db_path, &meetings_dir, &dictation) {
                eprintln!("[history] retention sweep failed: {error:#}");
            }
            std::thread::sleep(SWEEP_EVERY);
        });
}

#[cfg(test)]
mod tests {
    use super::*;
    use rusqlite::params;

    fn database() -> (PathBuf, AppSettings) {
        let path = std::env::temp_dir().join(format!("murmela-retention-{}.sqlite", uuid::Uuid::new_v4()));
        crate::storage::initialize_database(&path).unwrap();
        let settings = crate::storage::get_settings_from_db_path(&path).unwrap();
        (path, settings)
    }

    fn add(path: &Path, id: &str, kind: &str, created: DateTime<Utc>) {
        let connection = crate::storage::open_connection_by_path(path).unwrap();
        connection
            .execute(
                "INSERT INTO transcripts (id, created_at, source_type, title, full_text, plain_text, timestamped_text, status)
                 VALUES (?1, ?2, ?3, 'T', 'secret text', 'secret text', '', 'completed')",
                params![id, created.to_rfc3339(), kind],
            )
            .unwrap();
        connection
            .execute(
                "INSERT INTO transcript_segments (id, transcript_id, start_ms, end_ms, text, segment_order)
                 VALUES (?1, ?2, 0, 1000, 'secret text', 0)",
                params![format!("{id}-s"), id],
            )
            .unwrap();
        if kind != "quick_dictate" {
            connection
                .execute(
                    "INSERT INTO source_files (id, transcript_id, original_name, mime_type, local_path, size_bytes, sha256)
                     VALUES (?1, ?2, 'a.m4a', 'audio/mp4', '/Users/x/a.m4a', 1, '')",
                    params![format!("{id}-f"), id],
                )
                .unwrap();
        }
    }

    fn ids(path: &Path) -> Vec<String> {
        let connection = crate::storage::open_connection_by_path(path).unwrap();
        let mut statement = connection.prepare("SELECT id FROM transcripts ORDER BY id").unwrap();
        let rows = statement.query_map([], |row| row.get::<_, String>(0)).unwrap();
        rows.map(Result::unwrap).collect()
    }

    fn count(path: &Path, table: &str) -> i64 {
        let connection = crate::storage::open_connection_by_path(path).unwrap();
        connection.query_row(&format!("SELECT count(*) FROM {table}"), [], |row| row.get(0)).unwrap()
    }

    #[test]
    fn nothing_is_deleted_by_default() {
        let (path, settings) = database();
        assert_eq!(settings.history_retention_days, 0);
        assert!(!settings.history_retention_all);
        let now = Utc::now();
        add(&path, "old", "quick_dictate", now - chrono::Duration::days(4000));
        assert_eq!(purge(&path, &settings, now).unwrap(), Purged::default());
        assert_eq!(ids(&path), ["old"]);
        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn old_dictations_go_and_documents_stay_unless_included() {
        let (path, mut settings) = database();
        let now = Utc::now();
        add(&path, "a-old-dictation", "quick_dictate", now - chrono::Duration::days(8));
        add(&path, "b-new-dictation", "quick_dictate", now - chrono::Duration::days(6));
        add(&path, "c-old-file", "file_upload", now - chrono::Duration::days(40));
        add(&path, "d-old-meeting", "meeting", now - chrono::Duration::days(40));
        settings.history_retention_days = 7;

        let purged = purge(&path, &settings, now).unwrap();
        assert_eq!(purged, Purged { dictations: 1, documents: 0, translations: 0 });
        assert_eq!(ids(&path), ["b-new-dictation", "c-old-file", "d-old-meeting"]);
        assert_eq!(count(&path, "transcript_segments"), 3);

        settings.history_retention_all = true;
        let purged = purge(&path, &settings, now).unwrap();
        assert_eq!(purged, Purged { dictations: 0, documents: 2, translations: 0 });
        assert_eq!(ids(&path), ["b-new-dictation"]);
        assert_eq!(count(&path, "transcript_segments"), 1);
        assert_eq!(count(&path, "source_files"), 0);
        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn old_translations_go_too() {
        let (path, mut settings) = database();
        let now = Utc::now();
        let connection = crate::storage::open_connection_by_path(&path).unwrap();
        crate::text_translation::ensure_schema(&connection).unwrap();
        for (id, days) in [("old", 31), ("new", 1)] {
            let at = (now - chrono::Duration::days(days)).to_rfc3339();
            connection
                .execute(
                    "INSERT INTO text_translations (id, created_at, updated_at, title, source_kind, source_text, output_text, segments_json, target_language, tone, model_id, prompt_version)
                     VALUES (?1, ?2, ?2, 'T', 'text', 'a', 'b', '[]', 'en', 'neutral', 'm', 1)",
                    params![id, at],
                )
                .unwrap();
        }
        settings.history_retention_days = 30;
        assert_eq!(purge(&path, &settings, now).unwrap().translations, 1);
        assert_eq!(count(&path, "text_translations"), 1);
        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn the_setting_accepts_only_the_offered_periods() {
        let (path, _) = database();
        let patch = |days| crate::settings::SettingsPatch {
            history_retention_days: Some(days),
            ..Default::default()
        };
        assert_eq!(crate::storage::update_settings_for_db_path(&path, patch(30)).unwrap().history_retention_days, 30);
        assert!(crate::storage::update_settings_for_db_path(&path, patch(12)).is_err());
        assert!(crate::storage::update_settings_for_db_path(&path, patch(-1)).is_err());
        let _ = std::fs::remove_file(&path);
    }
}
