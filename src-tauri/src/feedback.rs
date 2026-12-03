//! "Send feedback": the one message a user can choose to send to the developer.
//!
//! The message goes to `murmela.com/api/feedback` (website/site/netlify/functions/feedback.mjs), which emails it to
//! hello@murmela.com. It is sent only when the user presses Send, through [`network_activity::Connection`], so it
//! appears in Settings → Network activity. Besides what the user typed, the request carries Murmela's version and
//! plan (Free, Pro or Lifetime), as the window says. Nothing is sent in the background.
//!
//! Sending feedback once makes the user a Murmela Insider: they may turn on early-access updates (see updates.rs).
//! This module also decides when to ask once for feedback, after Murmela has been in real use for a while.

use std::path::Path;
use std::time::Duration;

use anyhow::{anyhow, Result};
use chrono::{DateTime, Utc};
use rusqlite::{params, Connection as Database, OptionalExtension};
use serde::{Deserialize, Serialize};

use crate::network_activity::{self, Destination, Outcome};
use crate::storage::open_connection_by_path;

pub const FEEDBACK_URL: &str = "https://murmela.com/api/feedback";
const MAX_MESSAGE: usize = 5000;
/// Ask once after this many dictations…
const PROMPT_AFTER_DICTATIONS: i64 = 20;
/// …or after this many days with at least a few dictations.
const PROMPT_AFTER_DAYS: i64 = 7;
const PROMPT_MIN_DICTATIONS: i64 = 3;

#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct FeedbackDraft {
    pub message: String,
    /// Where a reply can go. Optional.
    pub email: Option<String>,
    /// The first name to thank in Settings → About, when the user agreed.
    pub credit_name: Option<String>,
    /// The diagnostics report, when the user ticked "Include diagnostics"
    /// and saw it (see diagnostics.rs).
    #[serde(default)]
    pub diagnostics: Option<String>,
}

/// Diagnostics are a page of text; anything longer is cut.
const MAX_DIAGNOSTICS: usize = 20_000;

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct FeedbackStatus {
    /// How many messages this Mac has sent.
    pub sent_count: i64,
    /// Show the one-time "What would make Murmela better?" card now.
    pub prompt_due: bool,
    /// Sent feedback at least once, so early-access updates may be turned on.
    pub insider: bool,
    /// Early-access (Insider) updates are on.
    pub insider_updates: bool,
}

pub fn ensure_schema(connection: &Database) -> Result<()> {
    connection.execute_batch(
        "CREATE TABLE IF NOT EXISTS feedback_state (
            id INTEGER PRIMARY KEY CHECK (id = 1),
            first_seen_at TEXT NOT NULL,
            sent_count INTEGER NOT NULL DEFAULT 0,
            last_sent_at TEXT,
            prompt_dismissed_at TEXT,
            insider_updates INTEGER NOT NULL DEFAULT 0
        );",
    )?;
    connection.execute(
        "INSERT OR IGNORE INTO feedback_state (id, first_seen_at) VALUES (1, ?1)",
        params![Utc::now().to_rfc3339()],
    )?;
    Ok(())
}

struct State {
    first_seen_at: String,
    sent_count: i64,
    prompt_dismissed: bool,
    insider_updates: bool,
}

fn load(connection: &Database) -> Result<State> {
    ensure_schema(connection)?;
    Ok(connection.query_row(
        "SELECT first_seen_at, sent_count, prompt_dismissed_at, insider_updates FROM feedback_state WHERE id = 1",
        [],
        |row| {
            Ok(State {
                first_seen_at: row.get(0)?,
                sent_count: row.get(1)?,
                prompt_dismissed: row.get::<_, Option<String>>(2)?.is_some(),
                insider_updates: row.get::<_, i64>(3)? != 0,
            })
        },
    )?)
}

fn total_dictations(connection: &Database) -> Result<i64> {
    let total: Option<i64> = connection
        .query_row("SELECT SUM(dictations) FROM dictation_stats", [], |row| row.get(0))
        .optional()?
        .flatten();
    Ok(total.unwrap_or(0))
}

fn prompt_due(state: &State, dictations: i64, now: DateTime<Utc>) -> bool {
    if state.sent_count > 0 || state.prompt_dismissed {
        return false;
    }
    let days = DateTime::parse_from_rfc3339(&state.first_seen_at)
        .map(|first| (now - first.with_timezone(&Utc)).num_days())
        .unwrap_or(0);
    dictations >= PROMPT_AFTER_DICTATIONS
        || (days >= PROMPT_AFTER_DAYS && dictations >= PROMPT_MIN_DICTATIONS)
}

pub fn status(db_path: &Path) -> Result<FeedbackStatus> {
    let connection = open_connection_by_path(db_path)?;
    let state = load(&connection)?;
    let dictations = total_dictations(&connection)?;
    Ok(FeedbackStatus {
        sent_count: state.sent_count,
        prompt_due: prompt_due(&state, dictations, Utc::now()),
        insider: state.sent_count > 0,
        insider_updates: state.sent_count > 0 && state.insider_updates,
    })
}

/// Early-access updates are on (and allowed).
pub fn insider_updates(db_path: &Path) -> bool {
    status(db_path).is_ok_and(|status| status.insider_updates)
}

/// "Not now" on the one-time card: it isn't shown again. The Send feedback buttons stay.
pub fn dismiss_prompt(db_path: &Path) -> Result<FeedbackStatus> {
    let connection = open_connection_by_path(db_path)?;
    load(&connection)?;
    connection.execute(
        "UPDATE feedback_state SET prompt_dismissed_at = COALESCE(prompt_dismissed_at, ?1) WHERE id = 1",
        params![Utc::now().to_rfc3339()],
    )?;
    status(db_path)
}

pub fn set_insider_updates(db_path: &Path, enabled: bool) -> Result<FeedbackStatus> {
    let connection = open_connection_by_path(db_path)?;
    let state = load(&connection)?;
    if enabled && state.sent_count == 0 {
        return Err(anyhow!("Send feedback once to get early access."));
    }
    connection.execute(
        "UPDATE feedback_state SET insider_updates = ?1 WHERE id = 1",
        params![enabled as i64],
    )?;
    status(db_path)
}

/// What goes over the wire: the user's words plus version and plan, and the
/// diagnostics only when the user chose to include them.
fn payload(draft: &FeedbackDraft, app_version: &str, plan: &str) -> Result<serde_json::Value> {
    let message = draft.message.trim();
    if message.is_empty() {
        return Err(anyhow!("Write a few words first."));
    }
    if message.chars().count() > MAX_MESSAGE {
        return Err(anyhow!("Please keep it under {MAX_MESSAGE} characters."));
    }
    let email = draft.email.as_deref().map(str::trim).filter(|email| !email.is_empty());
    if let Some(email) = email {
        let valid = email.len() <= 254
            && !email.contains(char::is_whitespace)
            && email
                .split_once('@')
                .is_some_and(|(user, domain)| !user.is_empty() && domain.contains('.') && !domain.ends_with('.'));
        if !valid {
            return Err(anyhow!("That email address looks incomplete."));
        }
    }
    let credit_name = draft
        .credit_name
        .as_deref()
        .map(|name| name.split_whitespace().collect::<Vec<_>>().join(" "))
        .filter(|name| !name.is_empty())
        .map(|name| name.chars().take(60).collect::<String>());
    let mut body = serde_json::json!({
        "message": message,
        "email": email,
        "creditName": credit_name,
        "appVersion": app_version,
        "plan": plan,
    });
    if let Some(diagnostics) = draft.diagnostics.as_deref().map(str::trim).filter(|text| !text.is_empty()) {
        body["diagnostics"] = serde_json::Value::String(diagnostics.chars().take(MAX_DIAGNOSTICS).collect());
    }
    Ok(body)
}

fn plan(db_path: &Path) -> &'static str {
    match crate::license::status(db_path).ok().and_then(|status| status.pro.then_some(status.tier).flatten()) {
        Some(crate::license::Tier::Lifetime) => "Lifetime",
        Some(crate::license::Tier::Pro) => "Pro",
        Some(crate::license::Tier::Trial) => "Trial",
        None => "Free",
    }
}

pub fn send(db_path: &Path, draft: &FeedbackDraft, app_version: &str) -> Result<FeedbackStatus> {
    send_to(db_path, draft, app_version, FEEDBACK_URL)
}

fn send_to(db_path: &Path, draft: &FeedbackDraft, app_version: &str, url: &str) -> Result<FeedbackStatus> {
    let body = payload(draft, app_version, plan(db_path))?;
    let client = reqwest::blocking::Client::builder()
        .timeout(Duration::from_secs(20))
        .user_agent("Murmela")
        // A redirect would turn the POST into a GET elsewhere; the endpoint never redirects.
        .redirect(reqwest::redirect::Policy::none())
        .build()?;
    let mut connection = network_activity::Connection::begin(db_path, Destination::Murmela, "Send feedback");
    let request = client
        .post(url)
        .header(reqwest::header::CONTENT_TYPE, "application/json")
        .body(serde_json::to_vec(&body)?);
    let response = connection
        .send(&client, request)
        .map_err(|_| anyhow!("Murmela couldn't reach murmela.com. Check the internet connection and try again."))?;
    let code = response.status();
    let text = response.text().unwrap_or_default();
    connection.add_bytes(text.len() as u64);
    if !code.is_success() {
        connection.finish(Outcome::Failed);
        let reason = serde_json::from_str::<serde_json::Value>(&text)
            .ok()
            .and_then(|value| value.get("error").and_then(|error| error.as_str()).map(str::to_string))
            .unwrap_or_else(|| "The feedback couldn't be sent. Please try again, or write to hello@murmela.com.".into());
        return Err(anyhow!(reason));
    }
    connection.finish(Outcome::Completed);
    let database = open_connection_by_path(db_path)?;
    load(&database)?;
    database.execute(
        "UPDATE feedback_state SET sent_count = sent_count + 1, last_sent_at = ?1 WHERE id = 1",
        params![Utc::now().to_rfc3339()],
    )?;
    status(db_path)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::{Read, Write};
    use std::path::PathBuf;

    fn temp_db() -> PathBuf {
        let path = std::env::temp_dir().join(format!("murmela-feedback-{}.sqlite", uuid::Uuid::new_v4()));
        crate::storage::initialize_database(&path).unwrap();
        path
    }

    fn draft(message: &str) -> FeedbackDraft {
        FeedbackDraft { message: message.into(), email: None, credit_name: None, diagnostics: None }
    }

    fn state(sent: i64, dismissed: bool, days_ago: i64) -> State {
        State {
            first_seen_at: (Utc::now() - chrono::Duration::days(days_ago)).to_rfc3339(),
            sent_count: sent,
            prompt_dismissed: dismissed,
            insider_updates: false,
        }
    }

    #[test]
    fn the_card_asks_once_after_real_use() {
        let now = Utc::now();
        assert!(!prompt_due(&state(0, false, 0), 5, now));
        assert!(prompt_due(&state(0, false, 0), 20, now));
        assert!(prompt_due(&state(0, false, 8), 3, now));
        assert!(!prompt_due(&state(0, false, 8), 2, now), "a week of not using it isn't real use");
        assert!(!prompt_due(&state(0, true, 30), 100, now), "Not now hides it for good");
        assert!(!prompt_due(&state(1, false, 30), 100, now), "nothing to ask after feedback was sent");
    }

    #[test]
    fn the_payload_holds_only_what_the_window_says() {
        let value = payload(
            &FeedbackDraft {
                message: "  Please add Dutch.  ".into(),
                email: Some(" ada@example.com ".into()),
                credit_name: Some("  Ada   L. ".into()),
                diagnostics: None,
            },
            "1.3.1",
            "Free",
        )
        .unwrap();
        assert_eq!(
            value,
            serde_json::json!({
                "message": "Please add Dutch.",
                "email": "ada@example.com",
                "creditName": "Ada L.",
                "appVersion": "1.3.1",
                "plan": "Free",
            })
        );
        assert!(payload(&draft("   "), "1", "Free").is_err());
        assert!(payload(&draft(&"x".repeat(MAX_MESSAGE + 1)), "1", "Free").is_err());
        let bad_email = FeedbackDraft { email: Some("ada@example".into()), ..draft("hi") };
        assert!(payload(&bad_email, "1", "Free").is_err());
        let blank_email = FeedbackDraft { email: Some("  ".into()), ..draft("hi") };
        // Diagnostics only when the user included them, and capped.
        let with = FeedbackDraft { diagnostics: Some(format!(" Murmela diagnostics\n{}", "x".repeat(MAX_DIAGNOSTICS))), ..draft("hi") };
        let sent = payload(&with, "1", "Free").unwrap()["diagnostics"].as_str().unwrap().to_string();
        assert!(sent.starts_with("Murmela diagnostics") && sent.chars().count() == MAX_DIAGNOSTICS);
        assert!(payload(&FeedbackDraft { diagnostics: Some("  ".into()), ..draft("hi") }, "1", "Free").unwrap().get("diagnostics").is_none());
        assert_eq!(payload(&blank_email, "1", "Free").unwrap()["email"], serde_json::Value::Null);
    }

    #[test]
    fn early_access_needs_feedback_first() {
        let db = temp_db();
        assert!(set_insider_updates(&db, true).is_err());
        assert!(!insider_updates(&db));
        let status = dismiss_prompt(&db).unwrap();
        assert!(!status.prompt_due && !status.insider);
    }

    fn serve_once(response: &'static str) -> (String, std::thread::JoinHandle<String>) {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("http://{}/api/feedback", listener.local_addr().unwrap());
        let server = std::thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            let mut request = vec![0_u8; 8192];
            let read = stream.read(&mut request).unwrap();
            stream.write_all(response.as_bytes()).unwrap();
            String::from_utf8_lossy(&request[..read]).to_string()
        });
        (url, server)
    }

    #[test]
    fn sending_counts_unlocks_early_access_and_is_logged() {
        let db = temp_db();
        let (url, server) =
            serve_once("HTTP/1.1 200 OK\r\nContent-Length: 11\r\nConnection: close\r\n\r\n{\"ok\":true}");
        let status = send_to(&db, &draft("Love it"), "1.3.1", &url).unwrap();
        let request = server.join().unwrap();
        assert!(request.starts_with("POST /api/feedback"));
        assert!(request.contains("\"message\":\"Love it\""));
        assert!(request.contains("\"plan\":\"Free\""));
        assert_eq!(status.sent_count, 1);
        assert!(status.insider && !status.insider_updates && !status.prompt_due);
        assert!(set_insider_updates(&db, true).unwrap().insider_updates);
        assert!(insider_updates(&db));

        let entries = network_activity::list(&db).unwrap();
        assert_eq!(entries[0].destination, Destination::Murmela);
        assert_eq!(entries[0].purpose, "Send feedback");
        assert_eq!(entries[0].outcome, Outcome::Completed);
    }

    #[test]
    fn a_refusal_shows_the_server_reason_and_unlocks_nothing() {
        let db = temp_db();
        let (url, server) = serve_once(
            "HTTP/1.1 400 Bad Request\r\nContent-Length: 30\r\nConnection: close\r\n\r\n{\"error\":\"Write a few words.\"}",
        );
        let error = send_to(&db, &draft("hi"), "1.3.1", &url).unwrap_err();
        server.join().unwrap();
        assert_eq!(error.to_string(), "Write a few words.");
        assert_eq!(status(&db).unwrap().sent_count, 0);
        assert_eq!(network_activity::list(&db).unwrap()[0].outcome, Outcome::Failed);
    }
}
