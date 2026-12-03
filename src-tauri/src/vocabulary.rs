use std::collections::{HashMap, HashSet};
use std::path::Path;

use anyhow::{anyhow, Context, Result};
use chrono::Utc;
use rusqlite::{params, Connection, OptionalExtension};
use serde::{Deserialize, Serialize};
use strsim::jaro_winkler;
use unicode_normalization::UnicodeNormalization;
use uuid::Uuid;

use crate::app_state::AppState;
use crate::storage::open_connection_by_path;
use crate::asr::{TranscriptResult, TranscriptSegment};

const SINGLE_TOKEN_THRESHOLD: f64 = 0.965;
const MULTI_TOKEN_THRESHOLD: f64 = 0.94;
const MIN_FUZZY_LEAD: f64 = 0.04;
const MAX_TOKEN_SPAN: usize = 3;
pub const DICTIONARY_PROMPT_MAX_CHARS: usize = 1_500;
const DICTIONARY_PROMPT_PREFIX: &str =
    "Preserve these exact spellings only when spoken; never add them otherwise: ";

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VocabularyPrompt {
    pub text: String,
    pub terms: Vec<String>,
    pub included_count: usize,
    pub truncated_count: usize,
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum MatchMode {
    ExactOnly,
    ExactAndFuzzy,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct VocabularyAlias {
    pub id: String,
    pub alias: String,
    pub normalized_alias: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct VocabularyTerm {
    pub id: String,
    pub canonical: String,
    pub normalized_canonical: String,
    pub match_mode: MatchMode,
    pub is_builtin: bool,
    pub created_at: String,
    pub updated_at: String,
    pub aliases: Vec<VocabularyAlias>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CreateVocabularyTermInput {
    pub canonical: String,
    pub aliases: Vec<String>,
    pub match_mode: MatchMode,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct UpdateVocabularyTermInput {
    pub canonical: String,
    pub aliases: Vec<String>,
    pub match_mode: MatchMode,
}

struct PreparedTermInput {
    canonical: String,
    normalized_canonical: String,
    match_mode: MatchMode,
    aliases: Vec<(String, String)>,
}

struct MatchCandidate {
    canonical: String,
    normalized: String,
    source: MatchCandidateSource,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum MatchCandidateSource {
    Canonical,
    Alias,
}

#[derive(Default)]
struct VocabularyMatcher {
    exact: HashMap<(usize, String), String>,
    fuzzy: HashMap<usize, Vec<MatchCandidate>>,
    /// The user's own terms (not the built-ins) with "correct close matches"
    /// on, for the phonetic stage (plan E3).
    phonetic: Vec<PhoneticCandidate>,
}

/// A spelling of a user term, folded (lower case, no accents), joined and
/// word by word.
struct PhoneticCandidate {
    canonical: String,
    folded: String,
    words: Vec<String>,
    /// The language its letters give away (ü → de, é → fr, ñ → es), if any.
    script_language: Option<&'static str>,
}

/// "Weißgerber" is German, "déploiement" French, "Joaquín" Spanish: such a
/// term is not matched by sound in a dictation known to be in another
/// language ("deployment", "fourth" → "Fürth").
fn script_language(term: &str) -> Option<&'static str> {
    let lower = term.to_lowercase();
    if lower.contains(['ä', 'ö', 'ü', 'ß']) {
        Some("de")
    } else if lower.contains(['é', 'è', 'ê', 'ç', 'œ', 'à', 'ù', 'ë', 'ï', 'î', 'ô', 'û']) {
        Some("fr")
    } else if lower.contains(['ñ', 'í', 'ó', 'ú', 'á', '¿', '¡']) {
        Some("es")
    } else {
        None
    }
}

/// Endings that make an inflected form in a language: a heard word that is
/// the term plus one of these (or the other way round) is left alone.
fn inflection_endings(language: Option<&str>) -> &'static [&'static str] {
    match language.map(|code| code.split(['-', '_']).next().unwrap_or(code)) {
        Some("de") => &["e", "en", "n", "s", "es", "er", "em", "ern", "ens"],
        Some("fr") => &["s", "x", "e", "es"],
        Some("es") | Some("it") | Some("pt") => &["s", "es"],
        _ => &["s", "es", "ed", "ing", "er", "ers"],
    }
}

/// Phonetic stage (plan E3): cost = 0.55 × spelling distance + 0.45 × sound
/// distance, both Damerau-Levenshtein over the longer length. Accepted below
/// 0.19, when the runner-up is at least 0.04 behind and the first letters
/// agree.
const PHONETIC_SPELLING_WEIGHT: f64 = 0.55;
const PHONETIC_SOUND_WEIGHT: f64 = 0.45;
const PHONETIC_MAX_COST: f64 = 0.19;
const PHONETIC_MIN_LEAD: f64 = 0.04;
const PHONETIC_MIN_LETTERS: usize = 5;
/// At most this share of the letters may differ: "latency" is not "Latenz".
const PHONETIC_MAX_SPELLING: f64 = 0.25;

#[derive(Clone)]
struct TokenPart {
    raw: String,
    trailing_ws: String,
}

struct ParsedToken<'a> {
    prefix: &'a str,
    core: &'a str,
    suffix: &'a str,
}

#[derive(Debug, Clone, PartialEq)]
struct CorrectionDecision {
    original_span: String,
    replacement: String,
    strategy: CorrectionStrategy,
    score: Option<f64>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum CorrectionStrategy {
    ExactCanonical,
    ExactAlias,
    FuzzyAlias,
    Phonetic,
}

pub fn seed_builtin_terms(state: &AppState) -> Result<()> {
    let connection = open_connection(state)?;
    let seeds = builtin_term_specs();
    for seed in seeds {
        connection.execute(
            "INSERT OR IGNORE INTO custom_vocabulary_terms (id, canonical, normalized_canonical, match_mode, is_builtin, created_at, updated_at)
             VALUES (?1, ?2, ?3, ?4, 1, ?5, ?6)",
            params![
                seed.id,
                seed.canonical,
                normalize_for_match(seed.canonical),
                to_match_mode(MatchMode::ExactOnly),
                seed.created_at,
                seed.created_at,
            ],
        )?;
        connection.execute(
            "UPDATE custom_vocabulary_terms
             SET match_mode = ?1, updated_at = ?2
             WHERE id = ?3",
            params![
                to_match_mode(MatchMode::ExactOnly),
                seed.created_at,
                seed.id
            ],
        )?;

        for alias in seed.aliases {
            connection.execute(
                "INSERT OR IGNORE INTO custom_vocabulary_aliases (id, term_id, alias, normalized_alias)
                 VALUES (?1, ?2, ?3, ?4)",
                params![
                    alias_id(seed.id, alias),
                    seed.id,
                    alias,
                    normalize_for_match(alias),
                ],
            )?;
        }
    }
    Ok(())
}

pub fn list_vocabulary_terms(state: &AppState) -> Result<Vec<VocabularyTerm>> {
    list_vocabulary_terms_from_db_path(&state.db_path)
}

pub fn list_vocabulary_terms_from_db_path(db_path: &Path) -> Result<Vec<VocabularyTerm>> {
    let connection = open_connection_by_path(db_path)?;
    let mut statement = connection.prepare(
        "SELECT id, canonical, normalized_canonical, match_mode, is_builtin, created_at, updated_at
         FROM custom_vocabulary_terms
         ORDER BY is_builtin DESC, canonical COLLATE NOCASE ASC",
    )?;
    let rows = statement.query_map([], map_vocabulary_term_row)?;
    let mut terms = rows.collect::<std::result::Result<Vec<_>, _>>()?;
    for term in &mut terms {
        term.aliases = list_aliases_for_term(&connection, &term.id)?;
    }
    Ok(terms)
}

pub fn build_asr_prompt_from_db_path(db_path: &Path) -> Result<Option<VocabularyPrompt>> {
    let terms = list_vocabulary_terms_from_db_path(db_path)?;
    Ok(build_asr_prompt(&terms))
}

pub(crate) fn build_asr_prompt(terms: &[VocabularyTerm]) -> Option<VocabularyPrompt> {
    let mut ordered = terms.to_vec();
    ordered.sort_by(|left, right| {
        prompt_rank(left)
            .cmp(&prompt_rank(right))
            .then_with(|| right.updated_at.cmp(&left.updated_at))
            .then_with(|| {
                left.canonical
                    .to_lowercase()
                    .cmp(&right.canonical.to_lowercase())
            })
    });

    let mut seen = HashSet::new();
    let mut included = Vec::new();
    let mut text = DICTIONARY_PROMPT_PREFIX.to_string();
    let mut eligible_count = 0usize;
    for term in ordered {
        let canonical = term.canonical.nfkc().collect::<String>().trim().to_string();
        let normalized = normalize_for_match(&canonical);
        if canonical.is_empty() || normalized.is_empty() || !seen.insert(normalized) {
            continue;
        }
        eligible_count += 1;
        let encoded = serde_json::to_string(&canonical).ok()?;
        let separator = if included.is_empty() { "" } else { ", " };
        let candidate_chars =
            text.chars().count() + separator.chars().count() + encoded.chars().count();
        if candidate_chars > DICTIONARY_PROMPT_MAX_CHARS {
            continue;
        }
        text.push_str(separator);
        text.push_str(&encoded);
        included.push(canonical);
    }

    if included.is_empty() {
        return None;
    }
    Some(VocabularyPrompt {
        text,
        terms: included.clone(),
        included_count: included.len(),
        truncated_count: eligible_count.saturating_sub(included.len()),
    })
}

fn prompt_rank(term: &VocabularyTerm) -> u8 {
    if term.is_builtin {
        1
    } else {
        0
    }
}

pub fn create_vocabulary_term(
    state: &AppState,
    input: CreateVocabularyTermInput,
) -> Result<VocabularyTerm> {
    let prepared = prepare_term_input(input.canonical, input.aliases, input.match_mode)?;
    let connection = open_connection(state)?;
    create_term_with(&connection, prepared)
}

fn create_term_with(connection: &Connection, prepared: PreparedTermInput) -> Result<VocabularyTerm> {
    ensure_no_conflicts(connection, &prepared, None)?;

    let term_id = Uuid::new_v4().to_string();
    let created_at = Utc::now().to_rfc3339();
    let transaction = connection.unchecked_transaction()?;
    transaction.execute(
        "INSERT INTO custom_vocabulary_terms (id, canonical, normalized_canonical, match_mode, is_builtin, created_at, updated_at)
         VALUES (?1, ?2, ?3, ?4, 0, ?5, ?6)",
        params![
            &term_id,
            &prepared.canonical,
            &prepared.normalized_canonical,
            to_match_mode(prepared.match_mode),
            &created_at,
            &created_at,
        ],
    )?;

    for (alias, normalized_alias) in &prepared.aliases {
        transaction.execute(
            "INSERT INTO custom_vocabulary_aliases (id, term_id, alias, normalized_alias)
             VALUES (?1, ?2, ?3, ?4)",
            params![
                Uuid::new_v4().to_string(),
                &term_id,
                alias,
                normalized_alias
            ],
        )?;
    }

    transaction.commit()?;
    get_vocabulary_term_by_id(connection, &term_id)?
        .ok_or_else(|| anyhow!("created vocabulary term not found"))
}

pub fn update_vocabulary_term(
    state: &AppState,
    term_id: &str,
    input: UpdateVocabularyTermInput,
) -> Result<VocabularyTerm> {
    let prepared = prepare_term_input(input.canonical, input.aliases, input.match_mode)?;
    let connection = open_connection(state)?;
    update_term_with(&connection, term_id, prepared)
}

fn update_term_with(
    connection: &Connection,
    term_id: &str,
    prepared: PreparedTermInput,
) -> Result<VocabularyTerm> {
    let existing = get_vocabulary_term_by_id(connection, term_id)?
        .ok_or_else(|| anyhow!("VOCABULARY_NOT_FOUND: term {term_id} does not exist"))?;
    ensure_no_conflicts(connection, &prepared, Some(term_id))?;

    let updated_at = Utc::now().to_rfc3339();
    let transaction = connection.unchecked_transaction()?;
    transaction.execute(
        "UPDATE custom_vocabulary_terms
         SET canonical = ?1, normalized_canonical = ?2, match_mode = ?3, updated_at = ?4
         WHERE id = ?5",
        params![
            &prepared.canonical,
            &prepared.normalized_canonical,
            to_match_mode(prepared.match_mode),
            &updated_at,
            term_id,
        ],
    )?;
    transaction.execute(
        "DELETE FROM custom_vocabulary_aliases WHERE term_id = ?1",
        [term_id],
    )?;
    for (alias, normalized_alias) in &prepared.aliases {
        transaction.execute(
            "INSERT INTO custom_vocabulary_aliases (id, term_id, alias, normalized_alias)
             VALUES (?1, ?2, ?3, ?4)",
            params![Uuid::new_v4().to_string(), term_id, alias, normalized_alias],
        )?;
    }
    transaction.commit()?;

    let updated = get_vocabulary_term_by_id(connection, term_id)?
        .ok_or_else(|| anyhow!("updated vocabulary term not found"))?;
    Ok(VocabularyTerm {
        is_builtin: existing.is_builtin,
        ..updated
    })
}

/// "Always write it as …" (plan E5): `heard` is what a transcript says,
/// `wanted` how it should be written. One step:
/// - a term spelled `wanted` already exists → `heard` becomes another alias;
/// - otherwise a new term `wanted` with `heard` as its alias (close matches
///   on, like a term added by hand).
///
/// The usual conflict rules apply: a spelling already belonging to another
/// term is refused with `VOCABULARY_CONFLICT`.
pub fn learn_spelling(state: &AppState, heard: &str, wanted: &str) -> Result<VocabularyTerm> {
    let connection = open_connection(state)?;
    learn_spelling_with(&connection, heard, wanted)
}

fn learn_spelling_with(connection: &Connection, heard: &str, wanted: &str) -> Result<VocabularyTerm> {
    let wanted = wanted.trim();
    let heard = heard.trim();
    let normalized_wanted = normalize_for_match(wanted);
    if normalized_wanted.is_empty() {
        return Err(anyhow!("VOCABULARY_INVALID: type how it should be written"));
    }
    if heard.chars().count() > 80 || wanted.chars().count() > 80 {
        return Err(anyhow!("VOCABULARY_INVALID: choose a word or a short phrase"));
    }
    let existing: Option<String> = connection
        .query_row(
            "SELECT id FROM custom_vocabulary_terms WHERE normalized_canonical = ?1 LIMIT 1",
            [&normalized_wanted],
            |row| row.get(0),
        )
        .optional()?;
    match existing {
        Some(term_id) => {
            let term = get_vocabulary_term_by_id(connection, &term_id)?
                .ok_or_else(|| anyhow!("VOCABULARY_NOT_FOUND: term {term_id} does not exist"))?;
            let mut aliases: Vec<String> = term.aliases.iter().map(|alias| alias.alias.clone()).collect();
            aliases.push(heard.to_string());
            // Keeps the term's own spelling unless only its case differs:
            // then the user's casing wins ("murmela" → "Murmela").
            let prepared = prepare_term_input(wanted.to_string(), aliases, term.match_mode)?;
            update_term_with(connection, &term_id, prepared)
        }
        None => {
            let prepared = prepare_term_input(
                wanted.to_string(),
                vec![heard.to_string()],
                MatchMode::ExactAndFuzzy,
            )?;
            create_term_with(connection, prepared)
        }
    }
}

pub fn delete_vocabulary_term(state: &AppState, term_id: &str) -> Result<()> {
    let connection = open_connection(state)?;
    connection.execute(
        "DELETE FROM custom_vocabulary_terms WHERE id = ?1",
        [term_id],
    )?;
    Ok(())
}

pub fn correct_transcript_result(
    db_path: &Path,
    transcript: TranscriptResult,
) -> Result<TranscriptResult> {
    let terms = list_vocabulary_terms_from_db_path(db_path)?;
    correct_transcript_with_terms(&terms, transcript)
}

pub(crate) fn correct_transcript_with_terms(
    terms: &[VocabularyTerm],
    transcript: TranscriptResult,
) -> Result<TranscriptResult> {
    let mut segments = Vec::with_capacity(transcript.segments.len());
    let mut _correction_decisions = Vec::new();
    let matcher = if terms.is_empty() {
        None
    } else {
        Some(build_matcher(&terms))
    };

    // Whisper segments often split mid-sentence; only capitalize a segment's
    // first word when the previous segment ended a sentence.
    let mut sentence_start = true;
    for segment in transcript.segments {
        let language = Some(segment.language_code.as_str())
            .filter(|code| !code.is_empty() && *code != "und")
            .or_else(|| transcript.detected_languages.first().map(String::as_str));
        let (corrected_text, decisions) = matcher
            .as_ref()
            .map(|matcher| correct_segment_text_with_decisions(&segment.text, matcher, language))
            .unwrap_or_else(|| (segment.text.clone(), Vec::new()));
        let postprocessed_text = clean_punctuation_text_from(&corrected_text, sentence_start);
        if !postprocessed_text.is_empty() {
            sentence_start = ends_sentence(&postprocessed_text);
        }
        _correction_decisions.extend(decisions);
        segments.push(TranscriptSegment {
            text: postprocessed_text,
            ..segment
        });
    }

    let (plain_text, full_text, timestamped_text) = rebuild_transcript_text(&segments);

    Ok(TranscriptResult {
        plain_text,
        full_text,
        timestamped_text,
        segments,
        ..transcript
    })
}

fn rebuild_transcript_text(segments: &[TranscriptSegment]) -> (String, String, String) {
    let plain_text = clean_punctuation_text(
        &segments
            .iter()
            .map(|segment| segment.text.trim())
            .filter(|text| !text.is_empty())
            .collect::<Vec<_>>()
            .join(" "),
    );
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

    (plain_text.clone(), plain_text, timestamped_text)
}

fn ends_sentence(text: &str) -> bool {
    text.trim_end()
        .trim_end_matches(|ch: char| is_quote_mark(ch) || matches!(ch, ')' | ']' | '’' | '\''))
        .ends_with(['.', '!', '?', '…'])
}

fn clean_punctuation_text(input: &str) -> String {
    clean_punctuation_text_from(input, true)
}

fn clean_punctuation_text_from(input: &str, sentence_start: bool) -> String {
    let mut output = String::with_capacity(input.len());
    let mut pending_space = false;
    let mut chars = input.chars().peekable();

    while let Some(ch) = chars.next() {
        if ch.is_whitespace() {
            pending_space = !output.is_empty();
            continue;
        }

        if is_closing_punctuation(ch) {
            // Keep "10:30", "3.5", "1,5", "example.com" and "https://…" intact:
            // punctuation directly followed by a letter or digit is part of a
            // number, time, URL or abbreviation, so its spacing is preserved.
            let embedded = matches!(ch, '.' | ',' | ':')
                && output.chars().last().is_some_and(|prev| !prev.is_whitespace())
                && chars
                    .peek()
                    .is_some_and(|next| next.is_alphanumeric() || *next == '/');
            if embedded && !pending_space {
                output.push(ch);
                continue;
            }
            trim_trailing_spaces(&mut output);
            output.push(ch);
            // `„Komm!“` — a quote right after the punctuation closes it.
            pending_space = !chars.peek().is_some_and(|next| is_quote_mark(*next));
            continue;
        }

        if is_spacing_preserved_punctuation(ch) {
            // Quotes and dashes keep the spacing the transcript already has:
            // `sagte „Hallo“ und`, `He said "hi" and`, `this - not that`,
            // `state-of-the-art`.
            if pending_space && !output.is_empty() {
                output.push(' ');
            }
            output.push(ch);
            pending_space = false;
            continue;
        }

        if is_opening_punctuation(ch) {
            if pending_space && !output.is_empty() {
                output.push(' ');
            }
            output.push(ch);
            pending_space = false;
            continue;
        }

        if is_connector_punctuation(ch) {
            trim_trailing_spaces(&mut output);
            output.push(ch);
            while matches!(chars.peek(), Some(next) if next.is_whitespace()) {
                chars.next();
            }
            pending_space = false;
            continue;
        }

        if pending_space && !output.is_empty() && !ends_with_spacing_suppressed_char(&output) {
            output.push(' ');
        }

        output.push(ch);
        pending_space = false;
    }

    capitalize_sentences(output.trim(), sentence_start)
}

fn trim_trailing_spaces(output: &mut String) {
    while output.ends_with(' ') {
        output.pop();
    }
}

fn ends_with_spacing_suppressed_char(output: &str) -> bool {
    matches!(
        output.chars().last(),
        Some(' ' | '(' | '[' | '{' | '‘')
    )
}

fn is_closing_punctuation(ch: char) -> bool {
    matches!(
        ch,
        '.' | ',' | '!' | '?' | ';' | ':' | ')' | ']' | '}' | '%' | '…'
    )
}

fn is_opening_punctuation(ch: char) -> bool {
    matches!(ch, '(' | '[' | '{' | '‘')
}

fn is_connector_punctuation(ch: char) -> bool {
    matches!(ch, '\'' | '’' | '/')
}

fn is_quote_mark(ch: char) -> bool {
    matches!(ch, '"' | '“' | '”' | '„' | '«' | '»')
}

fn is_spacing_preserved_punctuation(ch: char) -> bool {
    is_quote_mark(ch) || matches!(ch, '-' | '–' | '—')
}

fn capitalize_sentences(input: &str, capitalize_first: bool) -> String {
    let chars: Vec<char> = input.chars().collect();
    let mut output = String::with_capacity(input.len());
    let mut capitalize_next = capitalize_first;

    for (index, &ch) in chars.iter().enumerate() {
        if capitalize_next && ch.is_alphabetic() {
            capitalize_next = false;
            // Keep deliberate mixed-case spellings ("iPhone", "eBay", "macOS").
            let word_has_inner_capital = chars[index + 1..]
                .iter()
                .take_while(|next| next.is_alphanumeric())
                .any(|next| next.is_uppercase());
            if word_has_inner_capital {
                output.push(ch);
            } else {
                output.extend(ch.to_uppercase());
            }
            continue;
        }

        output.push(ch);

        // Only a terminator followed by whitespace ends a sentence, so
        // "e.g.", "3.5" and "example.com" do not trigger capitals.
        if matches!(ch, '.' | '!' | '?')
            && chars.get(index + 1).is_none_or(|next| next.is_whitespace())
        {
            capitalize_next = true;
        } else if !ch.is_whitespace() && !matches!(ch, '"' | '”' | '“' | '„' | '«' | '\'' | '’') {
            capitalize_next = false;
        }
    }

    output
}

fn prepare_term_input(
    canonical: String,
    aliases: Vec<String>,
    match_mode: MatchMode,
) -> Result<PreparedTermInput> {
    let canonical = canonical.trim().to_string();
    if canonical.is_empty() {
        return Err(anyhow!(
            "VOCABULARY_INVALID: canonical term must not be empty"
        ));
    }
    let normalized_canonical = normalize_for_match(&canonical);
    if normalized_canonical.is_empty() {
        return Err(anyhow!(
            "VOCABULARY_INVALID: canonical term must contain letters or numbers"
        ));
    }

    let mut seen = HashSet::new();
    let mut prepared_aliases = Vec::new();
    for alias in aliases {
        let alias = alias.trim().to_string();
        if alias.is_empty() {
            continue;
        }
        let normalized_alias = normalize_for_match(&alias);
        if normalized_alias.is_empty() || normalized_alias == normalized_canonical {
            continue;
        }
        if seen.insert(normalized_alias.clone()) {
            prepared_aliases.push((alias, normalized_alias));
        }
    }

    Ok(PreparedTermInput {
        canonical,
        normalized_canonical,
        match_mode,
        aliases: prepared_aliases,
    })
}

fn ensure_no_conflicts(
    connection: &Connection,
    prepared: &PreparedTermInput,
    current_term_id: Option<&str>,
) -> Result<()> {
    let excluded = current_term_id.unwrap_or("");
    let mut candidates = prepared
        .aliases
        .iter()
        .map(|(_, normalized)| normalized.clone())
        .collect::<Vec<_>>();
    candidates.push(prepared.normalized_canonical.clone());

    for candidate in candidates {
        let canonical_conflict: Option<String> = connection
            .query_row(
                "SELECT canonical FROM custom_vocabulary_terms
                 WHERE normalized_canonical = ?1 AND id != ?2
                 LIMIT 1",
                params![&candidate, excluded],
                |row| row.get(0),
            )
            .optional()?;
        if let Some(conflict) = canonical_conflict {
            return Err(anyhow!(
                "VOCABULARY_CONFLICT: '{}' conflicts with existing term '{}'",
                candidate,
                conflict
            ));
        }

        let alias_conflict: Option<String> = connection
            .query_row(
                "SELECT alias FROM custom_vocabulary_aliases
                 WHERE normalized_alias = ?1 AND term_id != ?2
                 LIMIT 1",
                params![&candidate, excluded],
                |row| row.get(0),
            )
            .optional()?;
        if let Some(conflict) = alias_conflict {
            return Err(anyhow!(
                "VOCABULARY_CONFLICT: '{}' conflicts with existing alias '{}'",
                candidate,
                conflict
            ));
        }
    }

    Ok(())
}

fn build_matcher(terms: &[VocabularyTerm]) -> VocabularyMatcher {
    let mut matcher = VocabularyMatcher::default();
    for term in terms {
        let exact_variants = std::iter::once((
            term.normalized_canonical.clone(),
            MatchCandidateSource::Canonical,
        ))
        .chain(
            term.aliases
                .iter()
                .map(|alias| (alias.normalized_alias.clone(), MatchCandidateSource::Alias)),
        )
        .collect::<Vec<_>>();

        for (normalized, source) in exact_variants {
            if normalized.is_empty() {
                continue;
            }
            let token_count = normalized.split_whitespace().count();
            matcher
                .exact
                .entry((token_count, normalized.clone()))
                .or_insert_with(|| term.canonical.clone());

            // Terms with digits ("ISO 26262", "Paragraf 7") are matched by
            // sound only where the same digits were heard (`phonetic_match`).
            if !term.is_builtin && term.match_mode == MatchMode::ExactAndFuzzy {
                let words: Vec<String> = normalized.split_whitespace().map(crate::phonetic::fold).collect();
                let folded = words.concat();
                if folded.chars().count() >= PHONETIC_MIN_LETTERS {
                    matcher.phonetic.push(PhoneticCandidate {
                        canonical: term.canonical.clone(),
                        folded,
                        words,
                        script_language: script_language(&term.canonical),
                    });
                }
            }

            if source == MatchCandidateSource::Alias && term.match_mode == MatchMode::ExactAndFuzzy
            {
                matcher
                    .fuzzy
                    .entry(token_count)
                    .or_default()
                    .push(MatchCandidate {
                        canonical: term.canonical.clone(),
                        normalized,
                        source,
                    });
            }
        }
    }
    matcher
}

fn correct_segment_text_with_decisions(
    input: &str,
    matcher: &VocabularyMatcher,
    language: Option<&str>,
) -> (String, Vec<CorrectionDecision>) {
    let tokens = tokenize_with_whitespace(input);
    if tokens.is_empty() {
        return (input.to_string(), Vec::new());
    }

    let mut output = String::new();
    let mut decisions = Vec::new();
    let mut index = 0;
    while index < tokens.len() {
        let mut replacement: Option<(usize, String, CorrectionStrategy, Option<f64>)> = None;

        for span_len in (1..=MAX_TOKEN_SPAN).rev() {
            if index + span_len > tokens.len() {
                continue;
            }
            let normalized_span = normalize_span(&tokens[index..index + span_len]);
            if normalized_span.is_empty() {
                continue;
            }

            if let Some(canonical) = matcher.exact.get(&(span_len, normalized_span.clone())) {
                let strategy = if normalized_span == normalize_for_match(canonical) {
                    CorrectionStrategy::ExactCanonical
                } else {
                    CorrectionStrategy::ExactAlias
                };
                replacement = Some((span_len, canonical.clone(), strategy, None));
                break;
            }

            if let Some((canonical, score)) = fuzzy_match(&normalized_span, span_len, matcher) {
                replacement = Some((
                    span_len,
                    canonical,
                    CorrectionStrategy::FuzzyAlias,
                    Some(score),
                ));
                break;
            }
        }

        if replacement.is_none() && !matcher.phonetic.is_empty() {
            replacement = phonetic_match(&tokens[index..], matcher, language)
                .map(|(span_len, canonical, cost)| {
                    (span_len, canonical, CorrectionStrategy::Phonetic, Some(cost))
                });
        }

        if let Some((span_len, canonical, strategy, score)) = replacement {
            let first = parse_token_parts(&tokens[index].raw);
            let last = parse_token_parts(&tokens[index + span_len - 1].raw);
            output.push_str(first.prefix);
            output.push_str(&canonical);
            output.push_str(last.suffix);
            output.push_str(&tokens[index + span_len - 1].trailing_ws);
            decisions.push(CorrectionDecision {
                original_span: tokens[index..index + span_len]
                    .iter()
                    .map(|token| token.raw.as_str())
                    .collect::<Vec<_>>()
                    .join(" "),
                replacement: canonical,
                strategy,
                score,
            });
            index += span_len;
        } else {
            output.push_str(&tokens[index].raw);
            output.push_str(&tokens[index].trailing_ws);
            index += 1;
        }
    }

    (output, decisions)
}

fn fuzzy_match(
    normalized_span: &str,
    token_count: usize,
    matcher: &VocabularyMatcher,
) -> Option<(String, f64)> {
    let candidates = matcher.fuzzy.get(&token_count)?;
    if is_ambiguous_common_span(normalized_span) {
        return None;
    }
    let threshold = if token_count == 1 {
        SINGLE_TOKEN_THRESHOLD
    } else {
        MULTI_TOKEN_THRESHOLD
    };
    let span_len = normalized_span.chars().count() as i64;

    let mut best: Option<(&MatchCandidate, f64)> = None;
    let mut second_best: Option<f64> = None;
    for candidate in candidates {
        if candidate.source != MatchCandidateSource::Alias {
            continue;
        }
        let candidate_len = candidate.normalized.chars().count() as i64;
        if (candidate_len - span_len).abs() > 2 && candidate_len.max(span_len) > 0 {
            continue;
        }
        let score = jaro_winkler(normalized_span, &candidate.normalized);
        if score < threshold {
            continue;
        }
        match best {
            Some((_, best_score)) if score > best_score => {
                second_best = Some(best_score);
                best = Some((candidate, score));
            }
            Some((_, best_score))
                if second_best.is_none_or(|value| score > value) && score <= best_score =>
            {
                second_best = Some(score);
            }
            None => best = Some((candidate, score)),
            _ => {}
        }
    }

    let (candidate, score) = best?;
    if second_best.is_some_and(|value| (score - value) < MIN_FUZZY_LEAD) {
        return None;
    }

    Some((candidate.canonical.clone(), score))
}

/// The user term that the next one to three tokens most likely are, by
/// spelling and sound (plan E3): (tokens used, canonical, cost).
fn phonetic_match(
    tokens: &[TokenPart],
    matcher: &VocabularyMatcher,
    language: Option<&str>,
) -> Option<(usize, String, f64)> {
    // Best cost per canonical over every span length; the runner-up rule
    // compares different terms only.
    let mut best: HashMap<&str, (usize, f64)> = HashMap::new();
    for span_len in 1..=MAX_TOKEN_SPAN.min(tokens.len()) {
        let span = &tokens[..span_len];
        // Codes, addresses and paths are never respelled; numbers only into a
        // term with the same numbers ("Paragraph 7" → "Paragraf 7").
        if span
            .iter()
            .any(|token| token.raw.chars().any(|c| matches!(c, '@' | '/' | '`' | '\\')))
        {
            break;
        }
        let span_digits = digit_groups(&span.iter().map(|token| token.raw.as_str()).collect::<Vec<_>>().join(" "));
        let normalized = normalize_span(span);
        if normalized.is_empty() || is_ambiguous_common_span(&normalized) {
            continue;
        }
        let words: Vec<String> = normalized.split_whitespace().map(crate::phonetic::fold).collect();
        let folded = words.concat();
        let letters = folded.chars().count();
        if letters < PHONETIC_MIN_LETTERS {
            continue;
        }
        // An umlaut makes another German word ("nördlichen" is not
        // "Nordlicht"): a heard umlaut is only matched to a term that has one.
        let heard_umlaut = normalized.contains(['ä', 'ö', 'ü']);
        let key = crate::phonetic::key(&folded, language);
        let dictation_language = language.map(|code| code.split(['-', '_']).next().unwrap_or(code));
        for candidate in &matcher.phonetic {
            if candidate.folded.chars().next() != folded.chars().next() {
                continue;
            }
            if digit_groups(&candidate.canonical) != span_digits {
                continue;
            }
            // Only the accents differ ("Joaquin" for "Joaquín"): the same
            // letters, so the term's language does not matter.
            let same_letters = folded == candidate.folded;
            if heard_umlaut && !candidate.canonical.to_lowercase().contains(['ä', 'ö', 'ü']) {
                continue;
            }
            if let (Some(term_language), Some(spoken)) = (candidate.script_language, dictation_language) {
                if term_language != spoken && !same_letters {
                    continue;
                }
            }
            let name = is_name(&candidate.canonical);
            if !words_may_match(&words, &candidate.words, &folded, &candidate.folded, language, name) {
                continue;
            }
            let candidate_letters = candidate.folded.chars().count();
            if letters.abs_diff(candidate_letters) > 2.max(candidate_letters * 3 / 10) {
                continue;
            }
            let spelling = strsim::damerau_levenshtein(&folded, &candidate.folded) as f64
                / letters.max(candidate_letters) as f64;
            if spelling > PHONETIC_MAX_SPELLING {
                continue;
            }
            let candidate_key = crate::phonetic::key(&candidate.folded, language);
            let sound = strsim::damerau_levenshtein(&key, &candidate_key) as f64
                / key.chars().count().max(candidate_key.chars().count()).max(1) as f64;
            let cost = PHONETIC_SPELLING_WEIGHT * spelling + PHONETIC_SOUND_WEIGHT * sound;
            let entry = best.entry(candidate.canonical.as_str()).or_insert((span_len, f64::MAX));
            if cost < entry.1 {
                *entry = (span_len, cost);
            }
        }
    }
    let mut ranked: Vec<(&str, usize, f64)> = best
        .into_iter()
        .map(|(canonical, (span_len, cost))| (canonical, span_len, cost))
        .collect();
    ranked.sort_by(|a, b| a.2.total_cmp(&b.2));
    let &(canonical, span_len, cost) = ranked.first()?;
    if cost >= PHONETIC_MAX_COST {
        return None;
    }
    if ranked.get(1).is_some_and(|runner_up| runner_up.2 - cost < PHONETIC_MIN_LEAD) {
        return None;
    }
    // Already spelled as the term: nothing to do.
    if normalize_span(&tokens[..span_len]) == normalize_for_match(canonical) {
        return None;
    }
    Some((span_len, canonical.to_string(), cost))
}

/// Guards of the phonetic stage (plan E3, from the corpus run):
/// - a different number of words only when the letters are the same apart
///   from spaces and hyphens ("Termsheet" → "Term Sheet"), so a neighbouring
///   word is never swallowed ("die Due Diligence");
/// - word by word, at most half of each word's letters differ ("connection
///   per" is not "connection pool");
/// - a word that only differs by an inflection ending of the dictation's
///   language is not a mishearing ("error rates", "booking", "rebuts"), but
///   "Clark" can still become "Clarke" in English;
/// - in a name of several capitalised words (`name`), a word heard without
///   the term's ending is still that name when the other words match
///   ("Emily Clark" → "Emily Clarke" in German too); a heard word longer than
///   the term ("Release Branches") stays an inflection.
fn words_may_match(
    span: &[String],
    term: &[String],
    span_joined: &str,
    term_joined: &str,
    language: Option<&str>,
    name: bool,
) -> bool {
    if span_joined == term_joined {
        return true;
    }
    if span.len() != term.len() {
        return false;
    }
    let others_match = |index: usize| span.iter().zip(term).enumerate().all(|(other, (a, b))| other == index || a == b);
    span.iter().zip(term).enumerate().all(|(index, (heard, wanted))| {
        if heard == wanted {
            return true;
        }
        let (shorter, longer) = if heard.len() <= wanted.len() { (heard, wanted) } else { (wanted, heard) };
        if let Some(ending) = longer.strip_prefix(shorter.as_str()) {
            let name_without_ending = name && span.len() > 1 && heard == shorter && others_match(index);
            if inflection_endings(language).contains(&ending) && !name_without_ending {
                return false;
            }
        }
        let distance = strsim::damerau_levenshtein(heard, wanted);
        distance * 2 <= wanted.chars().count().max(heard.chars().count())
    })
}

/// Dictionary terms that a second transcript of the same dictation got and
/// `primary` missed, put into `primary` (plan: vocabulary for the final text).
///
/// Live dictation's final text is Cohere's, which knows no vocabulary, while
/// Parakeet's text of the same audio sometimes has a term Cohere misheard
/// ("EBITDA-Marge" against "EBDR-Marge"). Both are corrected with the user's
/// terms, lined up word by word, and where the second has a whole term
/// between two words both agree on, and the first has at most a few other
/// words there, the first takes the term. Returns the text and the terms
/// taken.
pub fn rescue_terms(
    primary: &str,
    secondary: &str,
    terms: &[VocabularyTerm],
    language: Option<&str>,
) -> (String, Vec<String>) {
    if terms.is_empty() || secondary.trim().is_empty() {
        return (primary.to_string(), Vec::new());
    }
    let matcher = build_matcher(terms);
    let (first, _) = correct_segment_text_with_decisions(primary, &matcher, language);
    let (second, _) = correct_segment_text_with_decisions(secondary, &matcher, language);
    let first_tokens = tokenize_with_whitespace(&first);
    let second_tokens = tokenize_with_whitespace(&second);
    let key = |token: &TokenPart| normalize_for_match(&token.raw);
    let first_keys: Vec<String> = first_tokens.iter().map(key).collect();
    let second_keys: Vec<String> = second_tokens.iter().map(key).collect();
    let pairs = aligned_pairs(&first_keys, &second_keys);

    let term_keys: Vec<(String, Vec<String>)> = terms
        .iter()
        .filter(|term| !term.is_builtin)
        .map(|term| {
            let words = normalize_for_match(&term.canonical).split_whitespace().map(String::from).collect();
            (term.canonical.clone(), words)
        })
        .filter(|(_, words): &(String, Vec<String>)| !words.is_empty())
        .collect();
    let holds = |keys: &[String], words: &[String]| keys.windows(words.len()).any(|window| window == words);

    // (first range, second range, term), left to right, not overlapping.
    let mut rescues: Vec<(std::ops::Range<usize>, std::ops::Range<usize>, String)> = Vec::new();
    for (canonical, words) in &term_keys {
        let mut start = 0;
        while start + words.len() <= second_keys.len() {
            if second_keys[start..start + words.len()] != words[..] {
                start += 1;
                continue;
            }
            let end = start + words.len();
            start = end;
            // The nearest agreed words around the term (or the text's ends).
            let before = pairs.iter().rev().find(|(_, j)| *j < end - words.len()).copied();
            let after = pairs.iter().find(|(_, j)| *j >= end).copied();
            let first_range = before.map_or(0, |(i, _)| i + 1)..after.map_or(first_keys.len(), |(i, _)| i);
            let second_range = before.map_or(0, |(_, j)| j + 1)..after.map_or(second_keys.len(), |(_, j)| j);
            if first_range.start > first_range.end
                || second_range.len() > words.len() + RESCUE_EXTRA_WORDS
                || first_range.len() > words.len() + RESCUE_EXTRA_WORDS
                || holds(&first_keys[first_range.clone()], words)
                || rescues.iter().any(|(taken, _, _)| taken.start < first_range.end && first_range.start < taken.end)
            {
                continue;
            }
            rescues.push((first_range, second_range, canonical.clone()));
        }
    }
    if rescues.is_empty() {
        return (first, Vec::new());
    }
    rescues.sort_by_key(|(range, _, _)| range.start);
    let mut out = String::new();
    let mut index = 0;
    let mut taken = Vec::new();
    for (first_range, second_range, canonical) in rescues {
        for token in &first_tokens[index..first_range.start] {
            out.push_str(&token.raw);
            out.push_str(&token.trailing_ws);
        }
        let words: Vec<&str> = second_tokens[second_range.clone()].iter().map(|token| token.raw.as_str()).collect();
        out.push_str(&words.join(" "));
        let gap = first_range
            .end
            .checked_sub(1)
            .filter(|last| *last >= first_range.start)
            .map(|last| first_tokens[last].trailing_ws.as_str())
            .or_else(|| second_range.end.checked_sub(1).map(|last| second_tokens[last].trailing_ws.as_str()))
            .unwrap_or(" ");
        out.push_str(if gap.is_empty() && first_range.end < first_tokens.len() { " " } else { gap });
        index = first_range.end;
        taken.push(canonical);
    }
    for token in &first_tokens[index..] {
        out.push_str(&token.raw);
        out.push_str(&token.trailing_ws);
    }
    (out.trim_end().to_string(), taken)
}

/// At most this many words beyond the term itself on either side of a rescue.
const RESCUE_EXTRA_WORDS: usize = 2;

/// Word pairs (first index, second index) of a longest common subsequence.
fn aligned_pairs(first: &[String], second: &[String]) -> Vec<(usize, usize)> {
    let (n, m) = (first.len(), second.len());
    let mut table = vec![vec![0u32; m + 1]; n + 1];
    for i in (0..n).rev() {
        for j in (0..m).rev() {
            table[i][j] = if first[i] == second[j] && !first[i].is_empty() {
                table[i + 1][j + 1] + 1
            } else {
                table[i + 1][j].max(table[i][j + 1])
            };
        }
    }
    let (mut i, mut j, mut pairs) = (0, 0, Vec::new());
    while i < n && j < m {
        if first[i] == second[j] && !first[i].is_empty() {
            pairs.push((i, j));
            i += 1;
            j += 1;
        } else if table[i + 1][j] >= table[i][j + 1] {
            i += 1;
        } else {
            j += 1;
        }
    }
    pairs
}

/// The numbers in `text`, in order ("Paragraf 7" → ["7"]).
fn digit_groups(text: &str) -> Vec<String> {
    text.split(|c: char| !c.is_ascii_digit())
        .filter(|group| !group.is_empty())
        .map(String::from)
        .collect()
}

/// A name: several words, each starting with a capital ("Emily Clarke",
/// "Joaquín Herrera"), not a single German noun.
fn is_name(term: &str) -> bool {
    let words: Vec<&str> = term.split_whitespace().collect();
    words.len() > 1 && words.iter().all(|word| word.chars().next().is_some_and(char::is_uppercase))
}

fn tokenize_with_whitespace(input: &str) -> Vec<TokenPart> {
    let mut tokens = Vec::new();
    let mut chars = input.char_indices().peekable();
    while let Some((start, ch)) = chars.peek().copied() {
        if ch.is_whitespace() {
            chars.next();
            continue;
        }

        let token_start = start;
        let mut token_end = input.len();
        while let Some((idx, value)) = chars.peek().copied() {
            if value.is_whitespace() {
                token_end = idx;
                break;
            }
            chars.next();
        }

        let mut ws_end = token_end;
        while let Some((idx, value)) = chars.peek().copied() {
            if !value.is_whitespace() {
                break;
            }
            chars.next();
            ws_end = idx + value.len_utf8();
        }

        tokens.push(TokenPart {
            raw: input[token_start..token_end].to_string(),
            trailing_ws: input[token_end..ws_end].to_string(),
        });
    }
    tokens
}

fn normalize_span(tokens: &[TokenPart]) -> String {
    tokens
        .iter()
        .filter_map(|token| {
            let parsed = parse_token_parts(&token.raw);
            let normalized = normalize_for_match(parsed.core);
            if normalized.is_empty() {
                None
            } else {
                Some(normalized)
            }
        })
        .collect::<Vec<_>>()
        .join(" ")
}

fn parse_token_parts(raw: &str) -> ParsedToken<'_> {
    let mut start = 0;
    let mut end = raw.len();
    let indices = raw.char_indices().collect::<Vec<_>>();

    for (idx, ch) in &indices {
        if ch.is_alphanumeric() {
            start = *idx;
            break;
        }
        start = idx + ch.len_utf8();
    }

    for (idx, ch) in indices.iter().rev() {
        if ch.is_alphanumeric() {
            end = idx + ch.len_utf8();
            break;
        }
        end = *idx;
    }

    if start >= end || start >= raw.len() {
        return ParsedToken {
            prefix: "",
            core: raw,
            suffix: "",
        };
    }

    ParsedToken {
        prefix: &raw[..start],
        core: &raw[start..end],
        suffix: &raw[end..],
    }
}

pub fn normalize_for_match(input: &str) -> String {
    input
        .split_whitespace()
        .map(|part| {
            part.chars()
                .filter(|ch| ch.is_alphanumeric())
                .flat_map(|ch| ch.to_lowercase())
                .collect::<String>()
        })
        .filter(|part| !part.is_empty())
        .collect::<Vec<_>>()
        .join(" ")
}

fn is_ambiguous_common_span(normalized_span: &str) -> bool {
    let tokens = normalized_span.split_whitespace().collect::<Vec<_>>();
    if tokens.is_empty() {
        return true;
    }

    if tokens.len() == 1 {
        return tokens[0].chars().count() <= 4 || is_common_function_word(tokens[0]);
    }

    tokens.iter().all(|token| is_common_function_word(token))
}

fn is_common_function_word(token: &str) -> bool {
    matches!(
        token,
        "a" | "an"
            | "and"
            | "are"
            | "as"
            | "at"
            | "be"
            | "but"
            | "by"
            | "for"
            | "from"
            | "he"
            | "her"
            | "him"
            | "his"
            | "i"
            | "if"
            | "in"
            | "into"
            | "is"
            | "it"
            | "its"
            | "me"
            | "my"
            | "not"
            | "of"
            | "on"
            | "or"
            | "our"
            | "she"
            | "that"
            | "the"
            | "their"
            | "them"
            | "there"
            | "they"
            | "this"
            | "to"
            | "too"
            | "up"
            | "us"
            | "use"
            | "we"
            | "you"
            | "your"
    )
}

fn list_aliases_for_term(connection: &Connection, term_id: &str) -> Result<Vec<VocabularyAlias>> {
    let mut statement = connection.prepare(
        "SELECT id, alias, normalized_alias
         FROM custom_vocabulary_aliases
         WHERE term_id = ?1
         ORDER BY alias COLLATE NOCASE ASC",
    )?;
    let rows = statement.query_map([term_id], |row| {
        Ok(VocabularyAlias {
            id: row.get("id")?,
            alias: row.get("alias")?,
            normalized_alias: row.get("normalized_alias")?,
        })
    })?;
    rows.collect::<std::result::Result<Vec<_>, _>>()
        .context("failed to read vocabulary aliases")
}

fn get_vocabulary_term_by_id(
    connection: &Connection,
    term_id: &str,
) -> Result<Option<VocabularyTerm>> {
    let term = connection
        .query_row(
            "SELECT id, canonical, normalized_canonical, match_mode, is_builtin, created_at, updated_at
             FROM custom_vocabulary_terms
             WHERE id = ?1",
            [term_id],
            map_vocabulary_term_row,
        )
        .optional()?;

    if let Some(mut term) = term {
        term.aliases = list_aliases_for_term(connection, term_id)?;
        Ok(Some(term))
    } else {
        Ok(None)
    }
}

fn map_vocabulary_term_row(row: &rusqlite::Row<'_>) -> rusqlite::Result<VocabularyTerm> {
    Ok(VocabularyTerm {
        id: row.get("id")?,
        canonical: row.get("canonical")?,
        normalized_canonical: row.get("normalized_canonical")?,
        match_mode: parse_match_mode(row.get("match_mode")?)?,
        is_builtin: row.get("is_builtin")?,
        created_at: row.get("created_at")?,
        updated_at: row.get("updated_at")?,
        aliases: Vec::new(),
    })
}

fn parse_match_mode(value: String) -> rusqlite::Result<MatchMode> {
    match value.as_str() {
        "exact_only" => Ok(MatchMode::ExactOnly),
        "exact_and_fuzzy" => Ok(MatchMode::ExactAndFuzzy),
        _ => Err(rusqlite::Error::InvalidQuery),
    }
}

fn to_match_mode(value: MatchMode) -> &'static str {
    match value {
        MatchMode::ExactOnly => "exact_only",
        MatchMode::ExactAndFuzzy => "exact_and_fuzzy",
    }
}

fn open_connection(state: &AppState) -> Result<Connection> {
    open_connection_by_path(&state.db_path)
}

fn alias_id(term_id: &str, alias: &str) -> String {
    format!("{term_id}-{}", normalize_for_match(alias).replace(' ', "-"))
}

struct BuiltinSeedSpec<'a> {
    id: &'a str,
    canonical: &'a str,
    aliases: &'a [&'a str],
    created_at: &'a str,
}

fn builtin_term_specs() -> &'static [BuiltinSeedSpec<'static>] {
    &[
        BuiltinSeedSpec {
            id: "builtin-linkedin",
            canonical: "LinkedIn",
            aliases: &["linked in", "linken"],
            created_at: "2026-03-14T00:00:00Z",
        },
        BuiltinSeedSpec {
            id: "builtin-github",
            canonical: "GitHub",
            aliases: &["git hub"],
            created_at: "2026-03-14T00:00:00Z",
        },
        BuiltinSeedSpec {
            id: "builtin-openai",
            canonical: "OpenAI",
            aliases: &["open ai"],
            created_at: "2026-03-14T00:00:00Z",
        },
        BuiltinSeedSpec {
            id: "builtin-chatgpt",
            canonical: "ChatGPT",
            aliases: &["chat gpt"],
            created_at: "2026-03-14T00:00:00Z",
        },
        BuiltinSeedSpec {
            id: "builtin-whatsapp",
            canonical: "WhatsApp",
            aliases: &[],
            created_at: "2026-03-14T00:00:00Z",
        },
        BuiltinSeedSpec {
            id: "builtin-youtube",
            canonical: "YouTube",
            aliases: &["you tube"],
            created_at: "2026-03-14T00:00:00Z",
        },
    ]
}

#[cfg(test)]
mod tests {
    use super::*;

    fn make_term(
        canonical: &str,
        aliases: &[&str],
        match_mode: MatchMode,
        is_builtin: bool,
    ) -> VocabularyTerm {
        VocabularyTerm {
            id: canonical.to_string(),
            canonical: canonical.to_string(),
            normalized_canonical: normalize_for_match(canonical),
            match_mode,
            is_builtin,
            created_at: "2026-03-30T00:00:00Z".to_string(),
            updated_at: "2026-03-30T00:00:00Z".to_string(),
            aliases: aliases
                .iter()
                .map(|alias| VocabularyAlias {
                    id: format!("{canonical}-{alias}"),
                    alias: (*alias).to_string(),
                    normalized_alias: normalize_for_match(alias),
                })
                .collect(),
        }
    }

    #[test]
    fn exact_builtin_alias_still_corrects() {
        let matcher = build_matcher(&[make_term(
            "YouTube",
            &["you tube"],
            MatchMode::ExactOnly,
            true,
        )]);
        let (corrected, decisions) = correct_segment_text_with_decisions("you tube", &matcher, None);
        assert_eq!(corrected, "YouTube");
        assert_eq!(decisions.len(), 1);
        assert_eq!(decisions[0].strategy, CorrectionStrategy::ExactAlias);
    }

    #[test]
    fn builtin_term_does_not_fuzzy_match_common_phrase() {
        let matcher = build_matcher(&[make_term(
            "YouTube",
            &["you tube"],
            MatchMode::ExactOnly,
            true,
        )]);
        let (corrected, decisions) =
            correct_segment_text_with_decisions("I want you to use it", &matcher, None);
        assert_eq!(corrected, "I want you to use it");
        assert!(decisions.is_empty());
    }

    #[test]
    fn custom_alias_can_fuzzy_match_when_enabled() {
        let matcher = build_matcher(&[make_term(
            "CloudOpus",
            &["cloud oppus"],
            MatchMode::ExactAndFuzzy,
            false,
        )]);
        let (corrected, decisions) = correct_segment_text_with_decisions("cloud opus", &matcher, None);
        assert_eq!(corrected, "CloudOpus");
        assert_eq!(decisions.len(), 1);
        assert_eq!(decisions[0].strategy, CorrectionStrategy::FuzzyAlias);
        assert!(decisions[0].score.is_some());
    }

    #[test]
    fn custom_term_in_exact_only_mode_skips_fuzzy_match() {
        let matcher = build_matcher(&[make_term(
            "Obsidian",
            &["obsidyen"],
            MatchMode::ExactOnly,
            false,
        )]);
        let (corrected, decisions) = correct_segment_text_with_decisions("obsidion", &matcher, None);
        assert_eq!(corrected, "obsidion");
        assert!(decisions.is_empty());
    }

    #[test]
    fn ambiguous_common_words_do_not_fuzzy_match() {
        let matcher = build_matcher(&[make_term(
            "YouTube",
            &["you toob"],
            MatchMode::ExactAndFuzzy,
            false,
        )]);
        let (corrected, decisions) =
            correct_segment_text_with_decisions("I want you to use only cloud opus 4.6", &matcher, None);
        assert_eq!(corrected, "I want you to use only cloud opus 4.6");
        assert!(decisions.is_empty());
    }

    fn user_terms(canonicals: &[&str]) -> Vec<VocabularyTerm> {
        canonicals
            .iter()
            .map(|canonical| make_term(canonical, &[], MatchMode::ExactAndFuzzy, false))
            .collect()
    }

    /// Term rescue on a corpus: `RESCUE_TERMS` (one term per line),
    /// `RESCUE_IN` (JSON lines {key, primary, secondary, language}),
    /// `RESCUE_OUT` (JSON lines {key, text, rescued}).
    #[test]
    #[ignore]
    fn rescue_terms_on_a_corpus() {
        let terms: Vec<VocabularyTerm> = std::fs::read_to_string(std::env::var("RESCUE_TERMS").unwrap())
            .unwrap()
            .lines()
            .filter(|line| !line.trim().is_empty())
            .map(|line| make_term(line.trim(), &[], MatchMode::ExactAndFuzzy, false))
            .collect();
        let mut out = String::new();
        for line in std::fs::read_to_string(std::env::var("RESCUE_IN").unwrap()).unwrap().lines() {
            let item: serde_json::Value = serde_json::from_str(line).unwrap();
            let (text, rescued) = rescue_terms(
                item["primary"].as_str().unwrap_or_default(),
                item["secondary"].as_str().unwrap_or_default(),
                &terms,
                item["language"].as_str(),
            );
            out.push_str(&serde_json::json!({"key": item["key"], "text": text, "rescued": rescued}).to_string());
            out.push('\n');
        }
        std::fs::write(std::env::var("RESCUE_OUT").unwrap(), out).unwrap();
    }

    #[test]
    fn a_term_only_the_live_text_got_is_taken_into_the_final_text() {
        let terms = vec![
            make_term("EBITDA-Marge", &[], MatchMode::ExactAndFuzzy, false),
            make_term("Siobhan Gallagher", &[], MatchMode::ExactAndFuzzy, false),
        ];
        let (text, rescued) = rescue_terms(
            "Aber die EBDR-Marge liegt mit 8,5% nur unter unserem Ziel.",
            "aber die EBITDA-Marge liegt mit 8,5 Prozent noch unter unserem Ziel",
            &terms,
            Some("de"),
        );
        assert_eq!(text, "Aber die EBITDA-Marge liegt mit 8,5% nur unter unserem Ziel.");
        assert_eq!(rescued, ["EBITDA-Marge"]);
        let (text, _) = rescue_terms(
            "Please loop in Silvan Gallagher and the procurement team.",
            "Please loop in Siobhan Gallagher and the procurement team.",
            &terms,
            Some("en"),
        );
        assert_eq!(text, "Please loop in Siobhan Gallagher and the procurement team.");
    }

    #[test]
    fn a_rescue_needs_agreeing_words_around_it_and_little_to_replace() {
        let terms = vec![make_term("EBITDA", &[], MatchMode::ExactAndFuzzy, false)];
        // Already there: nothing changes.
        let (text, rescued) = rescue_terms("Revenue and EBITDA grew.", "Revenue and EBITDA grew.", &terms, Some("en"));
        assert_eq!((text.as_str(), rescued.len()), ("Revenue and EBITDA grew.", 0));
        // Too much differs around it: the final text stays.
        let (text, rescued) = rescue_terms(
            "The board wants a forecast with a bit of a free cash flow.",
            "The board wants a forecast with EBITDA, free cash flow.",
            &terms,
            Some("en"),
        );
        assert_eq!(rescued.len(), 0, "{text}");
        // No terms: untouched.
        assert_eq!(rescue_terms("Hallo.", "Hallo EBITDA.", &[], Some("de")).0, "Hallo.");
    }

    /// Near misses from Cohere's final text (plan: vocabulary for the final
    /// text), and the guards that must still hold.
    #[test]
    fn near_misses_of_names_numbers_and_accents_are_fixed() {
        let terms: Vec<VocabularyTerm> = ["Joaquín Herrera", "Emily Clarke", "Paragraf 7", "Release Branch", "ISO 26262"]
            .iter()
            .map(|term| make_term(term, &[], MatchMode::ExactAndFuzzy, false))
            .collect();
        let fix = |text: &str, language: &str| correct_segment_text_with_decisions(text, &build_matcher(&terms), Some(language)).0;
        // Only the accent differs, in an English dictation.
        assert_eq!(fix("Loop in Joaquin Herrera today.", "en"), "Loop in Joaquín Herrera today.");
        // A name heard without its ending, in a German dictation.
        assert_eq!(fix("Lade Emily Clark zum Kick-off ein.", "de"), "Lade Emily Clarke zum Kick-off ein.");
        // A term with a number, where the same number was heard.
        assert_eq!(fix("Bitte prüfe Paragraph 7 zur Haftung.", "de"), "Bitte prüfe Paragraf 7 zur Haftung.");
        // Another number is not the term.
        assert_eq!(fix("Bitte prüfe Paragraph 8 zur Haftung.", "de"), "Bitte prüfe Paragraph 8 zur Haftung.");
        assert_eq!(fix("Das gilt nach ISO 26263.", "de"), "Das gilt nach ISO 26263.");
        // A plural is still not made singular.
        assert_eq!(fix("Wir mergen beide Release Branches.", "de"), "Wir mergen beide Release Branches.");
    }

    fn phonetic(text: &str, terms: &[VocabularyTerm], language: &str) -> String {
        correct_segment_text_with_decisions(text, &build_matcher(terms), Some(language)).0
    }

    /// Misses from the owner's recordings (plan E3): the engines' spellings
    /// of terms in the corpus.
    /// Corrects transcripts with and without the phonetic stage, for the
    /// plan E3 measurement: `E3_TERMS` (one term per line, all user terms),
    /// `E3_IN` (JSON lines {key, text, language}), `E3_OUT`.
    /// `cargo test --lib phonetic_stage_on_a_corpus -- --ignored`.
    #[test]
    #[ignore]
    fn phonetic_stage_on_a_corpus() {
        let terms: Vec<VocabularyTerm> = std::fs::read_to_string(std::env::var("E3_TERMS").unwrap())
            .unwrap()
            .lines()
            .filter(|line| !line.trim().is_empty())
            .map(|line| make_term(line.trim(), &[], MatchMode::ExactAndFuzzy, false))
            .collect();
        let with = build_matcher(&terms);
        let mut without = build_matcher(&terms);
        without.phonetic.clear();
        let mut out = String::new();
        for line in std::fs::read_to_string(std::env::var("E3_IN").unwrap()).unwrap().lines() {
            let item: serde_json::Value = serde_json::from_str(line).unwrap();
            let text = item["text"].as_str().unwrap_or_default();
            let language = item["language"].as_str();
            let (plain, _) = correct_segment_text_with_decisions(text, &without, language);
            let (phonetic, decisions) = correct_segment_text_with_decisions(text, &with, language);
            let changes: Vec<String> = decisions
                .iter()
                .filter(|decision| decision.strategy == CorrectionStrategy::Phonetic)
                .map(|decision| format!("{} -> {} ({:.3})", decision.original_span, decision.replacement, decision.score.unwrap_or(0.0)))
                .collect();
            out.push_str(&serde_json::json!({"key": item["key"], "plain": plain, "phonetic": phonetic, "changes": changes}).to_string());
            out.push('\n');
        }
        std::fs::write(std::env::var("E3_OUT").unwrap(), out).unwrap();
    }

    fn learning_db() -> (std::path::PathBuf, Connection) {
        let path = std::env::temp_dir().join(format!("murmela-learn-{}.sqlite", Uuid::new_v4()));
        let connection = open_connection_by_path(&path).unwrap();
        crate::storage::ensure_schema(&connection).unwrap();
        (path, connection)
    }

    #[test]
    fn learning_a_spelling_creates_a_term_and_then_adds_aliases() {
        let (path, connection) = learning_db();
        let term = learn_spelling_with(&connection, "Weisgerber", "Weißgerber").unwrap();
        assert_eq!(term.canonical, "Weißgerber");
        assert_eq!(term.match_mode, MatchMode::ExactAndFuzzy);
        assert_eq!(term.aliases.iter().map(|a| a.alias.as_str()).collect::<Vec<_>>(), ["Weisgerber"]);
        // A second heard spelling joins the same term.
        let term = learn_spelling_with(&connection, "Weißgerba", " weißgerber ").unwrap();
        let mut aliases: Vec<&str> = term.aliases.iter().map(|a| a.alias.as_str()).collect();
        aliases.sort();
        assert_eq!(aliases, ["Weisgerber", "Weißgerba"]);
        // The same heard spelling twice changes nothing.
        let again = learn_spelling_with(&connection, "Weisgerber", "Weißgerber").unwrap();
        assert_eq!(again.aliases.len(), 2);
        // And the next transcript is corrected.
        let terms = list_vocabulary_terms_from_db_path(&path).unwrap();
        let matcher = build_matcher(&terms);
        assert_eq!(correct_segment_text_with_decisions("Frau Weisgerber kommt", &matcher, Some("de")).0, "Frau Weißgerber kommt");
        drop(connection);
        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn learning_only_a_new_case_or_a_conflict_is_handled() {
        let (path, connection) = learning_db();
        let term = learn_spelling_with(&connection, "murmela", "Murmela").unwrap();
        assert_eq!(term.canonical, "Murmela");
        assert!(term.aliases.is_empty(), "a case change needs no alias");
        learn_spelling_with(&connection, "Nordlich", "Nordlicht").unwrap();
        // "Nordlich" already belongs to Nordlicht.
        let error = learn_spelling_with(&connection, "Nordlich", "Nordland").unwrap_err();
        assert!(error.to_string().starts_with("VOCABULARY_CONFLICT"), "{error}");
        assert!(learn_spelling_with(&connection, "x", " ").is_err());
        drop(connection);
        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn misheard_user_terms_are_respelled() {
        let terms = user_terms(&[
            "Weißgerber",
            "Perzentil",
            "Lefèvre",
            "Joaquín Herrera",
            "Siobhan Gallagher",
            "Özdemir",
            "Emily Clarke",
            "Term Sheet",
            "Release-Branch",
            "Spritzgussserie",
        ]);
        assert_eq!(phonetic("Frau Dr. Weisgerber rechnet", &terms, "de"), "Frau Dr. Weißgerber rechnet");
        // A German-spelled name is not forced into an English dictation.
        assert_eq!(phonetic("ask Weisgerber", &terms, "en"), "ask Weisgerber");
        assert_eq!(phonetic("Frau Weissgerber.", &terms, "de"), "Frau Weißgerber.");
        assert_eq!(phonetic("das 95. percentil liegt", &terms, "de"), "das 95. Perzentil liegt");
        assert_eq!(phonetic("Madame Lefebvre a dit", &terms, "fr"), "Madame Lefèvre a dit");
        assert_eq!(phonetic("con Joaquin Herrera hoy", &terms, "es"), "con Joaquín Herrera hoy");
        assert_eq!(phonetic("ask Sioban Gallagher about", &terms, "en"), "ask Siobhan Gallagher about");
        // 2 of 7 letters differ: past the 25 % cap that keeps "latency" from
        // becoming "Latenz". A known limit; an alias catches it.
        assert_eq!(phonetic("Herr Östemir kommt", &terms, "de"), "Herr Östemir kommt");
        assert_eq!(phonetic("from Emily Clark today", &terms, "en"), "from Emily Clarke today");
        assert_eq!(phonetic("das Termsheet unterschreiben", &terms, "de"), "das Term Sheet unterschreiben");
        // "Branche" is "Branch" plus a German ending, and a German word of its
        // own: left alone.
        assert_eq!(phonetic("auf den Release Branche", &terms, "de"), "auf den Release Branche");
        assert_eq!(phonetic("auf den Release Branch", &terms, "de"), "auf den Release-Branch");
        assert_eq!(phonetic("die Spritzkursserie startet", &terms, "de"), "die Spritzgussserie startet");
    }

    #[test]
    fn ordinary_words_near_user_terms_stay() {
        let terms = user_terms(&[
            "Weißgerber", "Priya", "Perzentil", "Lenkungskreis", "Herrera", "déploiement", "Fürth",
            "Latenz", "error rate", "booking", "Due Diligence", "connection pool", "Paragraf 7", "Nordlicht",
        ]);
        // Found by the corpus run (plan E3).
        for (text, language) in [
            ("the deployment failed", "en"),
            ("Fourth, the budget", "en"),
            ("the fourth quarter", "en"),
            ("p99 latency rose", "en"),
            ("error rates went up", "en"),
            ("all bookings", "en"),
            ("die Due Diligence läuft", "de"),
            ("connection per second", "en"),
            ("siehe Paragraph sieben", "de"),
            // FLEURS, held out from tuning: the only false match in 31,009 words.
            ("im nördlichen Teil", "de"),
        ] {
            assert_eq!(phonetic(text, &terms, language), text, "{text}");
        }
        for text in [
            "das ist weniger wichtig",
            "a prior agreement",
            "the pattern holds",
            "im Lenkungsausschuss",
            "the error rate",
            "here we are",
        ] {
            assert_eq!(phonetic(text, &terms, "en"), text, "{text}");
        }
    }

    #[test]
    fn codes_numbers_builtins_and_exact_only_terms_are_never_respelled() {
        let mut terms = user_terms(&["Nordlicht"]);
        terms.push(make_term("Kubernetes", &[], MatchMode::ExactOnly, false));
        terms.push(make_term("Murmela", &[], MatchMode::ExactAndFuzzy, true));
        assert_eq!(phonetic("Projekt Nordlich2 startet", &terms, "de"), "Projekt Nordlich2 startet");
        assert_eq!(phonetic("mail nordlich@example.com", &terms, "de"), "mail nordlich@example.com");
        assert_eq!(phonetic("deploy to kubernetis", &terms, "en"), "deploy to kubernetis");
        assert_eq!(phonetic("open murmella now", &terms, "en"), "open murmella now");
        assert_eq!(phonetic("Projekt Nordlich startet", &terms, "de"), "Projekt Nordlicht startet");
    }

    #[test]
    fn asr_prompt_contains_canonical_spellings_but_not_aliases() {
        let term = make_term(
            "CloudOpus",
            &["cloud oppus"],
            MatchMode::ExactAndFuzzy,
            false,
        );
        let prompt = build_asr_prompt(&[term]).expect("prompt");
        assert!(prompt.text.contains("\"CloudOpus\""));
        assert!(!prompt.text.contains("cloud oppus"));
        assert_eq!(prompt.terms, vec!["CloudOpus"]);
    }

    #[test]
    fn recent_custom_terms_are_prioritized_and_builtins_are_last() {
        let mut recent = make_term("Élodie", &[], MatchMode::ExactOnly, false);
        recent.updated_at = "2026-04-01T00:00:00Z".to_string();
        let mut older = make_term("Murmela", &[], MatchMode::ExactOnly, false);
        older.updated_at = "2026-03-01T00:00:00Z".to_string();
        let builtin = make_term("OpenAI", &[], MatchMode::ExactOnly, true);
        let prompt = build_asr_prompt(&[builtin, older, recent]).expect("prompt");
        assert_eq!(prompt.terms, vec!["Élodie", "Murmela", "OpenAI"]);
    }

    #[test]
    fn asr_prompt_never_exceeds_character_budget() {
        let terms = (0..100)
            .map(|index| {
                make_term(
                    &format!("VeryLongDictionaryTermNumber{index:03}"),
                    &[],
                    MatchMode::ExactOnly,
                    false,
                )
            })
            .collect::<Vec<_>>();
        let prompt = build_asr_prompt(&terms).expect("prompt");
        assert!(prompt.text.chars().count() <= DICTIONARY_PROMPT_MAX_CHARS);
        assert!(prompt.truncated_count > 0);
        assert_eq!(prompt.included_count + prompt.truncated_count, 100);
    }

    #[test]
    fn punctuation_cleanup_preserves_numbers_times_and_urls() {
        for (input, expected) in [
            ("Das Meeting ist um 10:30 Uhr.", "Das Meeting ist um 10:30 Uhr."),
            ("Der Wert ist 3.5 Prozent, also 1,5 Punkte.", "Der Wert ist 3.5 Prozent, also 1,5 Punkte."),
            ("Das kostet 1.000.000 Euro.", "Das kostet 1.000.000 Euro."),
            ("Visit example.com for details.", "Visit example.com for details."),
            ("Siehe https://example.com/a dazu.", "Siehe https://example.com/a dazu."),
            ("Hallo , wie geht es ?", "Hallo, wie geht es?"),
        ] {
            assert_eq!(clean_punctuation_text(input), expected, "input: {input}");
        }
    }

    #[test]
    fn punctuation_cleanup_preserves_quote_and_dash_spacing() {
        for (input, expected) in [
            ("He said \"hello\" and left.", "He said \"hello\" and left."),
            ("Er sagte „Hallo“ und ging.", "Er sagte „Hallo“ und ging."),
            ("Er rief: „Komm!“ Dann ging er.", "Er rief: „Komm!“ Dann ging er."),
            ("We need this - not that.", "We need this - not that."),
            ("A state-of-the-art tool.", "A state-of-the-art tool."),
            ("Es ist 2024–2026 geplant.", "Es ist 2024–2026 geplant."),
        ] {
            assert_eq!(clean_punctuation_text(input), expected, "input: {input}");
        }
    }

    #[test]
    fn segments_split_mid_sentence_are_not_capitalized() {
        let segment = |text: &str, order: i32| TranscriptSegment {
            id: format!("s{order}"),
            start_ms: order as i64 * 1_000,
            end_ms: order as i64 * 1_000 + 900,
            text: text.into(),
            language_code: "en".into(),
            segment_order: order,
            confidence: None,
            speaker_id: None,
            speaker_ids: None,
            speaker_attribution: crate::speaker_reconciliation::SpeakerAttribution::None,
            speaker_confidence: None,
        };
        let segments = vec![
            segment("so we went to the", 0),
            segment("store and then", 1),
            segment("we bought milk.", 2),
            segment("then we left.", 3),
        ];
        let texts: Vec<String> = {
            let mut start = true;
            segments
                .iter()
                .map(|s| {
                    let cleaned = clean_punctuation_text_from(&s.text, start);
                    start = ends_sentence(&cleaned);
                    cleaned
                })
                .collect()
        };
        assert_eq!(texts, ["So we went to the", "store and then", "we bought milk.", "Then we left."]);
    }

    #[test]
    fn mixed_case_brand_names_keep_their_spelling_at_sentence_start() {
        assert_eq!(clean_punctuation_text("iPhone und eBay sind Marken."), "iPhone und eBay sind Marken.");
        assert_eq!(clean_punctuation_text("gut. macOS ist da."), "Gut. macOS ist da.");
        assert_eq!(clean_punctuation_text("hello world."), "Hello world.");
    }
}
