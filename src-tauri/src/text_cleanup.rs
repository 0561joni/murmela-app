//! Filler and stutter removal for dictated text (plan E1, decision 1: on by
//! default, with a setting to turn it off).
//!
//! Applied after vocabulary correction and before translation, to shortcut
//! dictation and Quick Dictate. File transcripts stay verbatim.
//!
//! - Fillers are removed as whole words. Some are removed in every language;
//!   the others only when the engine's detected language says they are
//!   fillers there (German and Portuguese "um" is a word).
//! - A filler takes its own comma with it. Its sentence-ending mark moves to
//!   the word before. When it opened a sentence, the next word gets a capital.
//! - Three or more identical words in a row with nothing between them ("the
//!   the the") become one. Two are left alone ("very very" can be meant), and
//!   so is "no, no, no".
//! - Never removed: a filler-like word right after a number ("0,05 mm" is a
//!   unit), and "um", "er", "ah" without punctuation of their own.
use crate::asr::TranscriptResult;

/// Removed in every language: no language uses them as words.
const ALWAYS: &[&str] = &["uh", "uhm", "umm", "uhh", "ehm", "ahm", "hmm", "hm", "mmm", "mm"];

/// Fillers that are also words in another language Murmela transcribes
/// (German "um", "er"; "ah"). The detected language of a mixed dictation can
/// be wrong ("Heute geht es um …" labelled English), so these go only when
/// they carry their own punctuation ("um," "Um."), as fillers do.
const ALSO_WORDS: &[&str] = &["um", "er", "ah"];

/// Removed only when the detected language is the key.
const BY_LANGUAGE: &[(&str, &[&str])] = &[
    ("en", &["um", "ah", "eh", "er", "erm"]),
    ("de", &["äh", "ähm", "öh", "öhm"]),
    ("fr", &["euh", "heu", "bah", "hum"]),
    ("es", &["eh"]),
];

/// Whether `word` (lower case, no punctuation) is a filler in `language`.
pub fn is_filler(word: &str, language: Option<&str>) -> bool {
    if ALWAYS.contains(&word) {
        return true;
    }
    let Some(language) = language.map(primary_language) else {
        return false;
    };
    BY_LANGUAGE
        .iter()
        .any(|(code, words)| *code == language && words.contains(&word))
}

/// "de-DE", "de_AT", "German" stay "de"; unknown values pass through.
fn primary_language(code: &str) -> &str {
    let code = code.trim();
    let end = code.find(['-', '_']).unwrap_or(code.len());
    &code[..end]
}

/// One whitespace-separated token: leading punctuation, the word, trailing
/// punctuation.
pub(crate) struct Token<'a> {
    pub(crate) lead: &'a str,
    pub(crate) core: &'a str,
    pub(crate) tail: &'a str,
}

pub(crate) fn split_token(token: &str) -> Token<'_> {
    let start = token
        .char_indices()
        .find(|(_, c)| c.is_alphanumeric())
        .map(|(i, _)| i)
        .unwrap_or(token.len());
    let end = token
        .char_indices()
        .rev()
        .find(|(_, c)| c.is_alphanumeric())
        .map(|(i, c)| i + c.len_utf8())
        .unwrap_or(start);
    Token {
        lead: &token[..start],
        core: &token[start..end.max(start)],
        tail: &token[end.max(start)..],
    }
}

fn ends_sentence(text: &str) -> bool {
    text.ends_with(['.', '!', '?', '…'])
}

fn capitalise_first(word: &str) -> String {
    let mut chars = word.chars();
    match chars.next() {
        Some(first) if first.is_lowercase() => first.to_uppercase().chain(chars).collect(),
        _ => word.to_string(),
    }
}

/// `text` without fillers and long stutters. Whitespace between words
/// becomes single spaces; line breaks are kept.
pub fn remove_fillers(text: &str, language: Option<&str>) -> String {
    text.split('\n')
        .map(|line| clean_line(line, language))
        .collect::<Vec<_>>()
        .join("\n")
}

fn clean_line(line: &str, language: Option<&str>) -> String {
    let mut out: Vec<String> = Vec::new();
    // The next kept word starts a sentence (start of the line, or after a
    // removed filler that opened one).
    let mut capitalise_next = false;
    for raw in line.split_whitespace() {
        let token = split_token(raw);
        let lowered = token.core.to_lowercase();
        let after_number = out
            .last()
            .is_some_and(|previous| split_token(previous).core.ends_with(|c: char| c.is_ascii_digit()));
        let punctuated = !token.tail.is_empty();
        let removable = !token.core.is_empty()
            && is_filler(&lowered, language)
            && !after_number
            && (punctuated || !ALSO_WORDS.contains(&lowered.as_str()));
        if removable {
            let opened_sentence = out.last().is_none_or(|previous| ends_sentence(previous));
            if ends_sentence(token.tail) {
                // "Das ist gut, äh." → "Das ist gut."
                if let Some(previous) = out.last_mut() {
                    let trimmed = previous.trim_end_matches([',', ';', ':']).to_string();
                    *previous = if ends_sentence(&trimmed) {
                        trimmed
                    } else {
                        format!("{trimmed}{}", token.tail.trim_start_matches([',', ';', ':']))
                    };
                }
                capitalise_next = true;
            } else if opened_sentence && token.core.starts_with(char::is_uppercase) {
                // "Äh, wir …" → "Wir …"; a lower-case transcript stays as it is.
                capitalise_next = true;
            }
            // A filler's own comma goes with it; an opening bracket or quote
            // before it stays with the next word, unless the filler closed it.
            let closed = token.tail.contains([')', ']', '}', '"', '»', '“', '”']);
            if !closed && !token.lead.is_empty() && token.lead.chars().all(|c| "([{\"'«„“‚".contains(c)) {
                out.push(token.lead.to_string());
            }
            continue;
        }
        let mut word = raw.to_string();
        if capitalise_next && !token.core.is_empty() {
            word = format!("{}{}{}", token.lead, capitalise_first(token.core), token.tail);
            capitalise_next = false;
        }
        // An opening bracket or quote kept from a removed filler joins this word.
        if let Some(previous) = out.last() {
            if !previous.is_empty() && previous.chars().all(|c| "([{\"'«„“‚".contains(c)) {
                let lead = out.pop().unwrap_or_default();
                word = format!("{lead}{word}");
            }
        }
        out.push(word);
    }
    collapse_stutters(out).join(" ")
}

/// Three or more identical words in a row, with no punctuation between
/// them, become one: the first, carrying the last one's punctuation.
fn collapse_stutters(words: Vec<String>) -> Vec<String> {
    let mut out: Vec<String> = Vec::with_capacity(words.len());
    let mut index = 0;
    while index < words.len() {
        let first = split_token(&words[index]);
        let key = first.core.to_lowercase();
        let mut run = 1;
        if !key.is_empty() && first.tail.is_empty() {
            while let Some(next) = words.get(index + run) {
                let next = split_token(next);
                if next.core.to_lowercase() != key || !next.lead.is_empty() {
                    break;
                }
                run += 1;
                if !next.tail.is_empty() {
                    break;
                }
            }
        }
        if run >= 3 {
            let last = split_token(&words[index + run - 1]);
            out.push(format!("{}{}{}", first.lead, first.core, last.tail));
        } else {
            out.extend(words[index..index + run].iter().cloned());
        }
        index += run;
    }
    out
}

/// A dictation transcript with fillers and stutters removed from its text
/// and segments. The detected language decides which fillers apply.
pub fn tidy_dictation(mut transcript: TranscriptResult) -> TranscriptResult {
    let language = transcript.detected_languages.first().cloned();
    let language = language.as_deref();
    transcript.plain_text = remove_fillers(&transcript.plain_text, language);
    transcript.full_text = remove_fillers(&transcript.full_text, language);
    for segment in &mut transcript.segments {
        let segment_language = Some(segment.language_code.as_str())
            .filter(|code| !code.is_empty() && *code != "und")
            .or(language);
        segment.text = remove_fillers(&segment.text, segment_language);
    }
    transcript.segments.retain(|segment| !segment.text.trim().is_empty());
    transcript
}

/// Paragraph breaks for long dictations (plan E6): after 50 words, or 4
/// sentences of at least 4 words, the next sentence end starts a new
/// paragraph. Text that already has line breaks is left as it is.
pub fn add_paragraph_breaks(text: &str) -> String {
    if text.contains('\n') {
        return text.to_string();
    }
    let tokens: Vec<&str> = text.split_whitespace().collect();
    let mut out = String::with_capacity(text.len() + 16);
    let (mut paragraph_words, mut sentence_words, mut sentences) = (0usize, 0usize, 0usize);
    let mut break_before_next = false;
    for (index, token) in tokens.iter().enumerate() {
        if index > 0 {
            out.push_str(if break_before_next { "\n\n" } else { " " });
        }
        break_before_next = false;
        out.push_str(token);
        paragraph_words += 1;
        sentence_words += 1;
        if !ends_a_sentence(token, tokens.get(index + 1).copied()) {
            continue;
        }
        if sentence_words >= 4 {
            sentences += 1;
        }
        sentence_words = 0;
        if paragraph_words >= 50 || sentences >= 4 {
            break_before_next = true;
            paragraph_words = 0;
            sentences = 0;
        }
    }
    out
}

/// Short forms whose full stop does not end a sentence.
const ABBREVIATIONS: &[&str] = &[
    "prof", "dipl", "inkl", "ggf", "evtl", "bspw", "bzgl", "vgl", "sog", "mio", "mrd", "approx",
    "resp", "incl", "corp", "dept", "etc", "usw", "bzw", "ca", "dr", "mr", "mrs", "ms", "nr", "st",
    "vs", "zb", "eg", "ie", "jr", "sr", "fig", "abs", "str",
];

/// A full stop, question or exclamation mark that really ends a sentence:
/// not an abbreviation or an ordinal ("24. Oktober"), and followed by a
/// capitalised word.
fn ends_a_sentence(token: &str, next: Option<&str>) -> bool {
    let trimmed = token.trim_end_matches(['"', '\'', ')', ']', '»', '“', '”', '’']);
    let Some(mark) = trimmed.chars().last() else {
        return false;
    };
    if !matches!(mark, '.' | '!' | '?' | '…') {
        return false;
    }
    if mark == '.' {
        let letters: String = trimmed.chars().filter(|c| c.is_alphanumeric()).collect();
        if letters.chars().all(|c| c.is_ascii_digit()) {
            return false;
        }
        let lower = letters.to_lowercase();
        if letters.chars().count() <= 2 || ABBREVIATIONS.contains(&lower.as_str()) {
            return false;
        }
    }
    next.is_none_or(|next| {
        next.trim_start_matches(['"', '\'', '(', '[', '«', '„', '“', '‘'])
            .chars()
            .next()
            .is_some_and(|c| c.is_uppercase() || c.is_ascii_digit())
    })
}

/// Dictations longer than this get paragraphs (plan E6).
pub const PARAGRAPH_MIN_DURATION_MS: i64 = 30_000;

/// Paragraph breaks in a dictation's text when it is long enough (plan E6).
pub fn paragraphs_for(mut transcript: TranscriptResult, duration_ms: i64) -> TranscriptResult {
    if duration_ms > PARAGRAPH_MIN_DURATION_MS {
        transcript.plain_text = add_paragraph_breaks(&transcript.plain_text);
        transcript.full_text = add_paragraph_breaks(&transcript.full_text);
    }
    transcript
}

/// The pasted form of a dictation (plan E7): one trailing space when the
/// setting is on and the text does not end in whitespace already.
pub fn with_trailing_space(text: &str, enabled: bool) -> String {
    if enabled && !text.is_empty() && !text.ends_with(char::is_whitespace) {
        format!("{text} ")
    } else {
        text.to_string()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sentence(words: usize, word: &str) -> String {
        let mut text = vec![word; words].join(" ");
        text.push('.');
        let mut chars = text.chars();
        let first = chars.next().unwrap().to_uppercase().collect::<String>();
        first + chars.as_str()
    }

    #[test]
    fn four_sentences_make_a_paragraph() {
        let text = (0..6).map(|_| sentence(6, "wort")).collect::<Vec<_>>().join(" ");
        let out = add_paragraph_breaks(&text);
        let paragraphs: Vec<&str> = out.split("\n\n").collect();
        assert_eq!(paragraphs.len(), 2, "{out}");
        assert_eq!(paragraphs[0].matches('.').count(), 4);
        assert!(paragraphs[1].starts_with("Wort"));
        // Nothing else changed.
        assert_eq!(out.replace("\n\n", " "), text);
    }

    #[test]
    fn fifty_words_make_a_paragraph_at_the_next_sentence_end() {
        let text = format!("{} {}", sentence(60, "lang"), sentence(5, "kurz"));
        let out = add_paragraph_breaks(&text);
        assert_eq!(out.split("\n\n").count(), 2, "{out}");
        assert!(out.split("\n\n").nth(1).unwrap().starts_with("Kurz"));
    }

    #[test]
    fn short_text_abbreviations_and_ordinals_stay_together() {
        let short = "Ja. Gut. Danke. Bis morgen. Tschüss.";
        assert_eq!(add_paragraph_breaks(short), short, "sentences under 4 words do not count");
        let text = "Wir treffen uns am 24. Oktober mit Prof. Weber und Dr. Schmidt. \
            Das ist z. B. wichtig für die Planung. Bitte bringt die Zahlen mit. \
            Wir brauchen auch die Folien dazu. Danach entscheiden wir über das Budget.";
        let out = add_paragraph_breaks(text);
        let paragraphs: Vec<&str> = out.split("\n\n").collect();
        assert_eq!(paragraphs.len(), 2, "{out}");
        assert!(paragraphs[1].starts_with("Danach"), "{out}");
        assert!(!out.contains("24.\n") && !out.contains("Prof.\n") && !out.contains("Dr.\n") && !out.contains("B.\n"));
        let already = "Erste Zeile.\nZweite Zeile.";
        assert_eq!(add_paragraph_breaks(already), already);
    }

    #[test]
    fn a_trailing_space_only_when_asked_and_missing() {
        assert_eq!(with_trailing_space("Hallo.", true), "Hallo. ");
        assert_eq!(with_trailing_space("Hallo. ", true), "Hallo. ");
        assert_eq!(with_trailing_space("Hallo.", false), "Hallo.");
        assert_eq!(with_trailing_space("", true), "");
    }

    #[test]
    fn fillers_go_with_their_comma() {
        assert_eq!(remove_fillers("Also, äh, ich denke", Some("de")), "Also, ich denke");
        assert_eq!(remove_fillers("I think, um, we should", Some("en")), "I think, we should");
        assert_eq!(remove_fillers("Je pense, euh, que oui", Some("fr")), "Je pense, que oui");
        assert_eq!(remove_fillers("Well uh I mean", None), "Well I mean");
    }

    #[test]
    fn a_filler_that_opened_a_sentence_capitalises_the_next_word() {
        assert_eq!(remove_fillers("Äh, wir sollten gehen.", Some("de")), "Wir sollten gehen.");
        assert_eq!(remove_fillers("Done. Um, next point.", Some("en")), "Done. Next point.");
        assert_eq!(remove_fillers("Uhm. okay then", Some("en")), "Okay then");
    }

    #[test]
    fn a_sentence_end_moves_to_the_word_before() {
        assert_eq!(remove_fillers("Das ist gut, äh.", Some("de")), "Das ist gut.");
        assert_eq!(remove_fillers("Is that right, um?", Some("en")), "Is that right?");
        assert_eq!(remove_fillers("Fertig. Ähm.", Some("de")), "Fertig.");
    }

    #[test]
    fn language_specific_fillers_need_language_evidence() {
        // German "um" is a word.
        assert_eq!(remove_fillers("Es geht um die Zeit", Some("de")), "Es geht um die Zeit");
        assert_eq!(remove_fillers("um, the plan", Some("en")), "the plan");
        assert_eq!(remove_fillers("Um, the plan", Some("en")), "The plan");
        assert_eq!(remove_fillers("um the plan", None), "um the plan");
        assert_eq!(remove_fillers("Er kommt morgen", Some("de")), "Er kommt morgen");
        assert_eq!(remove_fillers("Bah, oui", Some("de")), "Bah, oui");
        assert_eq!(remove_fillers("Hmm, maybe", Some("de-DE")), "Maybe");
    }

    #[test]
    fn whole_words_only_and_affirmations_stay() {
        assert_eq!(remove_fillers("Uhrzeit und Ähnliches", Some("de")), "Uhrzeit und Ähnliches");
        assert_eq!(remove_fillers("Mm-hmm, that works", Some("en")), "Mm-hmm, that works");
        assert_eq!(remove_fillers("umbrella and erm", Some("en")), "umbrella and");
    }

    /// Found by the benchmark (plan E1): a unit after a number, and German
    /// "um" in a mixed dictation the engine labelled English.
    #[test]
    fn units_and_words_that_look_like_fillers_stay() {
        assert_eq!(
            remove_fillers("eine Toleranz von ± 0,05 mm einhalten", Some("de")),
            "eine Toleranz von ± 0,05 mm einhalten"
        );
        assert_eq!(remove_fillers("Abstand 3 mm, dann", Some("en")), "Abstand 3 mm, dann");
        assert_eq!(
            remove_fillers("Good morning everyone. Heute geht es um die Budgetplanung", Some("en-US")),
            "Good morning everyone. Heute geht es um die Budgetplanung"
        );
        assert_eq!(remove_fillers("I er think so", Some("en")), "I er think so");
        assert_eq!(remove_fillers("I think, er, maybe", Some("en")), "I think, maybe");
        assert_eq!(remove_fillers("Ah, I see", Some("en")), "I see");
        assert_eq!(remove_fillers("Hmm, mm, okay", Some("en")), "Okay");
    }

    #[test]
    fn long_stutters_collapse_and_short_repeats_stay() {
        assert_eq!(remove_fillers("the the the house", Some("en")), "the house");
        assert_eq!(remove_fillers("Ich ich ich weiß es", Some("de")), "Ich weiß es");
        assert_eq!(remove_fillers("very very good", Some("en")), "very very good");
        assert_eq!(remove_fillers("No, no, no.", Some("en")), "No, no, no.");
        assert_eq!(remove_fillers("and and and.", Some("en")), "and.");
    }

    #[test]
    fn brackets_and_line_breaks_survive() {
        assert_eq!(remove_fillers("Termin (äh morgen)", Some("de")), "Termin (morgen)");
        assert_eq!(remove_fillers("Termin (äh) morgen", Some("de")), "Termin morgen");
        assert_eq!(remove_fillers("Erste Zeile äh\nZweite Zeile", Some("de")), "Erste Zeile\nZweite Zeile");
        assert_eq!(remove_fillers("äh", Some("de")), "");
    }

    /// Every word the benchmark scorer ignores as a filler is also removed
    /// here, so the formatted text never keeps what the score forgives.
    #[test]
    fn the_scorers_fillers_are_all_removed() {
        for word in ["äh", "ähm", "öh", "öhm", "hm", "hmm", "uh", "uhm"] {
            assert!(is_filler(word, Some("de")), "{word}");
        }
        for word in ["uh", "uhm", "erm", "mm", "umm", "um", "hm", "hmm"] {
            assert!(is_filler(word, Some("en")), "{word}");
        }
        for word in ["euh", "hum", "heu", "uh", "hm"] {
            assert!(is_filler(word, Some("fr")), "{word}");
        }
    }
}
