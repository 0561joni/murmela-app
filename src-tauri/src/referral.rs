//! "Invite a friend" (website/marketing/referral-plan.md): the user's own invite link.
//!
//! Pressing "Get my link" in Settings → License sends the address the user typed (where rewards go) and an optional
//! first name to `murmela.com/api/referral` (website/site/netlify/functions/referral.mjs), which answers with the link
//! and emails it too. That is the only request, made only on that press, through [`network_activity::Connection`],
//! so it appears in Settings → Network activity. The link and address are then kept here so the card can show them.
//! Rewards arrive by email as license keys; adding one goes through license.rs like any other key.

use std::path::Path;
use std::time::Duration;

use anyhow::{anyhow, Result};
use chrono::Utc;
use rusqlite::{params, Connection as Database, OptionalExtension};
use serde::{Deserialize, Serialize};

use crate::network_activity::{self, Destination, Outcome};
use crate::storage::open_connection_by_path;

pub const REFERRAL_URL: &str = "https://murmela.com/api/referral";

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ReferralLink {
    pub code: String,
    pub link: String,
    /// Where rewards are sent.
    pub email: String,
}

#[derive(Debug, Deserialize)]
struct ReferralAnswer {
    code: String,
    link: String,
}

pub fn ensure_schema(connection: &Database) -> Result<()> {
    connection.execute_batch(
        "CREATE TABLE IF NOT EXISTS referral_link (
            id INTEGER PRIMARY KEY CHECK (id = 1),
            code TEXT NOT NULL,
            link TEXT NOT NULL,
            email TEXT NOT NULL,
            created_at TEXT NOT NULL
        );",
    )?;
    Ok(())
}

fn open(db_path: &Path) -> Result<Database> {
    let connection = open_connection_by_path(db_path)?;
    ensure_schema(&connection)?;
    Ok(connection)
}

/// The link this Mac asked for before, if any. No network.
pub fn saved(db_path: &Path) -> Result<Option<ReferralLink>> {
    Ok(open(db_path)?
        .query_row("SELECT code, link, email FROM referral_link WHERE id = 1", [], |row| {
            Ok(ReferralLink { code: row.get(0)?, link: row.get(1)?, email: row.get(2)? })
        })
        .optional()?)
}

fn payload(email: &str, first_name: Option<&str>) -> Result<serde_json::Value> {
    let email = email.trim().to_lowercase();
    let valid = email.len() <= 254
        && !email.contains(char::is_whitespace)
        && email
            .split_once('@')
            .is_some_and(|(user, domain)| !user.is_empty() && domain.contains('.') && !domain.ends_with('.'));
    if !valid {
        return Err(anyhow!("Enter the email address where your rewards should go."));
    }
    let first_name = first_name
        .map(|name| name.split_whitespace().collect::<Vec<_>>().join(" "))
        .filter(|name| !name.is_empty())
        .map(|name| name.chars().take(40).collect::<String>());
    Ok(serde_json::json!({ "email": email, "firstName": first_name, "source": "app" }))
}

/// Asks murmela.com for this user's invite link (the same one again for the same address).
pub fn request(db_path: &Path, email: &str, first_name: Option<&str>) -> Result<ReferralLink> {
    request_from(db_path, email, first_name, REFERRAL_URL)
}

fn request_from(db_path: &Path, email: &str, first_name: Option<&str>, url: &str) -> Result<ReferralLink> {
    let body = payload(email, first_name)?;
    let client = reqwest::blocking::Client::builder()
        .timeout(Duration::from_secs(20))
        .user_agent("Murmela")
        .redirect(reqwest::redirect::Policy::none())
        .build()?;
    let mut connection = network_activity::Connection::begin(db_path, Destination::Murmela, "Get an invite link");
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
            .unwrap_or_else(|| "The invite link couldn't be made. Please try again in a moment.".into());
        return Err(anyhow!(reason));
    }
    connection.finish(Outcome::Completed);
    let answer: ReferralAnswer = serde_json::from_str(&text)
        .map_err(|_| anyhow!("Unexpected answer from murmela.com. Please try again."))?;
    // Only ever show a link to our own site.
    if !answer.link.starts_with("https://murmela.com/r/") {
        return Err(anyhow!("Unexpected answer from murmela.com. Please try again."));
    }
    let saved = ReferralLink { code: answer.code, link: answer.link, email: body["email"].as_str().unwrap_or_default().to_string() };
    open(db_path)?.execute(
        "INSERT OR REPLACE INTO referral_link (id, code, link, email, created_at) VALUES (1, ?1, ?2, ?3, ?4)",
        params![saved.code, saved.link, saved.email, Utc::now().to_rfc3339()],
    )?;
    Ok(saved)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::{Read, Write};
    use std::path::PathBuf;

    fn temp_db() -> PathBuf {
        let path = std::env::temp_dir().join(format!("murmela-referral-{}.sqlite", uuid::Uuid::new_v4()));
        crate::storage::initialize_database(&path).unwrap();
        path
    }

    /// Answers one request with `status` and `body`, and hands back what was sent.
    fn serve_once(status: u16, body: &'static str) -> (String, std::thread::JoinHandle<String>) {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("http://{}/api/referral", listener.local_addr().unwrap());
        let handle = std::thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            let mut buffer = vec![0u8; 8192];
            let mut request = String::new();
            loop {
                let read = stream.read(&mut buffer).unwrap();
                request.push_str(&String::from_utf8_lossy(&buffer[..read]));
                if let Some(split) = request.find("\r\n\r\n") {
                    let length = request
                        .lines()
                        .find_map(|line| line.to_ascii_lowercase().strip_prefix("content-length:").map(|v| v.trim().parse::<usize>().unwrap()))
                        .unwrap_or(0);
                    if request.len() >= split + 4 + length {
                        break;
                    }
                }
                if read == 0 {
                    break;
                }
            }
            let reply = format!(
                "HTTP/1.1 {status} X\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                body.len()
            );
            stream.write_all(reply.as_bytes()).unwrap();
            request
        });
        (url, handle)
    }

    #[test]
    fn asks_once_and_keeps_the_link() {
        let db = temp_db();
        assert_eq!(saved(&db).unwrap(), None);
        let (url, server) = serve_once(200, r#"{"code":"FRIENDK7QM","link":"https://murmela.com/r/FRIENDK7QM","created":true}"#);
        let link = request_from(&db, "  Ana@Example.com ", Some("  Ana  "), &url).unwrap();
        assert_eq!(link.link, "https://murmela.com/r/FRIENDK7QM");
        assert_eq!(link.email, "ana@example.com");
        let sent = server.join().unwrap();
        assert!(sent.contains(r#""email":"ana@example.com""#) && sent.contains(r#""firstName":"Ana""#) && sent.contains(r#""source":"app""#), "{sent}");
        assert_eq!(saved(&db).unwrap(), Some(link));
    }

    #[test]
    fn server_errors_and_foreign_links_are_refused() {
        let db = temp_db();
        let (url, server) = serve_once(503, r#"{"error":"Invites aren’t open yet. Please try again soon."}"#);
        let error = request_from(&db, "ana@example.com", None, &url).unwrap_err().to_string();
        assert_eq!(error, "Invites aren’t open yet. Please try again soon.");
        server.join().unwrap();

        let (url, server) = serve_once(200, r#"{"code":"X","link":"https://evil.example/r/X"}"#);
        assert!(request_from(&db, "ana@example.com", None, &url).is_err());
        server.join().unwrap();
        assert_eq!(saved(&db).unwrap(), None);

        assert!(payload("not-an-address", None).is_err());
    }
}
