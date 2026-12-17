//! "Send feedback": the one message a user can choose to send to the developer.
//!
//! The message goes to `murmela.com/api/feedback` (website/site/netlify/functions/feedback.mjs), which emails it to
//! hello@murmela.com. It is sent only when the user presses Send, through [`network_activity::Connection`], so it
//! appears in Settings → Network activity. Besides what the user typed, the request carries Murmela's version and
//! plan (Free, Pro or Lifetime), as the window says. Nothing is sent in the background.
//!
//! Sending feedback once makes the user a Murmela Insider: they may turn on early-access updates (see updates.rs).
//! This module also decides when to ask for feedback: at most twice, only once Murmela has become part of the
//! user's day, and never again once they have sent something.

use std::path::Path;
use std::time::Duration;

use anyhow::{anyhow, Result};
use chrono::{DateTime, Utc};
use rusqlite::{params, Connection as Database};
use serde::{Deserialize, Serialize};

use crate::network_activity::{self, Destination, Outcome};
use crate::storage::open_connection_by_path;

pub const FEEDBACK_URL: &str = "https://murmela.com/api/feedback";
const MAX_MESSAGE: usize = 5000;
/// First ask: dictated on this many different days…
const FIRST_ASK_ACTIVE_DAYS: i64 = 5;
/// …and this many words in all (about 15 minutes of speaking), so it has really been used, not just tried.
const FIRST_ASK_WORDS: i64 = 2_000;
/// Second (and last) ask, only after "Not now" on the first: this long after that…
const SECOND_ASK_AFTER_DAYS: i64 = 30;
/// …with dictation on this many different days since, so it is still in daily use.
const SECOND_ASK_ACTIVE_DAYS: i64 = 8;
/// Never more than this many asks; sending feedback in any way ends them for good.
const MAX_ASKS: i64 = 2;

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
    /// Show the "How could Murmela be even more useful?" card now.
    pub prompt_due: bool,
    /// Which ask the card is (1 or 2), 0 when it isn't due.
    pub prompt_round: i64,
    /// Words dictated so far and on how many days, for the card's wording.
    pub dictated_words: i64,
    pub active_days: i64,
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
    let has_dismiss_count = connection
        .prepare("SELECT 1 FROM pragma_table_info('feedback_state') WHERE name = 'prompt_dismiss_count'")?
        .exists([])?;
    if !has_dismiss_count {
        // Before 1.5 there was one ask; whoever said "Not now" to it has used up the first of two.
        connection.execute_batch(
            "ALTER TABLE feedback_state ADD COLUMN prompt_dismiss_count INTEGER NOT NULL DEFAULT 0;
             UPDATE feedback_state SET prompt_dismiss_count = 1 WHERE prompt_dismissed_at IS NOT NULL;",
        )?;
    }
    Ok(())
}

struct State {
    sent_count: i64,
    /// How many times the user said "Not now".
    dismiss_count: i64,
    /// When they last said it.
    last_dismissed_at: Option<DateTime<Utc>>,
    insider_updates: bool,
}

fn load(connection: &Database) -> Result<State> {
    ensure_schema(connection)?;
    Ok(connection.query_row(
        "SELECT sent_count, prompt_dismiss_count, prompt_dismissed_at, insider_updates FROM feedback_state WHERE id = 1",
        [],
        |row| {
            Ok(State {
                sent_count: row.get(0)?,
                dismiss_count: row.get(1)?,
                last_dismissed_at: row
                    .get::<_, Option<String>>(2)?
                    .and_then(|at| DateTime::parse_from_rfc3339(&at).ok())
                    .map(|at| at.with_timezone(&Utc)),
                insider_updates: row.get::<_, i64>(3)? != 0,
            })
        },
    )?)
}

/// How much Murmela has been used, from the Murmelmeter's daily totals (aggregates only, never text).
#[derive(Debug, Clone, Copy, Default)]
struct Usage {
    words: i64,
    active_days: i64,
    /// Days with dictation after the last "Not now".
    active_days_since_dismissal: i64,
}

fn usage(connection: &Database, last_dismissed_at: Option<DateTime<Utc>>) -> Result<Usage> {
    let (words, active_days): (Option<i64>, i64) = connection.query_row(
        "SELECT SUM(words), COUNT(*) FROM dictation_stats WHERE dictations > 0",
        [],
        |row| Ok((row.get(0)?, row.get(1)?)),
    )?;
    let active_days_since_dismissal = match last_dismissed_at {
        // Days are stored as local dates; count only the ones after the day of the "Not now".
        Some(at) => connection.query_row(
            "SELECT COUNT(*) FROM dictation_stats WHERE dictations > 0 AND day > ?1",
            params![at.with_timezone(&chrono::Local).date_naive().format("%Y-%m-%d").to_string()],
            |row| row.get(0),
        )?,
        None => active_days,
    };
    Ok(Usage { words: words.unwrap_or(0), active_days, active_days_since_dismissal })
}

/// Which ask is due now: 1, 2, or 0 for none.
fn prompt_round(state: &State, usage: Usage, now: DateTime<Utc>) -> i64 {
    if state.sent_count > 0 || state.dismiss_count >= MAX_ASKS {
        return 0;
    }
    if state.dismiss_count == 0 {
        let regular = usage.active_days >= FIRST_ASK_ACTIVE_DAYS && usage.words >= FIRST_ASK_WORDS;
        return if regular { 1 } else { 0 };
    }
    let waited = state
        .last_dismissed_at
        .is_some_and(|at| (now - at).num_days() >= SECOND_ASK_AFTER_DAYS);
    if waited && usage.active_days_since_dismissal >= SECOND_ASK_ACTIVE_DAYS { 2 } else { 0 }
}

pub fn status(db_path: &Path) -> Result<FeedbackStatus> {
    let connection = open_connection_by_path(db_path)?;
    let state = load(&connection)?;
    let usage = usage(&connection, state.last_dismissed_at)?;
    let round = prompt_round(&state, usage, Utc::now());
    Ok(FeedbackStatus {
        sent_count: state.sent_count,
        prompt_due: round > 0,
        prompt_round: round,
        dictated_words: usage.words,
        active_days: usage.active_days,
        insider: state.sent_count > 0,
        insider_updates: state.sent_count > 0 && state.insider_updates,
    })
}

/// Early-access updates are on (and allowed).
pub fn insider_updates(db_path: &Path) -> bool {
    status(db_path).is_ok_and(|status| status.insider_updates)
}

/// "Not now" on the card: it goes away. After the first, it may come back once, a month later, if Murmela is
/// still in daily use; after the second, never. The Send feedback buttons stay.
pub fn dismiss_prompt(db_path: &Path) -> Result<FeedbackStatus> {
    // Only an ask that is showing can be dismissed, so a double click doesn't use up both.
    if !status(db_path)?.prompt_due {
        return status(db_path);
    }
    let connection = open_connection_by_path(db_path)?;
    connection.execute(
        "UPDATE feedback_state SET prompt_dismiss_count = prompt_dismiss_count + 1, prompt_dismissed_at = ?1 WHERE id = 1",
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

    fn state(sent: i64, dismissed: i64, dismissed_days_ago: i64) -> State {
        State {
            sent_count: sent,
            dismiss_count: dismissed,
            last_dismissed_at: (dismissed > 0).then(|| Utc::now() - chrono::Duration::days(dismissed_days_ago)),
            insider_updates: false,
        }
    }

    fn used(words: i64, active_days: i64, since_dismissal: i64) -> Usage {
        Usage { words, active_days, active_days_since_dismissal: since_dismissal }
    }

    #[test]
    fn the_first_ask_waits_for_regular_use() {
        let now = Utc::now();
        assert_eq!(prompt_round(&state(0, 0, 0), used(1_500, 9, 9), now), 0, "a few words on many days is still trying it");
        assert_eq!(prompt_round(&state(0, 0, 0), used(6_000, 3, 3), now), 0, "a lot in two or three days isn't a habit yet");
        assert_eq!(prompt_round(&state(0, 0, 0), used(2_000, 5, 5), now), 1);
        assert_eq!(prompt_round(&state(1, 0, 0), used(9_000, 30, 30), now), 0, "nothing to ask after feedback was sent");
    }

    #[test]
    fn the_second_ask_comes_a_month_later_and_is_the_last() {
        let now = Utc::now();
        assert_eq!(prompt_round(&state(0, 1, 10), used(9_000, 20, 10), now), 0, "too soon after Not now");
        assert_eq!(prompt_round(&state(0, 1, 40), used(9_000, 20, 4), now), 0, "no longer used most days");
        assert_eq!(prompt_round(&state(0, 1, 40), used(9_000, 20, 8), now), 2);
        assert_eq!(prompt_round(&state(0, 2, 400), used(90_000, 200, 200), now), 0, "never a third time");
        assert_eq!(prompt_round(&state(1, 1, 40), used(9_000, 20, 8), now), 0, "nothing to ask after feedback was sent");
    }

    fn add_days(db: &Path, days: &[(&str, i64)]) {
        let connection = open_connection_by_path(db).unwrap();
        for (day, words) in days {
            connection
                .execute(
                    "INSERT INTO dictation_stats (day, words, dictations, duration_ms) VALUES (?1, ?2, 3, 60000)",
                    params![day, words],
                )
                .unwrap();
        }
    }

    #[test]
    fn not_now_counts_once_per_ask_and_ends_after_two() {
        let db = temp_db();
        add_days(&db, &[("2026-01-01", 500), ("2026-01-02", 500), ("2026-01-03", 500), ("2026-01-04", 500), ("2026-01-05", 500)]);
        let status = status(&db).unwrap();
        assert_eq!((status.prompt_round, status.dictated_words, status.active_days), (1, 2_500, 5));
        assert!(!dismiss_prompt(&db).unwrap().prompt_due);
        dismiss_prompt(&db).unwrap();
        let connection = open_connection_by_path(&db).unwrap();
        let count: i64 = connection
            .query_row("SELECT prompt_dismiss_count FROM feedback_state", [], |row| row.get(0))
            .unwrap();
        assert_eq!(count, 1, "a second click while nothing is showing doesn't use up the last ask");
        // A month later, after more days of use, it asks the last time.
        connection
            .execute(
                "UPDATE feedback_state SET prompt_dismissed_at = ?1",
                params![(Utc::now() - chrono::Duration::days(31)).to_rfc3339()],
            )
            .unwrap();
        let today = chrono::Local::now().date_naive();
        let later: Vec<String> =
            (0..8).map(|offset| (today - chrono::Duration::days(offset)).format("%Y-%m-%d").to_string()).collect();
        add_days(&db, &later.iter().map(|day| (day.as_str(), 100)).collect::<Vec<_>>());
        assert_eq!(super::status(&db).unwrap().prompt_round, 2);
        assert!(!dismiss_prompt(&db).unwrap().prompt_due);
        assert!(!super::status(&db).unwrap().prompt_due);
    }

    #[test]
    fn an_old_not_now_uses_up_the_first_ask() {
        let path = std::env::temp_dir().join(format!("murmela-feedback-{}.sqlite", uuid::Uuid::new_v4()));
        crate::storage::initialize_database(&path).unwrap();
        let connection = open_connection_by_path(&path).unwrap();
        connection
            .execute_batch(
                "DROP TABLE IF EXISTS feedback_state;
                 CREATE TABLE feedback_state (
                    id INTEGER PRIMARY KEY CHECK (id = 1), first_seen_at TEXT NOT NULL,
                    sent_count INTEGER NOT NULL DEFAULT 0, last_sent_at TEXT, prompt_dismissed_at TEXT,
                    insider_updates INTEGER NOT NULL DEFAULT 0);
                 INSERT INTO feedback_state (id, first_seen_at, prompt_dismissed_at)
                    VALUES (1, '2026-11-01T00:00:00Z', '2026-11-20T00:00:00Z');",
            )
            .unwrap();
        let state = load(&connection).unwrap();
        assert_eq!(state.dismiss_count, 1);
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
