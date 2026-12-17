//! Murmela license keys, in these kinds:
//!
//! - **Pro** unlocks the Pro features with one year of updates. Pro keeps working
//!   forever in every Murmela released before that year ended. A newer release runs as
//!   Free until the key is renewed (a new Pro key) or replaced by a Lifetime key.
//! - **Lifetime** unlocks the Pro features in every release. Keys bought before Pro
//!   existed are Lifetime keys.
//! - **Trial** unlocks Pro until a day by the Mac's clock: the 3 months a friend's invite
//!   gives (website/marketing/referral-plan.md), or a month of reward on Free. Unlike Pro it
//!   is not tied to releases, so it can't be kept by never updating.
//!
//! Reward keys from the referral program aren't a tier of their own: they add a year or a
//! month to whatever this Mac has (more updates on Pro, Pro on Free, a longer trial), and
//! each one counts once per Mac. Lifetime doesn't need them; they're meant to be given away.
//!
//! Keys come in two makes. Our own ("MURMELA-…", license_key.rs) are signed on murmela.com
//! and checked here against a built-in public key: adding one sends nothing anywhere, and
//! removing one is local. Keys sold through Lemon Squeezy (until it closes on 31 March
//! 2027) are activated once against its License API, which needs no API secret; their
//! "Deactivate this Mac" frees one of the key's slots there. Both requests are logged in
//! Settings → Network activity, without the key.
//!
//! Either way the activation then lives only in the local database and is never re-checked,
//! so Pro keeps working offline and without our servers. Whether a key covers this version
//! compares two dates that need no network: the day this build was released (built in, see
//! build.rs) and the last day of the key's update year.

use std::path::{Path, PathBuf};
use std::time::Duration;

use anyhow::{anyhow, bail, Context, Result};
use chrono::{DateTime, Months, NaiveDate, Utc};
use rusqlite::{params, Connection, OptionalExtension};
use serde::{Deserialize, Serialize};
use uuid::Uuid;

use crate::license_key;
use crate::network_activity::{self, Destination, Outcome};
use crate::storage::open_connection_by_path;

/// Lemon Squeezy store that sells Murmela. Keys from any other store are refused.
const STORE_ID: u64 = 497381;
/// Products whose keys are Lifetime keys: "Murmela Pro – Founders Lifetime License".
// TODO(pricing): add the $99 Lifetime product here if it becomes a product of its own.
const LIFETIME_PRODUCT_IDS: &[u64] = &[1439649];
/// Products and variants whose keys are Pro keys with one year of updates. Pro is
/// checked first, so a Pro variant of a Lifetime product is still Pro.
/// "Murmela Pro" ($19, one year of updates).
const PRO_PRODUCT_IDS: &[u64] = &[1445554];
const PRO_VARIANT_IDS: &[u64] = &[2256677];
/// How long a Pro key unlocks new releases, counted from its purchase.
const PRO_UPDATE_MONTHS: u32 = 12;
/// "Murmela Pro trial" ($0, license length 3 months), from a friend's invite link.
// TODO(referrals): fill in the Lemon Squeezy IDs before the program opens; until then such keys are refused.
#[cfg(not(test))]
const TRIAL_PRODUCT_IDS: &[u64] = &[1505918];
#[cfg(test)]
const TRIAL_PRODUCT_IDS: &[u64] = &[900];
/// How long a trial lasts when its key carries no expiry date.
const TRIAL_MONTHS: u32 = 3;
/// "Murmela Pro reward" variants: a year, or a month, added to this Mac's Pro.
#[cfg(not(test))]
const REWARD_YEAR_VARIANT_IDS: &[u64] = &[2344967];
#[cfg(not(test))]
const REWARD_MONTH_VARIANT_IDS: &[u64] = &[2344971];
#[cfg(test)]
const REWARD_YEAR_VARIANT_IDS: &[u64] = &[9012];
#[cfg(test)]
const REWARD_MONTH_VARIANT_IDS: &[u64] = &[9011];
/// The day this build was released, YYYY-MM-DD (set by build.rs).
const RELEASE_DATE: &str = env!("MURMELA_RELEASE_DATE");

const API_BASE: &str = "https://api.lemonsqueezy.com/v1/licenses";
const SUPPORT_EMAIL: &str = "hello@murmela.com";
/// Prefix that the frontend recognises to show a "Pro feature" hint instead of an error.
pub const PRO_REQUIRED: &str = "PRO_REQUIRED";

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Tier {
    /// One year of updates.
    Pro,
    /// Updates for good.
    Lifetime,
    /// Pro until a day by the Mac's clock (`pro_until`).
    Trial,
}

/// What a key does once it's activated.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum KeyKind {
    Paid(Tier),
    Trial,
    /// Adds this many months.
    Reward(u32),
}

impl KeyKind {
    fn for_product(product_id: Option<u64>, variant_id: Option<u64>) -> Option<Self> {
        let variant = |ids: &[u64]| variant_id.is_some_and(|id| ids.contains(&id));
        if variant(REWARD_YEAR_VARIANT_IDS) {
            Some(KeyKind::Reward(12))
        } else if variant(REWARD_MONTH_VARIANT_IDS) {
            Some(KeyKind::Reward(1))
        } else if product_id.is_some_and(|id| TRIAL_PRODUCT_IDS.contains(&id)) {
            Some(KeyKind::Trial)
        } else {
            Tier::for_product(product_id, variant_id).map(KeyKind::Paid)
        }
    }
}

impl Tier {
    fn as_str(self) -> &'static str {
        match self {
            Tier::Pro => "pro",
            Tier::Lifetime => "lifetime",
            Tier::Trial => "trial",
        }
    }

    /// Rows without a tier come from before Pro existed, when every key was a Lifetime key.
    fn from_column(value: Option<&str>) -> Self {
        match value {
            Some("pro") => Tier::Pro,
            Some("trial") => Tier::Trial,
            _ => Tier::Lifetime,
        }
    }

    fn for_product(product_id: Option<u64>, variant_id: Option<u64>) -> Option<Self> {
        if variant_id.is_some_and(|id| PRO_VARIANT_IDS.contains(&id))
            || product_id.is_some_and(|id| PRO_PRODUCT_IDS.contains(&id))
        {
            Some(Tier::Pro)
        } else if product_id.is_some_and(|id| LIFETIME_PRODUCT_IDS.contains(&id)) {
            Some(Tier::Lifetime)
        } else {
            None
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct LicenseStatus {
    /// The Pro features are unlocked in this version of Murmela.
    pub pro: bool,
    /// The key on this Mac, if any. A Pro key can be here while `pro` is false: this
    /// version was released after the key's update year ended.
    pub tier: Option<Tier>,
    /// Last day whose releases a Pro key unlocks (YYYY-MM-DD). None for Lifetime and Trial.
    pub updates_until: Option<String>,
    /// Last day of a trial (YYYY-MM-DD), by the Mac's clock. None unless the tier is Trial.
    pub pro_until: Option<String>,
    /// The day this version of Murmela was released (YYYY-MM-DD).
    pub release_date: String,
    /// Last characters of the key, enough to recognise it in a receipt.
    pub key_hint: Option<String>,
    pub licensed_to: Option<String>,
    pub activated_at: Option<String>,
    /// The key was checked on this Mac (one of our own): removing it is local and frees no slot.
    pub offline: bool,
    /// Macs a practice licence covers; None for a single-user key.
    pub seats: Option<u32>,
}

impl LicenseStatus {
    fn free(release: NaiveDate) -> Self {
        Self {
            pro: false,
            tier: None,
            updates_until: None,
            pro_until: None,
            release_date: release.to_string(),
            key_hint: None,
            licensed_to: None,
            activated_at: None,
            offline: false,
            seats: None,
        }
    }
}

/// The day this build was released. A malformed date (impossible from build.rs) unlocks
/// only Lifetime keys.
fn release_date() -> NaiveDate {
    NaiveDate::parse_from_str(RELEASE_DATE, "%Y-%m-%d").unwrap_or(NaiveDate::MAX)
}

#[derive(Debug, Clone)]
struct Activation {
    license_key: String,
    instance_id: String,
    customer_name: Option<String>,
    customer_email: Option<String>,
    activated_at: String,
    tier: Tier,
    updates_until: Option<NaiveDate>,
    pro_until: Option<NaiveDate>,
    /// Macs the licence covers, from one of our own keys.
    seats: Option<u32>,
}

impl Activation {
    /// True when the key unlocks Pro in a release from `release`, on the day `today`.
    fn covers(&self, release: NaiveDate, today: NaiveDate) -> bool {
        match (self.tier, self.updates_until) {
            (Tier::Lifetime, _) | (Tier::Pro, None) => true,
            (Tier::Pro, Some(until)) => release <= until,
            (Tier::Trial, _) => self.pro_until.is_some_and(|until| today <= until),
        }
    }

    fn status(&self, release: NaiveDate, today: NaiveDate) -> LicenseStatus {
        LicenseStatus {
            pro: self.covers(release, today),
            tier: Some(self.tier),
            updates_until: match self.tier {
                Tier::Pro => self.updates_until.map(|until| until.to_string()),
                Tier::Lifetime | Tier::Trial => None,
            },
            pro_until: match self.tier {
                Tier::Trial => self.pro_until.map(|until| until.to_string()),
                Tier::Pro | Tier::Lifetime => None,
            },
            release_date: release.to_string(),
            key_hint: Some(key_hint(&self.license_key)),
            licensed_to: self
                .customer_name
                .clone()
                .filter(|name| !name.trim().is_empty())
                .or_else(|| self.customer_email.clone()),
            activated_at: Some(self.activated_at.clone()),
            offline: self.instance_id == OFFLINE_INSTANCE,
            seats: self.seats.filter(|seats| *seats > 1),
        }
    }
}

pub fn ensure_schema(connection: &Connection) -> Result<()> {
    connection.execute_batch(
        "CREATE TABLE IF NOT EXISTS license_activation (
            id INTEGER PRIMARY KEY CHECK (id = 1),
            license_key TEXT NOT NULL,
            instance_id TEXT NOT NULL,
            instance_name TEXT NOT NULL,
            customer_name TEXT,
            customer_email TEXT,
            product_id INTEGER,
            activated_at TEXT NOT NULL
        );",
    )?;
    // Added with the Pro tier. Older rows keep NULL here and stay Lifetime.
    for (column, kind) in [
        ("variant_id", "INTEGER"),
        ("tier", "TEXT"),
        ("updates_until", "TEXT"),
        ("pro_until", "TEXT"),
        ("seats", "INTEGER"),
    ] {
        let exists: bool = connection.query_row(
            "SELECT COUNT(*) > 0 FROM pragma_table_info('license_activation') WHERE name = ?1",
            [column],
            |row| row.get(0),
        )?;
        if !exists {
            connection.execute_batch(&format!(
                "ALTER TABLE license_activation ADD COLUMN {column} {kind};"
            ))?;
        }
    }
    // Trial and reward keys this Mac has used, so each counts once (kept after deactivation).
    connection.execute_batch(
        "CREATE TABLE IF NOT EXISTS license_keys_used (
            license_key TEXT PRIMARY KEY COLLATE NOCASE,
            kind TEXT NOT NULL,
            months INTEGER NOT NULL DEFAULT 0,
            used_at TEXT NOT NULL
        );",
    )?;
    Ok(())
}

fn open(db_path: &Path) -> Result<Connection> {
    let connection = open_connection_by_path(db_path)?;
    ensure_schema(&connection)?;
    Ok(connection)
}

fn load(db_path: &Path) -> Result<Option<Activation>> {
    Ok(open(db_path)?
        .query_row(
            "SELECT license_key, instance_id, customer_name, customer_email, activated_at, tier, updates_until,
                    pro_until, seats
             FROM license_activation WHERE id = 1",
            [],
            |row| {
                let tier: Option<String> = row.get(5)?;
                let updates_until: Option<String> = row.get(6)?;
                let pro_until: Option<String> = row.get(7)?;
                let parse = |day: Option<String>| {
                    day.and_then(|day| NaiveDate::parse_from_str(&day, "%Y-%m-%d").ok())
                };
                Ok(Activation {
                    license_key: row.get(0)?,
                    instance_id: row.get(1)?,
                    customer_name: row.get(2)?,
                    customer_email: row.get(3)?,
                    activated_at: row.get(4)?,
                    tier: Tier::from_column(tier.as_deref()),
                    updates_until: parse(updates_until),
                    pro_until: parse(pro_until),
                    seats: row.get::<_, Option<i64>>(8)?.and_then(|seats| u32::try_from(seats).ok()),
                })
            },
        )
        .optional()?)
}

pub fn status(db_path: &Path) -> Result<LicenseStatus> {
    status_for(db_path, release_date())
}

/// Today by the Mac's clock, for trials.
fn today() -> NaiveDate {
    chrono::Local::now().date_naive()
}

fn status_for(db_path: &Path, release: NaiveDate) -> Result<LicenseStatus> {
    status_at(db_path, release, today())
}

fn status_at(db_path: &Path, release: NaiveDate, today: NaiveDate) -> Result<LicenseStatus> {
    Ok(load(db_path)?
        .map(|activation| activation.status(release, today))
        .unwrap_or_else(|| LicenseStatus::free(release)))
}

/// True when this Mac has a key that unlocks Pro in this version. A database error counts as Free.
pub fn is_pro(db_path: &Path) -> bool {
    is_pro_for(db_path, release_date())
}

fn is_pro_for(db_path: &Path, release: NaiveDate) -> bool {
    is_pro_at(db_path, release, today())
}

fn is_pro_at(db_path: &Path, release: NaiveDate, today: NaiveDate) -> bool {
    matches!(load(db_path), Ok(Some(activation)) if activation.covers(release, today))
}

/// Fails with a `PRO_REQUIRED:` error unless Pro is active. `feature` reads mid-sentence, e.g. "speaker labels".
pub fn require_pro(db_path: &Path, feature: &str) -> Result<()> {
    require_pro_for(db_path, release_date(), feature)
}

fn require_pro_for(db_path: &Path, release: NaiveDate, feature: &str) -> Result<()> {
    require_pro_at(db_path, release, today(), feature)
}

fn require_pro_at(db_path: &Path, release: NaiveDate, today: NaiveDate, feature: &str) -> Result<()> {
    match load(db_path) {
        Ok(Some(activation)) if activation.covers(release, today) => Ok(()),
        Ok(Some(Activation { tier: Tier::Trial, pro_until, .. })) => bail!(
            "{PRO_REQUIRED}: Your Pro trial ended{}, so {feature} is locked again. Everything you made stays. Get Pro or Lifetime in Settings → License.",
            pro_until.map(|until| format!(" on {until}")).unwrap_or_default()
        ),
        Ok(Some(Activation { updates_until: Some(until), .. })) => bail!(
            "{PRO_REQUIRED}: Your Pro updates ended on {until}, and this version of Murmela is newer, so {feature} is locked here. Renew Pro or get Lifetime in Settings → License."
        ),
        _ => bail!("{PRO_REQUIRED}: Murmela Pro unlocks {feature}. Add your license key in Settings → License."),
    }
}

/// When installing a release published on `published` would lock Pro features that work
/// today, returns the last day of the key's update year. An unknown date counts as newer.
pub fn update_ends_pro(db_path: &Path, published: Option<NaiveDate>) -> Option<NaiveDate> {
    update_ends_pro_for(db_path, release_date(), published)
}

fn update_ends_pro_for(db_path: &Path, release: NaiveDate, published: Option<NaiveDate>) -> Option<NaiveDate> {
    let activation = load(db_path).ok()??;
    let until = activation.updates_until.filter(|_| activation.tier == Tier::Pro)?;
    let covered = |day: Option<NaiveDate>| day.is_some_and(|day| day <= until);
    (covered(Some(release)) && !covered(published)).then_some(until)
}

/// The last day of a Pro key's update year: one year after its purchase.
fn add_months(day: NaiveDate, months: u32) -> NaiveDate {
    day.checked_add_months(Months::new(months)).unwrap_or(NaiveDate::MAX)
}

fn parse_day(rfc3339: Option<&str>) -> Option<NaiveDate> {
    rfc3339
        .and_then(|day| DateTime::parse_from_rfc3339(day).ok())
        .map(|day| day.with_timezone(&Utc).date_naive())
}

fn pro_updates_until(purchased: Option<NaiveDate>, today: NaiveDate) -> NaiveDate {
    purchased
        .unwrap_or(today)
        .checked_add_months(Months::new(PRO_UPDATE_MONTHS))
        .unwrap_or(NaiveDate::MAX)
}

/// The key from an activation link such as `murmela://activate?key=…`, sent to buyers by email.
pub fn key_from_link(link: &str) -> Option<String> {
    let url = tauri::Url::parse(link).ok()?;
    if url.scheme() != "murmela" || url.host_str() != Some("activate") {
        return None;
    }
    let key = url
        .query_pairs()
        .find(|(name, _)| name == "key")
        .map(|(_, value)| value.trim().to_string())?;
    // Lemon Squeezy keys are 36 characters; our own are 132, more if pasted with dashes.
    let plausible = (8..=200).contains(&key.len())
        && key.chars().all(|c| c.is_ascii_alphanumeric() || c == '-');
    plausible.then_some(key)
}

/// Activation links that arrived before the window could handle them, e.g. the link that launched the app.
#[derive(Default)]
pub struct PendingLinks(std::sync::Mutex<Option<String>>);

impl PendingLinks {
    pub fn offer(&self, key: String) {
        if let Ok(mut pending) = self.0.lock() {
            *pending = Some(key);
        }
    }

    pub fn take(&self) -> Option<String> {
        self.0.lock().ok()?.take()
    }
}

pub fn activate(db_path: &Path, license_key: &str) -> Result<LicenseStatus> {
    activate_with(&HttpLicenseApi::new(db_path)?, db_path, license_key)
}

pub fn deactivate(db_path: &Path) -> Result<LicenseStatus> {
    deactivate_with(&HttpLicenseApi::new(db_path)?, db_path)
}

fn activate_with(api: &dyn LicenseApi, db_path: &Path, license_key: &str) -> Result<LicenseStatus> {
    activate_for(api, db_path, license_key, release_date(), Utc::now())
}

/// `instance_id` of a key checked offline: there's no slot on any server to free.
const OFFLINE_INSTANCE: &str = "offline";

/// What a key turned out to be, from the signature or from Lemon Squeezy.
struct Resolved {
    kind: KeyKind,
    instance_id: String,
    /// The buyer's name (Lemon Squeezy), or the practice's name in a practice key: "Licensed to".
    customer_name: Option<String>,
    customer_email: Option<String>,
    /// Macs a key of our own covers.
    seats: Option<u32>,
    /// Purchase day, where a Pro key's update year starts.
    purchased: Option<NaiveDate>,
    /// Last day of a trial key.
    expires: Option<NaiveDate>,
    /// Lemon Squeezy product and variant, kept in the database for support.
    ids: (Option<u64>, Option<u64>),
    /// The key took a Lemon Squeezy slot that a refusal must free.
    lemon: bool,
}

/// One of our own keys: checked against the built-in public key, with no network at all.
fn resolve_signed(license_key: &str) -> Result<Resolved> {
    let key = license_key::read(license_key).map_err(|error| match error {
        license_key::KeyError::Invalid => anyhow!(
            "This key isn't valid. Copy the whole key from your Murmela email (it starts with MURMELA-) and try again."
        ),
        license_key::KeyError::TooNew => {
            anyhow!("This key needs a newer version of Murmela. Update Murmela, then add the key again.")
        }
        license_key::KeyError::Revoked => anyhow!(
            "This key no longer works, for example after a refund. If that's a mistake, write to {SUPPORT_EMAIL}."
        ),
    })?;
    let kind = match key.kind {
        license_key::SignedKind::Pro => KeyKind::Paid(Tier::Pro),
        license_key::SignedKind::Lifetime => KeyKind::Paid(Tier::Lifetime),
        license_key::SignedKind::Trial => KeyKind::Trial,
        license_key::SignedKind::Reward => KeyKind::Reward(key.months),
    };
    Ok(Resolved {
        kind,
        instance_id: OFFLINE_INSTANCE.to_string(),
        customer_name: key.org,
        customer_email: None,
        seats: Some(key.seats),
        purchased: Some(key.issued),
        expires: (key.kind == license_key::SignedKind::Trial).then(|| add_months(key.issued, key.months)),
        ids: (None, None),
        lemon: false,
    })
}

/// A key bought through Lemon Squeezy (until 31 March 2027): activated once against its License API.
fn resolve_lemon(api: &dyn LicenseApi, license_key: &str, instance_name: &str) -> Result<Resolved> {
    let (code, body) = api
        .post(
            "activate",
            &[("license_key", license_key), ("instance_name", instance_name)],
        )
        .map_err(|_| {
            anyhow!("Couldn't reach the license server. Activation needs the internet once; after that Murmela Pro works offline.")
        })?;
    let response: ApiResponse = serde_json::from_str(&body)
        .with_context(|| format!("Unexpected answer from the license server (HTTP {code})."))?;

    if response.activated != Some(true) {
        bail!(activation_error(code, &response));
    }
    let instance_id = response
        .instance
        .as_ref()
        .map(|instance| instance.id.clone())
        .ok_or_else(|| anyhow!("The license server didn't return an activation. Please try again."))?;
    let meta = response.meta.unwrap_or_default();
    let kind = (meta.store_id == Some(STORE_ID))
        .then(|| KeyKind::for_product(meta.product_id, meta.variant_id))
        .flatten();
    let Some(kind) = kind else {
        let _ = api.post(
            "deactivate",
            &[("license_key", license_key), ("instance_id", &instance_id)],
        );
        bail!("This license key isn't for Murmela Pro. Use the key from your Murmela receipt.");
    };
    let key = response.license_key.as_ref();
    Ok(Resolved {
        kind,
        instance_id,
        customer_name: meta.customer_name,
        customer_email: meta.customer_email,
        seats: None,
        purchased: parse_day(key.and_then(|key| key.created_at.as_deref())),
        expires: parse_day(key.and_then(|key| key.expires_at.as_deref())),
        ids: (meta.product_id, meta.variant_id),
        lemon: true,
    })
}

/// Activates `license_key` on this Mac. A Pro key already here can be replaced by a newer
/// Pro key (renewal) or a Lifetime key (upgrade) without deactivating it first; its slot
/// is freed afterwards when possible.
fn activate_for(
    api: &dyn LicenseApi,
    db_path: &Path,
    license_key: &str,
    release: NaiveDate,
    now: DateTime<Utc>,
) -> Result<LicenseStatus> {
    let license_key = license_key.trim();
    if license_key.is_empty() {
        bail!("Paste the license key from your Murmela email.");
    }
    // Our own keys are stored in one spelling, so a key pasted twice is recognised however it was typed.
    let canonical = license_key::canonical(license_key);
    let license_key = canonical.as_deref().unwrap_or(license_key);
    let previous = load(db_path)?;
    if let Some(existing) = &previous {
        if existing.license_key.eq_ignore_ascii_case(license_key) {
            return Ok(existing.status(release, now.date_naive()));
        }
        if existing.tier == Tier::Lifetime {
            bail!("This Mac already has Murmela Lifetime, which includes everything. To use a different key, deactivate it first. A trial or reward key can go to a friend instead.");
        }
    }
    if key_used(db_path, license_key)? {
        bail!("This key has already been added on this Mac.");
    }

    let instance_name = format!("Mac {}", &Uuid::new_v4().simple().to_string()[..6]);
    let resolved = if license_key::looks_signed(license_key) {
        resolve_signed(license_key)?
    } else {
        resolve_lemon(api, license_key, &instance_name)?
    };
    let Resolved { kind, instance_id, customer_name, customer_email, purchased, expires, ids, lemon, seats } = resolved;
    // Frees the Lemon Squeezy slot this activation just took, before refusing the key. Our own keys take none.
    let free_new_slot = || {
        if lemon {
            let _ = api.post(
                "deactivate",
                &[("license_key", license_key), ("instance_id", &instance_id)],
            );
        }
    };
    let today = now.date_naive();
    if let Some(expired) = expires.filter(|day| *day < today) {
        free_new_slot();
        bail!("This trial key ran out on {expired}. Get Pro or Lifetime to keep the Pro features.");
    }
    let new_row = |tier: Tier, updates_until: Option<NaiveDate>, pro_until: Option<NaiveDate>| Activation {
        license_key: license_key.to_string(),
        instance_id: instance_id.clone(),
        customer_name: customer_name.clone(),
        customer_email: customer_email.clone(),
        activated_at: now.to_rfc3339(),
        tier,
        updates_until,
        pro_until,
        seats,
    };

    match kind {
        KeyKind::Paid(tier) => {
            let updates_until = match tier {
                Tier::Lifetime | Tier::Trial => None,
                Tier::Pro => {
                    let until = pro_updates_until(purchased, today);
                    // A renewal bought early never shortens the year already paid for (or added by rewards),
                    // and buying Pro during a trial never ends Pro before the trial would have.
                    let kept = previous
                        .as_ref()
                        .and_then(|old| old.updates_until.or(old.pro_until.filter(|_| old.tier == Tier::Trial)));
                    Some(kept.map_or(until, |kept| kept.max(until)))
                }
            };
            let activation = new_row(tier, updates_until, None);
            // Safety net, for links that activate without asking: a key never turns Pro off where it's on now.
            if previous.as_ref().is_some_and(|old| old.covers(release, today)) && !activation.covers(release, today) {
                free_new_slot();
                bail!("This key would turn Pro off on this Mac, so it wasn't added. Your current key stays active.");
            }
            save(db_path, &activation, &instance_name, ids)?;
            free_previous(api, previous.as_ref());
            Ok(activation.status(release, today))
        }

        KeyKind::Trial => {
            if previous.as_ref().is_some_and(|old| old.tier != Tier::Trial) {
                free_new_slot();
                bail!("This Mac already has Murmela Pro, so it doesn't need a trial. Pass the invite on to someone who'd like Murmela.");
            }
            if trial_used_before(db_path)? {
                free_new_slot();
                bail!("This Mac has already had a Pro trial. Get Pro or Lifetime to keep the Pro features.");
            }
            let until = expires.unwrap_or_else(|| add_months(today, TRIAL_MONTHS));
            mark_used(db_path, license_key, "trial", 0, now)?;
            match previous {
                // A month of reward already running: the trial only extends it.
                Some(old) => {
                    let until = old.pro_until.map_or(until, |old_until| old_until.max(until));
                    set_until(db_path, "pro_until", until)?;
                    Ok(Activation { pro_until: Some(until), ..old }.status(release, today))
                }
                None => {
                    let activation = new_row(Tier::Trial, None, Some(until));
                    save(db_path, &activation, &instance_name, ids)?;
                    Ok(activation.status(release, today))
                }
            }
        }

        KeyKind::Reward(months) => {
            let from = |current: Option<NaiveDate>| add_months(current.map_or(today, |day| day.max(today)), months);
            let status = match previous {
                Some(old) if old.tier == Tier::Lifetime => {
                    free_new_slot();
                    bail!("This Mac has Murmela Lifetime, which already includes everything. Give this key to a friend: it works on any Mac.");
                }
                // Pro (also one whose update year has ended): more updates on the same key.
                Some(old) if old.tier == Tier::Pro => {
                    let until = from(old.updates_until);
                    set_until(db_path, "updates_until", until)?;
                    Activation { updates_until: Some(until), ..old }.status(release, today)
                }
                // A trial plus a month: a longer trial.
                Some(old) if months < PRO_UPDATE_MONTHS => {
                    let until = from(old.pro_until);
                    set_until(db_path, "pro_until", until)?;
                    Activation { pro_until: Some(until), ..old }.status(release, today)
                }
                // A trial plus a year: Pro, with what was left of the trial on top.
                Some(old) => {
                    let activation = new_row(Tier::Pro, Some(from(old.pro_until)), None);
                    save(db_path, &activation, &instance_name, ids)?;
                    free_previous(api, Some(&old));
                    activation.status(release, today)
                }
                None if months < PRO_UPDATE_MONTHS => {
                    let activation = new_row(Tier::Trial, None, Some(from(None)));
                    save(db_path, &activation, &instance_name, ids)?;
                    activation.status(release, today)
                }
                None => {
                    let activation = new_row(Tier::Pro, Some(from(None)), None);
                    save(db_path, &activation, &instance_name, ids)?;
                    activation.status(release, today)
                }
            };
            // The reward key keeps its slot: that's what makes it count once.
            mark_used(db_path, license_key, "reward", months, now)?;
            Ok(status)
        }
    }
}

/// Stores `activation` as this Mac's key, replacing any other.
fn save(db_path: &Path, activation: &Activation, instance_name: &str, ids: (Option<u64>, Option<u64>)) -> Result<()> {
    open(db_path)?.execute(
        "INSERT OR REPLACE INTO license_activation
            (id, license_key, instance_id, instance_name, customer_name, customer_email, product_id,
             activated_at, variant_id, tier, updates_until, pro_until, seats)
         VALUES (1, ?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12)",
        params![
            activation.license_key,
            activation.instance_id,
            instance_name,
            activation.customer_name,
            activation.customer_email,
            ids.0.map(|id| id as i64),
            activation.activated_at,
            ids.1.map(|id| id as i64),
            activation.tier.as_str(),
            activation.updates_until.map(|until| until.to_string()),
            activation.pro_until.map(|until| until.to_string()),
            activation.seats.map(i64::from),
        ],
    )?;
    Ok(())
}

/// Moves one end date of the key already on this Mac. `column` is `updates_until` or `pro_until`.
fn set_until(db_path: &Path, column: &str, until: NaiveDate) -> Result<()> {
    debug_assert!(matches!(column, "updates_until" | "pro_until"));
    open(db_path)?.execute(
        &format!("UPDATE license_activation SET {column} = ?1 WHERE id = 1"),
        params![until.to_string()],
    )?;
    Ok(())
}

/// Best effort: frees the slot of a key that was just replaced. It stays taken if this fails.
fn free_previous(api: &dyn LicenseApi, previous: Option<&Activation>) {
    if let Some(old) = previous.filter(|old| old.instance_id != OFFLINE_INSTANCE) {
        let _ = api.post(
            "deactivate",
            &[
                ("license_key", old.license_key.as_str()),
                ("instance_id", old.instance_id.as_str()),
            ],
        );
    }
}

fn key_used(db_path: &Path, license_key: &str) -> Result<bool> {
    Ok(open(db_path)?
        .query_row(
            "SELECT 1 FROM license_keys_used WHERE license_key = ?1",
            [license_key],
            |_| Ok(()),
        )
        .optional()?
        .is_some())
}

fn trial_used_before(db_path: &Path) -> Result<bool> {
    Ok(open(db_path)?
        .query_row("SELECT 1 FROM license_keys_used WHERE kind = 'trial' LIMIT 1", [], |_| Ok(()))
        .optional()?
        .is_some())
}

fn mark_used(db_path: &Path, license_key: &str, kind: &str, months: u32, now: DateTime<Utc>) -> Result<()> {
    open(db_path)?.execute(
        "INSERT OR IGNORE INTO license_keys_used (license_key, kind, months, used_at) VALUES (?1, ?2, ?3, ?4)",
        params![license_key, kind, months, now.to_rfc3339()],
    )?;
    Ok(())
}

fn deactivate_with(api: &dyn LicenseApi, db_path: &Path) -> Result<LicenseStatus> {
    let Some(activation) = load(db_path)? else {
        return Ok(LicenseStatus::free(release_date()));
    };
    // Our own keys hold no slot anywhere: removing one is local only, and it can be added again.
    if activation.instance_id == OFFLINE_INSTANCE {
        open(db_path)?.execute("DELETE FROM license_activation WHERE id = 1", [])?;
        return Ok(LicenseStatus::free(release_date()));
    }
    let (code, body) = api
        .post(
            "deactivate",
            &[
                ("license_key", activation.license_key.as_str()),
                ("instance_id", activation.instance_id.as_str()),
            ],
        )
        .map_err(|_| {
            anyhow!("Couldn't reach the license server, so this Mac's slot wasn't freed. Try again when you're online.")
        })?;
    let response: ApiResponse = serde_json::from_str(&body).unwrap_or_default();
    // 404: the activation was already removed, e.g. reset in the Lemon Squeezy dashboard.
    if response.deactivated != Some(true) && code != 404 {
        bail!(
            "The license server couldn't deactivate this Mac{}. Write to {SUPPORT_EMAIL} and we'll free the slot.",
            response.error.map(|error| format!(" ({error})")).unwrap_or_default()
        );
    }
    open(db_path)?.execute("DELETE FROM license_activation WHERE id = 1", [])?;
    Ok(LicenseStatus::free(release_date()))
}

fn activation_error(code: u16, response: &ApiResponse) -> String {
    let error = response.error.clone().unwrap_or_default();
    let lower = error.to_lowercase();
    let status = response
        .license_key
        .as_ref()
        .and_then(|key| key.status.clone())
        .unwrap_or_default();
    if lower.contains("activation limit") {
        format!("This key is already active on its maximum number of Macs. Deactivate it on a Mac you no longer use (Settings → License), or write to {SUPPORT_EMAIL} and we'll reset it.")
    } else if status == "disabled" || lower.contains("disabled") {
        format!("This license key has been disabled, for example after a refund. If that's a mistake, write to {SUPPORT_EMAIL}.")
    } else if status == "expired" || lower.contains("expired") {
        format!("This license key has expired. Write to {SUPPORT_EMAIL} if you think that's wrong.")
    } else if code == 404 || lower.contains("not found") || lower.contains("invalid") {
        "We couldn't find this license key. Copy the whole key from your receipt email and try again.".to_string()
    } else if error.is_empty() {
        format!("The license server refused the key (HTTP {code}). Please try again or write to {SUPPORT_EMAIL}.")
    } else {
        format!("The license server said: {error}")
    }
}

fn key_hint(license_key: &str) -> String {
    let tail: String = license_key
        .chars()
        .rev()
        .filter(|c| c.is_ascii_alphanumeric())
        .take(4)
        .collect::<Vec<_>>()
        .into_iter()
        .rev()
        .collect();
    format!("••••{}", tail.to_uppercase())
}

#[derive(Debug, Default, Deserialize)]
struct ApiResponse {
    activated: Option<bool>,
    deactivated: Option<bool>,
    error: Option<String>,
    license_key: Option<ApiLicenseKey>,
    instance: Option<ApiInstance>,
    meta: Option<ApiMeta>,
}

#[derive(Debug, Default, Deserialize)]
struct ApiLicenseKey {
    status: Option<String>,
    /// When the key was bought, e.g. "2026-10-16T12:00:00.000000Z".
    created_at: Option<String>,
    /// When a time-limited key (the trial) stops working, if it does.
    expires_at: Option<String>,
}

#[derive(Debug, Deserialize)]
struct ApiInstance {
    id: String,
}

#[derive(Debug, Default, Deserialize)]
struct ApiMeta {
    store_id: Option<u64>,
    product_id: Option<u64>,
    variant_id: Option<u64>,
    customer_name: Option<String>,
    customer_email: Option<String>,
}

/// POSTs a form to the License API and returns the HTTP status and body, also for 4xx answers.
trait LicenseApi {
    fn post(&self, endpoint: &str, form: &[(&str, &str)]) -> Result<(u16, String)>;
}

struct HttpLicenseApi {
    client: reqwest::blocking::Client,
    /// Where each request is logged for Settings → Network activity.
    db_path: PathBuf,
}

impl HttpLicenseApi {
    fn new(db_path: &Path) -> Result<Self> {
        Ok(Self {
            client: reqwest::blocking::Client::builder()
                .timeout(Duration::from_secs(20))
                .user_agent("Murmela")
                .build()?,
            db_path: db_path.to_path_buf(),
        })
    }
}

impl LicenseApi for HttpLicenseApi {
    fn post(&self, endpoint: &str, form: &[(&str, &str)]) -> Result<(u16, String)> {
        let purpose = match endpoint {
            "activate" => "Activate Murmela Pro",
            "deactivate" => "Deactivate Murmela Pro on this Mac",
            other => other,
        };
        let mut connection =
            network_activity::Connection::begin(&self.db_path, Destination::LemonSqueezy, purpose);
        let request = self
            .client
            .post(format!("{API_BASE}/{endpoint}"))
            .header(reqwest::header::ACCEPT, "application/json")
            .header(
                reqwest::header::CONTENT_TYPE,
                "application/x-www-form-urlencoded",
            )
            .body(form_encode(form));
        let response = connection.send(&self.client, request)?;
        let code = response.status().as_u16();
        let body = response.text()?;
        connection.add_bytes(body.len() as u64);
        connection.finish(Outcome::Completed);
        Ok((code, body))
    }
}

fn form_encode(pairs: &[(&str, &str)]) -> String {
    fn encode(value: &str) -> String {
        value
            .bytes()
            .map(|byte| match byte {
                b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => {
                    (byte as char).to_string()
                }
                b' ' => "+".to_string(),
                _ => format!("%{byte:02X}"),
            })
            .collect()
    }
    pairs
        .iter()
        .map(|(key, value)| format!("{}={}", encode(key), encode(value)))
        .collect::<Vec<_>>()
        .join("&")
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::RefCell;
    use std::path::PathBuf;

    struct FakeApi {
        answers: RefCell<Vec<Result<(u16, String)>>>,
        calls: RefCell<Vec<(String, String)>>,
    }

    impl FakeApi {
        fn new(answers: Vec<Result<(u16, String)>>) -> Self {
            Self {
                answers: RefCell::new(answers),
                calls: RefCell::new(Vec::new()),
            }
        }
    }

    impl LicenseApi for FakeApi {
        fn post(&self, endpoint: &str, form: &[(&str, &str)]) -> Result<(u16, String)> {
            self.calls
                .borrow_mut()
                .push((endpoint.to_string(), form_encode(form)));
            self.answers.borrow_mut().remove(0)
        }
    }

    fn temp_db() -> PathBuf {
        std::env::temp_dir().join(format!("murmela-license-{}.sqlite", Uuid::new_v4()))
    }

    const PRO_VARIANT: u64 = 2256677;

    fn activated(store_id: u64, product_id: u64) -> Result<(u16, String)> {
        answer(store_id, product_id, None, None, "47596ad9-a811-4ebf-ac8a-03fc7b6d2a17")
    }

    /// A Pro key bought on `created_at`, activated as `instance`.
    fn activated_pro(created_at: Option<&str>, instance: &str) -> Result<(u16, String)> {
        answer(STORE_ID, 1445554, Some(PRO_VARIANT), created_at, instance)
    }

    fn answer(
        store_id: u64,
        product_id: u64,
        variant_id: Option<u64>,
        created_at: Option<&str>,
        instance: &str,
    ) -> Result<(u16, String)> {
        Ok((
            200,
            serde_json::json!({
                "activated": true, "error": null,
                "license_key": { "status": "active", "activation_limit": 3, "activation_usage": 1,
                                 "created_at": created_at, "expires_at": null },
                "instance": { "id": instance, "name": "Mac abc123" },
                "meta": { "store_id": store_id, "product_id": product_id, "variant_id": variant_id,
                          "customer_name": "Ada Lovelace", "customer_email": "ada@example.com" }
            })
            .to_string(),
        ))
    }

    fn day(text: &str) -> NaiveDate {
        NaiveDate::parse_from_str(text, "%Y-%m-%d").unwrap()
    }

    fn at(text: &str) -> DateTime<Utc> {
        DateTime::parse_from_rfc3339(text).unwrap().with_timezone(&Utc)
    }

    fn deactivated() -> Result<(u16, String)> {
        Ok((200, r#"{"deactivated":true,"error":null}"#.to_string()))
    }

    #[test]
    fn existing_keys_without_a_tier_are_lifetime() {
        let db = temp_db();
        let connection = open_connection_by_path(&db).unwrap();
        // The table as it was before the Pro tier.
        connection
            .execute_batch(
                "CREATE TABLE license_activation (
                    id INTEGER PRIMARY KEY CHECK (id = 1), license_key TEXT NOT NULL,
                    instance_id TEXT NOT NULL, instance_name TEXT NOT NULL, customer_name TEXT,
                    customer_email TEXT, product_id INTEGER, activated_at TEXT NOT NULL);
                 INSERT INTO license_activation VALUES
                    (1, 'founder-key-0001', 'i-1', 'Mac 1', 'Ada', NULL, 1439649, '2026-10-14T10:00:00Z');",
            )
            .unwrap();
        drop(connection);
        let status = status_for(&db, day("2099-01-01")).unwrap();
        assert!(status.pro);
        assert_eq!(status.tier, Some(Tier::Lifetime));
        assert_eq!(status.updates_until, None);
        assert!(is_pro_for(&db, day("2099-01-01")));
        assert_eq!(update_ends_pro_for(&db, day("2026-10-16"), None), None);
    }

    #[test]
    fn a_pro_key_unlocks_releases_from_its_first_year_only() {
        let db = temp_db();
        let api = FakeApi::new(vec![activated_pro(Some("2026-10-16T09:30:00.000000Z"), "pro-1")]);
        let status = activate_for(&api, &db, "pro-key-0001", day("2026-10-16"), at("2026-10-20T08:00:00Z")).unwrap();
        assert!(status.pro);
        assert_eq!(status.tier, Some(Tier::Pro));
        assert_eq!(status.updates_until.as_deref(), Some("2027-10-16"));
        assert_eq!(status.release_date, "2026-10-16");

        assert!(is_pro_for(&db, day("2027-10-16")));
        assert!(!is_pro_for(&db, day("2027-10-17")));
        let later = status_for(&db, day("2027-12-01")).unwrap();
        assert!(!later.pro, "a release after the update year runs as Free");
        assert_eq!(later.tier, Some(Tier::Pro), "the key stays, for a later downgrade or renewal");
        let error = require_pro_for(&db, day("2027-12-01"), "speaker labels").unwrap_err().to_string();
        assert!(error.starts_with("PRO_REQUIRED: Your Pro updates ended on 2027-10-16"), "{error}");
        assert!(require_pro_for(&db, day("2027-10-01"), "speaker labels").is_ok());
    }

    #[test]
    fn a_pro_key_without_a_purchase_date_counts_from_activation() {
        let db = temp_db();
        let api = FakeApi::new(vec![activated_pro(None, "pro-1")]);
        let status = activate_for(&api, &db, "pro-key-0001", day("2026-10-16"), at("2026-11-02T23:00:00Z")).unwrap();
        assert_eq!(status.updates_until.as_deref(), Some("2027-11-02"));
    }

    #[test]
    fn the_updater_holds_back_releases_that_would_lock_pro() {
        let db = temp_db();
        let api = FakeApi::new(vec![activated_pro(Some("2026-10-16T09:30:00Z"), "pro-1")]);
        activate_for(&api, &db, "pro-key-0001", day("2026-10-16"), at("2026-10-16T10:00:00Z")).unwrap();
        let running = day("2027-03-01");
        assert_eq!(update_ends_pro_for(&db, running, Some(day("2027-10-16"))), None);
        assert_eq!(update_ends_pro_for(&db, running, Some(day("2027-10-17"))), Some(day("2027-10-16")));
        assert_eq!(update_ends_pro_for(&db, running, None), Some(day("2027-10-16")), "an undated release counts as newer");
        // Already running a version past the update year: Pro is locked anyway, so updates flow as for Free.
        assert_eq!(update_ends_pro_for(&db, day("2027-11-01"), Some(day("2028-01-01"))), None);

        let free = temp_db();
        assert_eq!(update_ends_pro_for(&free, running, None), None);
    }

    #[test]
    fn a_new_pro_key_renews_and_frees_the_old_slot() {
        let db = temp_db();
        let api = FakeApi::new(vec![activated_pro(Some("2026-10-16T09:30:00Z"), "pro-1")]);
        activate_for(&api, &db, "pro-key-0001", day("2026-10-16"), at("2026-10-16T10:00:00Z")).unwrap();

        let api = FakeApi::new(vec![activated_pro(Some("2027-11-20T12:00:00Z"), "pro-2"), deactivated()]);
        let status = activate_for(&api, &db, "pro-key-0002", day("2027-11-15"), at("2027-11-20T12:05:00Z")).unwrap();
        assert!(status.pro);
        assert_eq!(status.updates_until.as_deref(), Some("2028-11-20"));
        let calls = api.calls.borrow();
        assert_eq!(calls[1].0, "deactivate");
        assert!(calls[1].1.contains("license_key=pro-key-0001") && calls[1].1.contains("instance_id=pro-1"));
    }

    #[test]
    fn an_early_renewal_never_shortens_the_paid_year() {
        let db = temp_db();
        let api = FakeApi::new(vec![activated_pro(Some("2026-10-16T09:30:00Z"), "pro-1")]);
        activate_for(&api, &db, "pro-key-0001", day("2026-10-16"), at("2026-10-16T10:00:00Z")).unwrap();
        // A key bought earlier than the one it replaces, e.g. a spare from the same order.
        let api = FakeApi::new(vec![activated_pro(Some("2026-09-01T09:30:00Z"), "pro-2"), deactivated()]);
        let status = activate_for(&api, &db, "pro-key-0002", day("2026-10-16"), at("2026-10-17T10:00:00Z")).unwrap();
        assert_eq!(status.updates_until.as_deref(), Some("2027-10-16"));
    }

    #[test]
    fn lifetime_replaces_pro_but_nothing_replaces_lifetime() {
        let db = temp_db();
        let api = FakeApi::new(vec![activated_pro(Some("2026-10-16T09:30:00Z"), "pro-1")]);
        activate_for(&api, &db, "pro-key-0001", day("2026-10-16"), at("2026-10-16T10:00:00Z")).unwrap();

        // The old slot staying taken doesn't stop the upgrade.
        let api = FakeApi::new(vec![activated(STORE_ID, LIFETIME_PRODUCT_IDS[0]), Err(anyhow!("offline"))]);
        let status = activate_for(&api, &db, "lifetime-key-1", day("2028-01-01"), at("2028-01-02T10:00:00Z")).unwrap();
        assert!(status.pro);
        assert_eq!(status.tier, Some(Tier::Lifetime));
        assert_eq!(status.updates_until, None);
        assert!(is_pro_for(&db, day("2099-01-01")));

        let api = FakeApi::new(vec![]);
        let error = activate_for(&api, &db, "pro-key-0003", day("2028-01-01"), at("2028-01-02T10:00:00Z"))
            .unwrap_err()
            .to_string();
        assert!(error.contains("already has Murmela Lifetime"), "{error}");
        assert!(api.calls.borrow().is_empty());
    }

    #[test]
    fn a_refused_replacement_keeps_the_old_key() {
        let db = temp_db();
        let api = FakeApi::new(vec![activated_pro(Some("2026-10-16T09:30:00Z"), "pro-1")]);
        activate_for(&api, &db, "pro-key-0001", day("2026-10-16"), at("2026-10-16T10:00:00Z")).unwrap();
        let api = FakeApi::new(vec![activated(STORE_ID + 1, 1), deactivated()]);
        assert!(activate_for(&api, &db, "other-store-key", day("2026-10-16"), at("2026-10-17T10:00:00Z")).is_err());
        // Only the new, foreign activation was freed.
        assert_eq!(api.calls.borrow().len(), 2);
        assert!(api.calls.borrow()[1].1.contains("license_key=other-store-key"));
        assert_eq!(status_for(&db, day("2026-10-16")).unwrap().tier, Some(Tier::Pro));
    }

    #[test]
    fn activation_unlocks_pro_and_survives_without_network() {
        let db = temp_db();
        assert!(!is_pro(&db));
        let api = FakeApi::new(vec![activated(STORE_ID, LIFETIME_PRODUCT_IDS[0])]);
        let status = activate_with(&api, &db, "  38B1460A-5104-4067-A91D-77B872934D51 \n").unwrap();
        assert!(status.pro);
        assert_eq!(status.key_hint.as_deref(), Some("••••4D51"));
        assert_eq!(status.licensed_to.as_deref(), Some("Ada Lovelace"));
        assert_eq!(status.tier, Some(Tier::Lifetime));
        assert!(is_pro(&db));
        assert!(require_pro(&db, "speaker labels").is_ok());
        let (endpoint, form) = &api.calls.borrow()[0];
        assert_eq!(endpoint, "activate");
        assert!(form.starts_with("license_key=38B1460A-5104-4067-A91D-77B872934D51&instance_name=Mac+"));
        // Asking again with the same key answers locally, without another request.
        let offline = FakeApi::new(vec![]);
        assert!(activate_with(&offline, &db, "38b1460a-5104-4067-a91d-77b872934d51").unwrap().pro);
        assert!(offline.calls.borrow().is_empty());
    }

    #[test]
    fn keys_for_other_products_are_refused_and_their_slot_freed() {
        let db = temp_db();
        let api = FakeApi::new(vec![
            activated(STORE_ID + 1, 999_999),
            Ok((200, r#"{"deactivated":true,"error":null}"#.to_string())),
        ]);
        let error = activate_with(&api, &db, "some-other-key").unwrap_err().to_string();
        assert!(error.contains("isn't for Murmela Pro"), "{error}");
        assert_eq!(api.calls.borrow()[1].0, "deactivate");
        assert!(!is_pro(&db));
    }

    #[test]
    fn api_errors_become_plain_messages() {
        let db = temp_db();
        let limit = r#"{"activated":false,"error":"This license key has reached the activation limit.","license_key":{"status":"active"},"meta":{}}"#;
        let api = FakeApi::new(vec![Ok((400, limit.to_string()))]);
        let error = activate_with(&api, &db, "key").unwrap_err().to_string();
        assert!(error.contains("maximum number of Macs"), "{error}");

        let api = FakeApi::new(vec![Ok((404, r#"{"activated":false,"error":"license_key not found."}"#.to_string()))]);
        let error = activate_with(&api, &db, "typo").unwrap_err().to_string();
        assert!(error.contains("couldn't find this license key"), "{error}");

        let api = FakeApi::new(vec![Err(anyhow!("offline"))]);
        let error = activate_with(&api, &db, "key").unwrap_err().to_string();
        assert!(error.contains("needs the internet once"), "{error}");
        assert!(!is_pro(&db));
        assert_eq!(
            require_pro(&db, "speaker labels").unwrap_err().to_string(),
            "PRO_REQUIRED: Murmela Pro unlocks speaker labels. Add your license key in Settings → License."
        );
    }

    #[test]
    fn deactivation_frees_the_slot_and_returns_to_free() {
        let db = temp_db();
        let api = FakeApi::new(vec![activated(STORE_ID, LIFETIME_PRODUCT_IDS[0])]);
        activate_with(&api, &db, "38b1460a-5104-4067-a91d-77b872934d51").unwrap();

        let offline = FakeApi::new(vec![Err(anyhow!("offline"))]);
        assert!(deactivate_with(&offline, &db).is_err());
        assert!(is_pro(&db), "an offline deactivation must not drop the license");

        let api = FakeApi::new(vec![Ok((200, r#"{"deactivated":true,"error":null}"#.to_string()))]);
        assert!(!deactivate_with(&api, &db).unwrap().pro);
        assert!(api.calls.borrow()[0]
            .1
            .contains("instance_id=47596ad9-a811-4ebf-ac8a-03fc7b6d2a17"));
        assert!(!is_pro(&db));
    }

    #[test]
    fn deactivation_succeeds_when_the_activation_was_already_reset() {
        let db = temp_db();
        let api = FakeApi::new(vec![activated(STORE_ID, LIFETIME_PRODUCT_IDS[0])]);
        activate_with(&api, &db, "key-1").unwrap();
        let api = FakeApi::new(vec![Ok((404, r#"{"deactivated":false,"error":"instance not found"}"#.to_string()))]);
        assert!(!deactivate_with(&api, &db).unwrap().pro);
    }

    #[test]
    fn activation_links_yield_only_plausible_keys() {
        let key = "38B1460A-5104-4067-A91D-77B872934D51";
        assert_eq!(key_from_link(&format!("murmela://activate?key={key}")).as_deref(), Some(key));
        assert_eq!(key_from_link(&format!("murmela://activate/?key={key}&utm=mail")).as_deref(), Some(key));
        assert_eq!(key_from_link(&format!("https://activate?key={key}")), None);
        assert_eq!(key_from_link(&format!("murmela://settings?key={key}")), None);
        assert_eq!(key_from_link("murmela://activate?key=%3Cscript%3E-xxxxxxxx"), None);
        assert_eq!(key_from_link("murmela://activate?key=short"), None);
        assert_eq!(key_from_link("murmela://activate"), None);

        let pending = PendingLinks::default();
        pending.offer(key.to_string());
        assert_eq!(pending.take().as_deref(), Some(key));
        assert_eq!(pending.take(), None);
    }

    /// A trial key (product 900) or reward key (variant 9012 = a year, 9011 = a month).
    fn activated_kind(product_id: u64, variant_id: u64, expires_at: Option<&str>, instance: &str) -> Result<(u16, String)> {
        Ok((
            200,
            serde_json::json!({
                "activated": true, "error": null,
                "license_key": { "status": "active", "created_at": "2026-11-06T10:00:00Z", "expires_at": expires_at },
                "instance": { "id": instance },
                "meta": { "store_id": STORE_ID, "product_id": product_id, "variant_id": variant_id,
                          "customer_name": "Ana", "customer_email": "ana@example.com" }
            })
            .to_string(),
        ))
    }
    fn trial_key(instance: &str) -> Result<(u16, String)> {
        activated_kind(900, 9000, Some("2027-02-06T10:00:00Z"), instance)
    }
    fn reward(months: u32, instance: &str) -> Result<(u16, String)> {
        activated_kind(901, if months == 12 { 9012 } else { 9011 }, None, instance)
    }
    const NOW: &str = "2026-11-06T12:00:00Z";

    #[test]
    fn a_trial_unlocks_pro_by_the_clock_not_by_release() {
        let db = temp_db();
        let api = FakeApi::new(vec![trial_key("t-1")]);
        let status = activate_for(&api, &db, "trial-key-01", day("2026-11-01"), at(NOW)).unwrap();
        assert!(status.pro);
        assert_eq!(status.tier, Some(Tier::Trial));
        assert_eq!(status.pro_until.as_deref(), Some("2027-02-06"));
        assert_eq!(status.updates_until, None);
        // Same release, later day: over. Never updating doesn't keep it.
        assert!(is_pro_at(&db, day("2026-11-01"), day("2027-02-06")));
        assert!(!is_pro_at(&db, day("2026-11-01"), day("2027-02-07")));
        let error = require_pro_at(&db, day("2026-11-01"), day("2027-03-01"), "speaker labels").unwrap_err().to_string();
        assert!(error.starts_with("PRO_REQUIRED: Your Pro trial ended on 2027-02-06"), "{error}");
        // A trial never holds back updates.
        assert_eq!(update_ends_pro_for(&db, day("2026-11-01"), Some(day("2099-01-01"))), None);
    }

    #[test]
    fn one_trial_per_mac_and_none_over_pro() {
        let db = temp_db();
        activate_for(&FakeApi::new(vec![trial_key("t-1")]), &db, "trial-key-01", day("2026-11-01"), at(NOW)).unwrap();
        let api = FakeApi::new(vec![trial_key("t-2"), deactivated()]);
        let error = activate_for(&api, &db, "trial-key-02", day("2026-11-01"), at(NOW)).unwrap_err().to_string();
        assert!(error.contains("already had a Pro trial"), "{error}");
        assert!(api.calls.borrow()[1].1.contains("instance_id=t-2"), "the refused key's slot is freed");
        // Still refused after deactivating the first one.
        deactivate_with(&FakeApi::new(vec![deactivated()]), &db).unwrap();
        let api = FakeApi::new(vec![trial_key("t-3"), deactivated()]);
        assert!(activate_for(&api, &db, "trial-key-03", day("2026-11-01"), at(NOW)).is_err());

        let pro = temp_db();
        activate_for(&FakeApi::new(vec![activated_pro(Some(NOW), "p-1")]), &pro, "pro-key-0001", day("2026-11-01"), at(NOW)).unwrap();
        let api = FakeApi::new(vec![trial_key("t-4"), deactivated()]);
        let error = activate_for(&api, &pro, "trial-key-04", day("2026-11-01"), at(NOW)).unwrap_err().to_string();
        assert!(error.contains("already has Murmela Pro"), "{error}");
        assert_eq!(status_at(&pro, day("2026-11-01"), day("2026-11-06")).unwrap().tier, Some(Tier::Pro));
    }

    #[test]
    fn buying_pro_during_a_trial_replaces_it() {
        let db = temp_db();
        activate_for(&FakeApi::new(vec![trial_key("t-1")]), &db, "trial-key-01", day("2026-11-01"), at(NOW)).unwrap();
        let api = FakeApi::new(vec![activated_pro(Some("2026-12-01T10:00:00Z"), "p-1"), deactivated()]);
        let status = activate_for(&api, &db, "pro-key-0001", day("2026-11-01"), at("2026-12-01T10:05:00Z")).unwrap();
        assert_eq!(status.tier, Some(Tier::Pro));
        assert_eq!(status.updates_until.as_deref(), Some("2027-12-01"));
        assert_eq!(status.pro_until, None);
        assert!(api.calls.borrow()[1].1.contains("instance_id=t-1"));
    }

    #[test]
    fn an_expired_pro_key_never_ends_a_running_trial() {
        let db = temp_db();
        activate_for(&FakeApi::new(vec![trial_key("t-1")]), &db, "trial-key-01", day("2026-11-01"), at(NOW)).unwrap();
        // A Pro key bought two years ago: its updates ended long before this version.
        let api = FakeApi::new(vec![activated_pro(Some("2024-10-01T10:00:00Z"), "p-1"), deactivated()]);
        let status = activate_for(&api, &db, "old-pro-key-1", day("2026-11-01"), at(NOW)).unwrap();
        assert!(status.pro, "Pro stays on");
        assert_eq!(status.updates_until.as_deref(), Some("2027-02-06"), "at least until the trial would have ended");
    }

    #[test]
    fn no_key_ever_turns_pro_off_where_it_is_on() {
        // Every kind of key, clicked on every kind of Mac that has Pro on: Pro stays on, or the key is refused.
        let releases = day("2026-11-01");
        let setups: Vec<(&str, Box<dyn Fn(&PathBuf)>)> = vec![
            ("pro", Box::new(|db: &PathBuf| { activate_for(&FakeApi::new(vec![activated_pro(Some(NOW), "p-0")]), db, "pro-key-0000", releases, at(NOW)).unwrap(); })),
            ("lifetime", Box::new(|db: &PathBuf| { activate_for(&FakeApi::new(vec![activated(STORE_ID, LIFETIME_PRODUCT_IDS[0])]), db, "life-key-000", releases, at(NOW)).unwrap(); })),
            ("trial", Box::new(|db: &PathBuf| { activate_for(&FakeApi::new(vec![trial_key("t-0")]), db, "trial-key-00", releases, at(NOW)).unwrap(); })),
            ("reward month", Box::new(|db: &PathBuf| { activate_for(&FakeApi::new(vec![reward(1, "r-0")]), db, "reward-mon-0", releases, at(NOW)).unwrap(); })),
        ];
        let keys: Vec<(&str, fn() -> Result<(u16, String)>)> = vec![
            ("expired pro", || activated_pro(Some("2023-01-01T10:00:00Z"), "n-1")),
            ("fresh pro", || activated_pro(Some(NOW), "n-2")),
            ("lifetime", || activated(STORE_ID, LIFETIME_PRODUCT_IDS[0])),
            ("trial", || trial_key("n-3")),
            ("reward year", || reward(12, "n-4")),
            ("reward month", || reward(1, "n-5")),
            ("foreign", || activated(STORE_ID + 1, 1)),
        ];
        for (mac, setup) in &setups {
            for (name, key) in &keys {
                let db = temp_db();
                setup(&db);
                let before = status_at(&db, releases, day("2026-11-06")).unwrap();
                assert!(before.pro, "{mac}");
                let api = FakeApi::new(vec![key(), deactivated(), deactivated()]);
                let _ = activate_for(&api, &db, &format!("new-key-{name}"), releases, at(NOW));
                for later in ["2026-11-06", "2026-12-01", "2027-01-15"] {
                    let now = status_at(&db, releases, day(later)).unwrap();
                    let had = {
                        // What the Mac would have had on that day without the new key.
                        let fresh = temp_db();
                        setup(&fresh);
                        status_at(&fresh, releases, day(later)).unwrap().pro
                    };
                    assert!(!had || now.pro, "{mac} + {name}: Pro off on {later}");
                }
            }
        }
    }

    #[test]
    fn a_reward_year_adds_to_pro_from_its_current_end() {
        let db = temp_db();
        activate_for(&FakeApi::new(vec![activated_pro(Some("2026-10-16T09:30:00Z"), "p-1")]), &db, "pro-key-0001", day("2026-10-16"), at(NOW)).unwrap();
        let api = FakeApi::new(vec![reward(12, "r-1")]);
        let status = activate_for(&api, &db, "reward-year-1", day("2026-11-01"), at(NOW)).unwrap();
        assert_eq!(status.updates_until.as_deref(), Some("2028-10-16"), "added, not max");
        assert_eq!(api.calls.borrow().len(), 1, "the reward keeps its slot; the Pro key stays");
        assert!(status.key_hint.as_deref().unwrap().ends_with("0001"));
        // A month on top, then the same key again: counted once.
        let status = activate_for(&FakeApi::new(vec![reward(1, "r-2")]), &db, "reward-month-1", day("2026-11-01"), at(NOW)).unwrap();
        assert_eq!(status.updates_until.as_deref(), Some("2028-11-16"));
        let error = activate_for(&FakeApi::new(vec![]), &db, "REWARD-YEAR-1", day("2026-11-01"), at(NOW)).unwrap_err().to_string();
        assert!(error.contains("already been added"), "{error}");
        // A renewal bought later still keeps the rewarded time.
        let api = FakeApi::new(vec![activated_pro(Some("2027-10-01T10:00:00Z"), "p-2"), deactivated()]);
        let status = activate_for(&api, &db, "pro-key-0002", day("2027-10-01"), at("2027-10-01T10:00:00Z")).unwrap();
        assert_eq!(status.updates_until.as_deref(), Some("2028-11-16"));
    }

    #[test]
    fn a_reward_renews_a_pro_key_whose_year_has_ended() {
        let db = temp_db();
        activate_for(&FakeApi::new(vec![activated_pro(Some("2025-01-10T09:30:00Z"), "p-1")]), &db, "pro-key-0001", day("2025-01-10"), at("2025-01-10T10:00:00Z")).unwrap();
        let status = activate_for(&FakeApi::new(vec![reward(12, "r-1")]), &db, "reward-year-1", day("2026-11-01"), at(NOW)).unwrap();
        assert_eq!(status.updates_until.as_deref(), Some("2027-11-06"), "counted from today, not from the old end");
        assert!(status.pro);
    }

    #[test]
    fn rewards_on_free_and_on_a_trial() {
        let free = temp_db();
        let status = activate_for(&FakeApi::new(vec![reward(12, "r-1")]), &free, "reward-year-1", day("2026-11-01"), at(NOW)).unwrap();
        assert_eq!((status.tier, status.updates_until.as_deref()), (Some(Tier::Pro), Some("2027-11-06")));

        let month = temp_db();
        let status = activate_for(&FakeApi::new(vec![reward(1, "r-2")]), &month, "reward-month-1", day("2026-11-01"), at(NOW)).unwrap();
        assert_eq!((status.tier, status.pro_until.as_deref()), (Some(Tier::Trial), Some("2026-12-06")));
        // A friend's trial on top of that month: the later end wins, and it's this Mac's one trial.
        let status = activate_for(&FakeApi::new(vec![trial_key("t-1")]), &month, "trial-key-01", day("2026-11-01"), at(NOW)).unwrap();
        assert_eq!(status.pro_until.as_deref(), Some("2027-02-06"));

        let trial = temp_db();
        activate_for(&FakeApi::new(vec![trial_key("t-1")]), &trial, "trial-key-01", day("2026-11-01"), at(NOW)).unwrap();
        let status = activate_for(&FakeApi::new(vec![reward(1, "r-3")]), &trial, "reward-month-2", day("2026-11-01"), at(NOW)).unwrap();
        assert_eq!(status.pro_until.as_deref(), Some("2027-03-06"));
        let api = FakeApi::new(vec![reward(12, "r-4"), deactivated()]);
        let status = activate_for(&api, &trial, "reward-year-2", day("2026-11-01"), at(NOW)).unwrap();
        assert_eq!((status.tier, status.updates_until.as_deref()), (Some(Tier::Pro), Some("2028-03-06")));
        assert!(api.calls.borrow()[1].1.contains("instance_id=t-1"), "the trial's slot is freed");
    }

    #[test]
    fn lifetime_needs_no_reward() {
        let db = temp_db();
        activate_for(&FakeApi::new(vec![activated(STORE_ID, LIFETIME_PRODUCT_IDS[0])]), &db, "lifetime-key-1", day("2026-11-01"), at(NOW)).unwrap();
        let api = FakeApi::new(vec![]);
        let error = activate_for(&api, &db, "reward-year-1", day("2026-11-01"), at(NOW)).unwrap_err().to_string();
        assert!(error.contains("friend"), "{error}");
        assert!(api.calls.borrow().is_empty(), "refused without using a slot, so it can still be given away");
    }

    #[test]
    fn form_values_are_url_encoded() {
        assert_eq!(form_encode(&[("a b", "x&y=z/ü")]), "a+b=x%26y%3Dz%2F%C3%BC");
    }

    // ---- Our own keys (license_key.rs): no network, ever. FakeApi with no answers panics on any call. ----

    use crate::license_key::tests::{LIFETIME, PRACTICE_5, PRO, REWARD_1, REWARD_12, TRIAL_3};

    fn offline() -> FakeApi {
        FakeApi::new(vec![])
    }

    #[test]
    fn signed_pro_key_activates_offline_with_its_update_year() {
        let db = temp_db();
        let status = activate_for(&offline(), &db, PRO, day("2026-12-01"), at("2026-12-07T10:00:00Z")).unwrap();
        assert!(status.pro);
        assert_eq!(status.tier, Some(Tier::Pro));
        // The year counts from the day in the key, not the day it was added.
        assert_eq!(status.updates_until.as_deref(), Some("2027-12-06"));
        assert_eq!(status.licensed_to, None);
        assert!(is_pro_at(&db, day("2027-12-06"), day("2030-01-01")));
        assert!(!is_pro_at(&db, day("2027-12-07"), day("2030-01-01")));
        // Pasted again in another spelling: recognised, still no network.
        let messy = PRO.to_lowercase().replacen("murmela-", "murmela - ", 1);
        assert!(activate_for(&offline(), &db, &messy, day("2026-12-01"), at("2026-12-08T10:00:00Z")).unwrap().pro);
    }

    #[test]
    fn signed_lifetime_key_is_removed_locally_and_can_come_back() {
        let db = temp_db();
        assert!(activate_for(&offline(), &db, LIFETIME, day("2030-01-01"), at("2026-12-07T10:00:00Z")).unwrap().pro);
        assert!(!deactivate_with(&offline(), &db).unwrap().pro);
        assert!(!is_pro_at(&db, day("2026-12-01"), day("2026-12-07")));
        assert!(activate_for(&offline(), &db, LIFETIME, day("2030-01-01"), at("2026-12-08T10:00:00Z")).unwrap().pro);
    }

    #[test]
    fn signed_trial_runs_from_its_claim_day_once_per_mac() {
        let db = temp_db();
        let status = activate_for(&offline(), &db, TRIAL_3, day("2026-12-01"), at("2026-12-10T10:00:00Z")).unwrap();
        assert_eq!(status.tier, Some(Tier::Trial));
        assert_eq!(status.pro_until.as_deref(), Some("2027-03-06"));
        assert!(!is_pro_at(&db, day("2026-12-01"), day("2027-03-07")));

        // A trial key that has run out is refused before it counts as this Mac's trial.
        let late = temp_db();
        let error = activate_for(&offline(), &late, TRIAL_3, day("2026-12-01"), at("2027-03-07T10:00:00Z")).unwrap_err();
        assert!(error.to_string().contains("ran out on 2027-03-06"), "{error}");
        assert!(!trial_used_before(&late).unwrap());
    }

    #[test]
    fn signed_rewards_add_their_months_once() {
        let db = temp_db();
        let status = activate_for(&offline(), &db, REWARD_1, day("2026-12-01"), at("2026-12-10T10:00:00Z")).unwrap();
        assert_eq!((status.tier, status.pro_until.as_deref()), (Some(Tier::Trial), Some("2027-01-10")));
        // Added again while it's this Mac's key: nothing more.
        let again = activate_for(&offline(), &db, REWARD_1, day("2026-12-01"), at("2026-12-11T10:00:00Z")).unwrap();
        assert_eq!(again.pro_until.as_deref(), Some("2027-01-10"));
        // A year on a month of trial: Pro, with the rest of the month on top.
        let status = activate_for(&offline(), &db, REWARD_12, day("2026-12-01"), at("2026-12-11T10:00:00Z")).unwrap();
        assert_eq!((status.tier, status.updates_until.as_deref()), (Some(Tier::Pro), Some("2028-01-10")));
        // Once it's been replaced, the month counts as used.
        let error = activate_for(&offline(), &db, REWARD_1, day("2026-12-01"), at("2026-12-12T10:00:00Z")).unwrap_err();
        assert!(error.to_string().contains("already been added"), "{error}");
    }

    #[test]
    fn signed_key_typos_are_refused_without_network() {
        let db = temp_db();
        let typo = format!("{}X", &PRO[..PRO.len() - 1]);
        let error = activate_for(&offline(), &db, &typo, day("2026-12-01"), at("2026-12-07T10:00:00Z")).unwrap_err();
        assert!(error.to_string().contains("isn't valid"), "{error}");
        assert!(load(&db).unwrap().is_none());
    }

    #[test]
    fn practice_keys_show_their_practice_and_seats() {
        let db = temp_db();
        let status = activate_for(&offline(), &db, PRACTICE_5, day("2026-12-01"), at("2026-12-07T10:00:00Z")).unwrap();
        assert_eq!((status.tier, status.seats), (Some(Tier::Pro), Some(5)));
        assert_eq!(status.licensed_to.as_deref(), Some("Praxis Müller & Partner"));
        // Read back from the database, as after a restart.
        let again = status_at(&db, day("2026-12-01"), day("2026-12-08")).unwrap();
        assert_eq!((again.seats, again.licensed_to.as_deref()), (Some(5), Some("Praxis Müller & Partner")));
        // A single-user key shows neither.
        let single = activate_for(&offline(), &temp_db(), PRO, day("2026-12-01"), at("2026-12-07T10:00:00Z")).unwrap();
        assert_eq!((single.seats, single.licensed_to), (None, None));
    }

    #[test]
    fn activation_links_carry_signed_keys() {
        assert_eq!(key_from_link(&format!("murmela://activate?key={PRO}")).as_deref(), Some(PRO));
    }
}
