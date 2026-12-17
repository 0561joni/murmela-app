//! Spoken times and dates as digits in dictated text.
//!
//! Engines sometimes write what was said in words: "at nine thirty",
//! "September twenty second, twenty twenty six", "um neun Uhr dreißig",
//! "der zweiundzwanzigste September". Dictated text reads better with digits:
//! "at 9:30", "September 22nd, 2026", "um 9:30 Uhr", "der 22. September".
//!
//! - Only times and dates change, in English, German, Spanish and French.
//!   Other numbers keep their words ("one of them", "drei Leute").
//! - A number counts as a time or date only when the words around it say so:
//!   a month name, "o'clock", "a.m.", "Uhr", "heures", "a las", "half past",
//!   "halb", or a preposition ("at", "um") before an hour with minutes.
//! - All four languages are tried on every text, because the detected
//!   language of a mixed dictation can be wrong. Their patterns do not
//!   overlap.
//!
//! Applied to shortcut dictation and Quick Dictate after filler removal.
//! File transcripts stay verbatim.
use crate::asr::TranscriptResult;
use crate::text_cleanup::split_token;

/// One word of a line: a whitespace token, or one part of a hyphenated token
/// ("twenty-second" is two words).
struct Word<'a> {
    token: usize,
    raw: &'a str,
    lower: String,
    /// Punctuation before the token (first part only).
    lead: &'a str,
    /// Punctuation after the token (last part only).
    tail: &'a str,
    /// The first part of its token.
    starts: bool,
    /// The last part of its token.
    ends: bool,
}

fn words_of<'a>(tokens: &[&'a str]) -> Vec<Word<'a>> {
    let mut words = Vec::new();
    for (index, token) in tokens.iter().enumerate() {
        let token = split_token(token);
        let mut parts: Vec<&str> = token.core.split('-').filter(|part| !part.is_empty()).collect();
        if parts.is_empty() {
            parts.push(token.core);
        }
        let count = parts.len();
        for (n, part) in parts.into_iter().enumerate() {
            words.push(Word {
                token: index,
                raw: part,
                lower: part.to_lowercase(),
                lead: if n == 0 { token.lead } else { "" },
                tail: if n + 1 == count { token.tail } else { "" },
                starts: n == 0,
                ends: n + 1 == count,
            });
        }
    }
    words
}

/// The word after `i`, when no punctuation stands between them.
fn step(words: &[Word], i: usize) -> Option<usize> {
    let next = words.get(i + 1)?;
    (words[i].tail.is_empty() && next.lead.is_empty()).then_some(i + 1)
}

/// The word before `i` (lower case), when no punctuation stands between them.
fn preceding<'w>(words: &'w [Word], i: usize) -> Option<&'w str> {
    let previous = words.get(i.checked_sub(1)?)?;
    (words[i].starts && words[i].lead.is_empty() && previous.tail.is_empty())
        .then_some(previous.lower.as_str())
}

/// Whether a capitalised word follows `i` directly (a German noun: "um zwei
/// Prozent" is no time).
fn noun_follows(words: &[Word], i: usize) -> bool {
    step(words, i).is_some_and(|next| words[next].raw.starts_with(char::is_uppercase))
}

fn previous_hour(hour: u32) -> u32 {
    match hour {
        0 => 23,
        1 => 12,
        _ => hour - 1,
    }
}

/// A replacement for words `start..end` of a line.
struct Match {
    end: usize,
    text: String,
    time: bool,
}

impl Match {
    fn time(end: usize, text: String) -> Self {
        Self { end, text, time: true }
    }
    fn date(end: usize, text: String) -> Self {
        Self { end, text, time: false }
    }
}

/// Where the last time ended, so "from 3:30 to five" also gets "5".
#[derive(Clone, Copy, Default)]
struct Context {
    last_time_end: Option<usize>,
}

impl Context {
    /// `i` follows a time and one of `connectors` ("to", "bis", "y" …).
    fn in_range(&self, words: &[Word], i: usize, connectors: &[&str]) -> bool {
        i > 0
            && self.last_time_end == Some(i - 1)
            && preceding(words, i).is_some_and(|word| connectors.contains(&word))
    }
}

// ---------------------------------------------------------------- English

const EN_UNITS: [&str; 10] = [
    "zero", "one", "two", "three", "four", "five", "six", "seven", "eight", "nine",
];
const EN_TEENS: [&str; 10] = [
    "ten", "eleven", "twelve", "thirteen", "fourteen", "fifteen", "sixteen", "seventeen",
    "eighteen", "nineteen",
];
const EN_TENS: [&str; 8] = [
    "twenty", "thirty", "forty", "fifty", "sixty", "seventy", "eighty", "ninety",
];
const EN_ORDINAL_UNITS: [&str; 9] = [
    "first", "second", "third", "fourth", "fifth", "sixth", "seventh", "eighth", "ninth",
];
const EN_ORDINAL_TEENS: [&str; 10] = [
    "tenth", "eleventh", "twelfth", "thirteenth", "fourteenth", "fifteenth", "sixteenth",
    "seventeenth", "eighteenth", "nineteenth",
];
const EN_ORDINAL_TENS: [&str; 8] = [
    "twentieth", "thirtieth", "fortieth", "fiftieth", "sixtieth", "seventieth", "eightieth",
    "ninetieth",
];
const EN_MONTHS: [&str; 12] = [
    "january", "february", "march", "april", "may", "june", "july", "august", "september",
    "october", "november", "december",
];
/// Words before an hour that make "three thirty" a time.
const EN_TIME_WORDS: &[&str] = &[
    "at", "by", "until", "till", "til", "from", "around", "before", "after", "since", "between",
];

fn position(list: &[&str], word: &str) -> Option<u32> {
    list.iter().position(|entry| *entry == word).map(|index| index as u32)
}

fn en_unit(word: &str) -> Option<u32> {
    position(&EN_UNITS, word)
}

fn en_tens(word: &str) -> Option<u32> {
    position(&EN_TENS, word).map(|index| 20 + 10 * index)
}

/// 0 to 99: "seven", "fifteen", "twenty six", "twenty-six".
fn en_number(words: &[Word], i: usize) -> Option<(u32, usize)> {
    let word = words[i].lower.as_str();
    if let Some(tens) = en_tens(word) {
        if let Some(j) = step(words, i) {
            if let Some(unit) = en_unit(&words[j].lower).filter(|unit| *unit > 0) {
                return Some((tens + unit, j + 1));
            }
        }
        return Some((tens, i + 1));
    }
    position(&EN_TEENS, word)
        .map(|index| index + 10)
        .or_else(|| en_unit(word))
        .map(|value| (value, i + 1))
}

/// "first" to "ninety-ninth".
fn en_ordinal(words: &[Word], i: usize) -> Option<(u32, usize)> {
    let word = words[i].lower.as_str();
    if let Some(tens) = en_tens(word) {
        let j = step(words, i)?;
        let unit = position(&EN_ORDINAL_UNITS, &words[j].lower)? + 1;
        return Some((tens + unit, j + 1));
    }
    position(&EN_ORDINAL_UNITS, word)
        .map(|index| index + 1)
        .or_else(|| position(&EN_ORDINAL_TEENS, word).map(|index| index + 10))
        .or_else(|| position(&EN_ORDINAL_TENS, word).map(|index| 20 + 10 * index))
        .map(|value| (value, i + 1))
}

/// "twenty twenty six", "nineteen ninety nine", "twenty oh five",
/// "nineteen hundred", "two thousand (and) six".
fn en_year(words: &[Word], i: usize) -> Option<(u32, usize)> {
    let word = words[i].lower.as_str();
    if word == "two" {
        let j = step(words, i)?;
        if words[j].lower != "thousand" {
            return None;
        }
        let mut value = 2000;
        let mut end = j + 1;
        if let Some(mut k) = step(words, j) {
            if words[k].lower == "and" {
                match step(words, k) {
                    Some(next) => k = next,
                    None => return Some((value, end)),
                }
            }
            if let Some((rest, after)) = en_number(words, k).filter(|(rest, _)| *rest > 0) {
                value += rest;
                end = after;
            }
        }
        return Some((value, end));
    }
    let century = position(&EN_TEENS, word)
        .map(|index| index + 10)
        .filter(|value| *value >= 11)
        .or((word == "twenty").then_some(20))?;
    let j = step(words, i)?;
    match words[j].lower.as_str() {
        "hundred" => Some((century * 100, j + 1)),
        "oh" | "o" => {
            let k = step(words, j)?;
            let unit = en_unit(&words[k].lower).filter(|unit| *unit > 0)?;
            Some((century * 100 + unit, k + 1))
        }
        _ => {
            let (rest, end) = en_number(words, j).filter(|(rest, _)| *rest >= 10)?;
            Some((century * 100 + rest, end))
        }
    }
}

/// Minutes after an hour: "oh five", "fifteen", "forty-five".
fn en_minute(words: &[Word], i: usize) -> Option<(u32, usize)> {
    if matches!(words[i].lower.as_str(), "oh" | "o") {
        let j = step(words, i)?;
        let unit = en_unit(&words[j].lower).filter(|unit| *unit > 0)?;
        return Some((unit, j + 1));
    }
    en_number(words, i).filter(|(minute, _)| (10..=59).contains(minute))
}

fn en_suffix(day: u32) -> &'static str {
    if (11..=13).contains(&(day % 100)) {
        return "th";
    }
    match day % 10 {
        1 => "st",
        2 => "nd",
        3 => "rd",
        _ => "th",
    }
}

/// English month names count only capitalised ("may", "march" are verbs).
fn en_month(word: &Word) -> bool {
    EN_MONTHS.contains(&word.lower.as_str()) && word.raw.starts_with(char::is_uppercase)
}

/// "three thirty", "seven o'clock", "three p.m.", "at nine thirty", "at eleven."
fn en_time(words: &[Word], i: usize, context: Context) -> Option<Match> {
    let (hour, mut end) = en_number(words, i)?;
    let next = step(words, end - 1);
    if let Some(j) = next {
        let after = words[j].lower.as_str();
        if (1..=12).contains(&hour) && matches!(after, "o'clock" | "o’clock" | "oclock") {
            return Some(Match::time(j + 1, format!("{hour} {}", words[j].raw)));
        }
    }
    let minute = next.and_then(|j| en_minute(words, j));
    let text = match minute {
        Some((minute, after)) => {
            end = after;
            format!("{hour}:{minute:02}")
        }
        None => hour.to_string(),
    };
    if let Some(j) = step(words, end - 1) {
        if (1..=12).contains(&hour) && matches!(words[j].lower.as_str(), "a.m" | "p.m" | "am" | "pm") {
            return Some(Match::time(j + 1, format!("{text} {}", words[j].raw)));
        }
    }
    let previous = preceding(words, i);
    let after_time_word = previous.is_some_and(|word| EN_TIME_WORDS.contains(&word));
    let in_range = context.in_range(words, i, &["to", "until", "till"]);
    if minute.is_some() && hour <= 23 && (after_time_word || in_range) {
        return Some(Match::time(end, text));
    }
    // A bare hour: after another time, or after "at" at the end of a clause.
    let clause_ends = step(words, end - 1).is_none();
    let bare_ok = in_range
        || (clause_ends && previous.is_some_and(|word| matches!(word, "at" | "until" | "till")));
    if minute.is_none() && (1..=12).contains(&hour) && bare_ok {
        return Some(Match::time(end, text));
    }
    None
}

/// "half past three", "(a) quarter past/to four".
fn en_half_quarter(words: &[Word], i: usize) -> Option<Match> {
    let mut k = i;
    if words[k].lower == "a" {
        k = step(words, k)?;
        if words[k].lower != "quarter" {
            return None;
        }
    }
    let minutes = match words[k].lower.as_str() {
        "half" => 30,
        "quarter" => 15,
        _ => return None,
    };
    let j = step(words, k)?;
    let before = match words[j].lower.as_str() {
        "past" => false,
        "after" if minutes == 15 => false,
        "to" | "of" | "before" if minutes == 15 => true,
        _ => return None,
    };
    let h = step(words, j)?;
    let (hour, end) = en_number(words, h).filter(|(hour, _)| (1..=12).contains(hour))?;
    let text = if before {
        format!("{}:45", previous_hour(hour))
    } else {
        format!("{hour}:{minutes:02}")
    };
    Some(Match::time(end, text))
}

/// A day after an English month: "twenty second" → "22nd", "three" → "3",
/// or digits already there ("22nd"), so a spoken year after it still changes.
struct Day {
    text: String,
    end: usize,
    ordinal: bool,
    spoken: bool,
}

fn en_day(words: &[Word], i: usize) -> Option<Day> {
    if let Some((day, end)) = en_ordinal(words, i).filter(|(day, _)| (1..=31).contains(day)) {
        let text = format!("{day}{}", en_suffix(day));
        return Some(Day { text, end, ordinal: true, spoken: true });
    }
    if let Some((day, end)) = en_number(words, i).filter(|(day, _)| (1..=31).contains(day)) {
        return Some(Day { text: day.to_string(), end, ordinal: false, spoken: true });
    }
    let word = &words[i];
    let digits = word.lower.chars().take_while(char::is_ascii_digit).count();
    let suffix = &word.lower[digits..];
    let in_range = word.lower[..digits].parse::<u32>().is_ok_and(|day| (1..=31).contains(&day));
    (digits > 0 && in_range && matches!(suffix, "" | "st" | "nd" | "rd" | "th")).then(|| Day {
        text: word.raw.to_string(),
        end: i + 1,
        ordinal: true,
        spoken: false,
    })
}

/// A year right after `i` ("September twenty twenty six").
fn en_year_after(words: &[Word], i: usize) -> Option<(u32, usize)> {
    step(words, i).and_then(|j| en_year(words, j))
}

/// "September twenty second, twenty twenty six", "March three.",
/// "September twenty twenty six".
fn en_month_date(words: &[Word], i: usize) -> Option<Match> {
    if !en_month(&words[i]) {
        return None;
    }
    let month = words[i].raw;
    let j = step(words, i)?;
    let day = en_day(words, j);
    if let Some(day) = &day {
        let last = &words[day.end - 1];
        let comma = last.tail == ",";
        let year_start = if comma {
            words.get(day.end).filter(|next| next.lead.is_empty()).map(|_| day.end)
        } else {
            step(words, day.end - 1)
        };
        if let Some((year, end)) = year_start.filter(|_| last.ends).and_then(|y| en_year(words, y)) {
            let comma = if comma { "," } else { "" };
            return Some(Match::date(end, format!("{month} {}{comma} {year}", day.text)));
        }
    }
    // A spoken cardinal day needs to end the clause ("In June two people came"
    // keeps its words), and "May one" is a question.
    let day = day.filter(|day| {
        let clause_ends = step(words, day.end - 1).is_none();
        day.spoken && (day.ordinal || (clause_ends && words[i].lower != "may"))
    });
    let year = en_year(words, j);
    match (day, year) {
        (Some(day), Some((_, year_end))) if day.end >= year_end => {
            Some(Match::date(day.end, format!("{month} {}", day.text)))
        }
        (_, Some((year, end))) => Some(Match::date(end, format!("{month} {year}"))),
        (Some(day), None) => Some(Match::date(day.end, format!("{month} {}", day.text))),
        (None, None) => None,
    }
}

/// "twenty second of September (twenty twenty six)", "first May".
fn en_ordinal_date(words: &[Word], i: usize) -> Option<Match> {
    let (day, end) = en_ordinal(words, i).filter(|(day, _)| (1..=31).contains(day))?;
    let day = format!("{day}{}", en_suffix(day));
    let j = step(words, end - 1)?;
    let (month, prefix) = if words[j].lower == "of" {
        let m = step(words, j)?;
        (m, format!("{day} {} ", words[j].raw))
    } else {
        (j, format!("{day} "))
    };
    if !en_month(&words[month]) {
        return None;
    }
    let mut text = format!("{prefix}{}", words[month].raw);
    let mut end = month + 1;
    if let Some((year, after)) = en_year_after(words, month) {
        text = format!("{text} {year}");
        end = after;
    }
    Some(Match::date(end, text))
}

// ---------------------------------------------------------------- German

const DE_MONTHS: [&str; 14] = [
    "januar", "jänner", "februar", "feber", "märz", "april", "mai", "juni", "juli", "august",
    "september", "oktober", "november", "dezember",
];

fn de_below_20(word: &str) -> Option<u32> {
    Some(match word {
        "null" => 0,
        "ein" | "eins" => 1,
        "zwei" | "zwo" => 2,
        "drei" => 3,
        "vier" => 4,
        "fünf" => 5,
        "sechs" => 6,
        "sieben" => 7,
        "acht" => 8,
        "neun" => 9,
        "zehn" => 10,
        "elf" => 11,
        "zwölf" => 12,
        "dreizehn" => 13,
        "vierzehn" => 14,
        "fünfzehn" => 15,
        "sechzehn" => 16,
        "siebzehn" => 17,
        "achtzehn" => 18,
        "neunzehn" => 19,
        _ => return None,
    })
}

fn de_tens(word: &str) -> Option<u32> {
    Some(match word {
        "zwanzig" => 20,
        "dreißig" | "dreissig" => 30,
        "vierzig" => 40,
        "fünfzig" => 50,
        "sechzig" => 60,
        "siebzig" => 70,
        "achtzig" => 80,
        "neunzig" => 90,
        _ => return None,
    })
}

/// "sechsundzwanzig", "dreißig", "zwölf".
fn de_below_100(word: &str) -> Option<u32> {
    if let Some(value) = de_below_20(word).or_else(|| de_tens(word)) {
        return Some(value);
    }
    let (unit, tens) = word.split_once("und")?;
    let unit = match unit {
        "ein" => 1,
        other => de_below_20(other).filter(|unit| (2..=9).contains(unit))?,
    };
    Some(unit + de_tens(tens)?)
}

/// Up to 9999 as one word: "neunzehnhundertneunundneunzig",
/// "zweitausendsechsundzwanzig".
fn de_number(word: &str) -> Option<u32> {
    fn below_1000(word: &str) -> Option<u32> {
        let Some((left, right)) = word.split_once("hundert") else {
            return de_below_100(word);
        };
        let left = match left {
            "" | "ein" => 1,
            other => de_below_100(other).filter(|left| *left > 0)?,
        };
        let right = right.strip_prefix("und").unwrap_or(right);
        let right = if right.is_empty() { 0 } else { de_below_100(right)? };
        Some(left * 100 + right)
    }
    let Some((left, right)) = word.split_once("tausend") else {
        return below_1000(word);
    };
    let left = match left {
        "" | "ein" => 1,
        other => below_1000(other).filter(|left| (1..=9).contains(left))?,
    };
    let right = right.strip_prefix("und").unwrap_or(right);
    let right = if right.is_empty() { 0 } else { below_1000(right)? };
    Some(left * 1000 + right)
}

/// "erste", "dritten", "zweiundzwanzigste", "einunddreißigsten".
fn de_ordinal(word: &str) -> Option<u32> {
    let stem = ["en", "er", "es", "em", "e"]
        .iter()
        .find_map(|ending| word.strip_suffix(ending))?;
    match stem {
        "erst" => return Some(1),
        "dritt" => return Some(3),
        "siebt" | "siebent" => return Some(7),
        "acht" => return Some(8),
        _ => {}
    }
    if let Some(value) = stem
        .strip_suffix("st")
        .and_then(de_number)
        .filter(|value| *value >= 20)
    {
        return Some(value);
    }
    de_number(stem.strip_suffix('t')?).filter(|value| (2..=19).contains(value))
}

/// An hour word; "ein", "eine" … only before "Uhr" ("eine Uhr" is a clock).
fn de_hour(word: &str) -> Option<u32> {
    de_number(word).filter(|hour| *hour <= 24)
}

/// "zweitausendsechsundzwanzig", "zweitausend sechsundzwanzig",
/// "zwanzig sechsundzwanzig", "neunzehnhundertneunzig". Not before a noun
/// ("im Mai zweitausend Euro").
fn de_year(words: &[Word], i: usize) -> Option<(u32, usize)> {
    let first = de_number(&words[i].lower)?;
    let second = step(words, i).and_then(|j| de_number(&words[j].lower).map(|value| (value, j + 1)));
    let year = if let Some((rest, end)) = second
        .filter(|(rest, _)| first % 1000 == 0 && (1000..=2000).contains(&first) && (1..1000).contains(rest))
    {
        (first + rest, end)
    } else if let Some((rest, end)) =
        second.filter(|(rest, _)| (11..=20).contains(&first) && (10..=99).contains(rest))
    {
        (first * 100 + rest, end)
    } else if (1000..=2999).contains(&first) {
        (first, i + 1)
    } else {
        return None;
    };
    (!noun_follows(words, year.1 - 1)).then_some(year)
}

/// "zweiundzwanzigste September (zweitausendsechsundzwanzig)" → "22. September 2026".
fn de_date(words: &[Word], i: usize) -> Option<Match> {
    let day = de_ordinal(&words[i].lower).filter(|day| (1..=31).contains(day))?;
    let m = step(words, i)?;
    if !DE_MONTHS.contains(&words[m].lower.as_str()) {
        return None;
    }
    let mut text = format!("{day}. {}", words[m].raw);
    let mut end = m + 1;
    if let Some((year, after)) = step(words, m).and_then(|y| de_year(words, y)) {
        text = format!("{text} {year}");
        end = after;
    }
    Some(Match::date(end, text))
}

/// "September zweitausendsechsundzwanzig" → "September 2026".
fn de_month_year(words: &[Word], i: usize) -> Option<Match> {
    let month = &words[i];
    if !DE_MONTHS.contains(&month.lower.as_str()) || !month.raw.starts_with(char::is_uppercase) {
        return None;
    }
    let (year, end) = step(words, i).and_then(|y| de_year(words, y))?;
    Some(Match::date(end, format!("{} {year}", month.raw)))
}

/// "neun Uhr dreißig" → "9:30 Uhr", "elf Uhr" → "11 Uhr", "um neun dreißig"
/// → "um 9:30", "um elf." → "um 11.".
fn de_clock(words: &[Word], i: usize, context: Context) -> Option<Match> {
    let word = words[i].lower.as_str();
    if matches!(word, "eine" | "einen" | "einer" | "einem") {
        return None;
    }
    let hour = de_hour(word)?;
    let next = step(words, i);
    if let Some(j) = next.filter(|j| words[*j].lower == "uhr") {
        let uhr = words[j].raw;
        if let Some(k) = step(words, j) {
            if let Some(minute) = de_number(&words[k].lower).filter(|minute| (1..=59).contains(minute)) {
                if !noun_follows(words, k) {
                    return Some(Match::time(k + 1, format!("{hour}:{minute:02} {uhr}")));
                }
            }
        }
        return Some(Match::time(j + 1, format!("{hour} {uhr}")));
    }
    if word == "ein" || hour > 23 {
        return None;
    }
    let after_time_word = preceding(words, i).is_some_and(|word| matches!(word, "um" | "ab" | "bis" | "gegen"));
    if !after_time_word && !context.in_range(words, i, &["bis"]) {
        return None;
    }
    let Some(j) = next else {
        // "um elf." ends the clause.
        return Some(Match::time(i + 1, hour.to_string()));
    };
    let (minute, end) = if words[j].lower == "null" {
        let k = step(words, j)?;
        (de_number(&words[k].lower).filter(|minute| (1..=9).contains(minute))?, k + 1)
    } else {
        (de_number(&words[j].lower).filter(|minute| (10..=59).contains(minute))?, j + 1)
    };
    if noun_follows(words, end - 1) {
        return None;
    }
    Some(Match::time(end, format!("{hour}:{minute:02}")))
}

/// "halb drei" → "2:30", "Viertel nach acht" → "8:15", "Viertel vor zwölf"
/// and "dreiviertel zwölf" → "11:45".
fn de_half_quarter(words: &[Word], i: usize) -> Option<Match> {
    let (h, minutes, before) = match words[i].lower.as_str() {
        "halb" => (step(words, i)?, 30, true),
        "dreiviertel" => (step(words, i)?, 45, true),
        "viertel" => {
            let j = step(words, i)?;
            match words[j].lower.as_str() {
                "nach" => (step(words, j)?, 15, false),
                "vor" => (step(words, j)?, 45, true),
                _ => return None,
            }
        }
        _ => return None,
    };
    let word = words[h].lower.as_str();
    let hour = de_number(word).filter(|hour| word != "ein" && (1..=12).contains(hour))?;
    if step(words, h).is_some_and(|n| words[n].raw.starts_with(char::is_uppercase) && words[n].lower != "uhr") {
        return None;
    }
    let hour = if before { previous_hour(hour) } else { hour };
    Some(Match::time(h + 1, format!("{hour}:{minutes:02}")))
}

// ---------------------------------------------------------------- Spanish

const ES_MONTHS: [&str; 13] = [
    "enero", "febrero", "marzo", "abril", "mayo", "junio", "julio", "agosto", "septiembre",
    "setiembre", "octubre", "noviembre", "diciembre",
];

fn es_word(word: &str) -> Option<u32> {
    Some(match word {
        "cero" => 0,
        "un" | "uno" | "una" => 1,
        "dos" => 2,
        "tres" => 3,
        "cuatro" => 4,
        "cinco" => 5,
        "seis" => 6,
        "siete" => 7,
        "ocho" => 8,
        "nueve" => 9,
        "diez" => 10,
        "once" => 11,
        "doce" => 12,
        "trece" => 13,
        "catorce" => 14,
        "quince" => 15,
        "dieciséis" | "dieciseis" => 16,
        "diecisiete" => 17,
        "dieciocho" => 18,
        "diecinueve" => 19,
        "veinte" => 20,
        "veintiuno" | "veintiuna" | "veintiún" | "veintiun" => 21,
        "veintidós" | "veintidos" => 22,
        "veintitrés" | "veintitres" => 23,
        "veinticuatro" => 24,
        "veinticinco" => 25,
        "veintiséis" | "veintiseis" => 26,
        "veintisiete" => 27,
        "veintiocho" => 28,
        "veintinueve" => 29,
        "treinta" => 30,
        "cuarenta" => 40,
        "cincuenta" => 50,
        "sesenta" => 60,
        "setenta" => 70,
        "ochenta" => 80,
        "noventa" => 90,
        _ => return None,
    })
}

/// 0 to 99: "veintidós", "treinta y uno".
fn es_number(words: &[Word], i: usize) -> Option<(u32, usize)> {
    let value = es_word(&words[i].lower)?;
    if value >= 30 && value % 10 == 0 {
        if let Some(j) = step(words, i).filter(|j| words[*j].lower == "y") {
            if let Some(k) = step(words, j) {
                if let Some(unit) = es_word(&words[k].lower).filter(|unit| (1..=9).contains(unit)) {
                    return Some((value + unit, k + 1));
                }
            }
        }
    }
    Some((value, i + 1))
}

fn es_hundreds(word: &str) -> Option<u32> {
    Some(match word {
        "cien" | "ciento" => 100,
        "doscientos" | "doscientas" => 200,
        "trescientos" | "trescientas" => 300,
        "cuatrocientos" | "cuatrocientas" => 400,
        "quinientos" | "quinientas" => 500,
        "seiscientos" | "seiscientas" => 600,
        "setecientos" | "setecientas" => 700,
        "ochocientos" | "ochocientas" => 800,
        "novecientos" | "novecientas" => 900,
        _ => return None,
    })
}

/// "dos mil veintiséis", "mil novecientos noventa y nueve".
fn es_year(words: &[Word], i: usize) -> Option<(u32, usize)> {
    let (thousands, mut end) = if words[i].lower == "mil" {
        (1, i + 1)
    } else {
        let thousands = es_word(&words[i].lower).filter(|value| (2..=9).contains(value))?;
        let j = step(words, i).filter(|j| words[*j].lower == "mil")?;
        (thousands, j + 1)
    };
    let mut value = thousands * 1000;
    if let Some(j) = step(words, end - 1) {
        if let Some(hundreds) = es_hundreds(&words[j].lower) {
            value += hundreds;
            end = j + 1;
        }
    }
    if let Some(j) = step(words, end - 1) {
        if let Some((rest, after)) = es_number(words, j).filter(|(rest, _)| *rest > 0) {
            value += rest;
            end = after;
        }
    }
    (1000..=2999).contains(&value).then_some((value, end))
}

/// " de 2026" after a Spanish month.
fn es_year_after(words: &[Word], month: usize) -> Option<(String, usize)> {
    let d = step(words, month).filter(|d| matches!(words[*d].lower.as_str(), "de" | "del"))?;
    let (year, end) = step(words, d).and_then(|y| es_year(words, y))?;
    Some((format!(" {} {year}", words[d].raw), end))
}

/// "veintidós de septiembre (de dos mil veintiséis)", "primero de mayo".
fn es_date(words: &[Word], i: usize) -> Option<Match> {
    let (day, end) = if words[i].lower == "primero" {
        (1, i + 1)
    } else {
        es_number(words, i).filter(|(day, _)| (1..=31).contains(day))?
    };
    let d = step(words, end - 1).filter(|d| words[*d].lower == "de")?;
    let m = step(words, d).filter(|m| ES_MONTHS.contains(&words[*m].lower.as_str()))?;
    let (year, end) = es_year_after(words, m).unwrap_or((String::new(), m + 1));
    Some(Match::date(end, format!("{day} {} {}{year}", words[d].raw, words[m].raw)))
}

/// "septiembre de dos mil veintiséis" → "septiembre de 2026".
fn es_month_year(words: &[Word], i: usize) -> Option<Match> {
    if !ES_MONTHS.contains(&words[i].lower.as_str()) {
        return None;
    }
    let (year, end) = es_year_after(words, i)?;
    Some(Match::date(end, format!("{}{year}", words[i].raw)))
}

/// "a las tres y media" → "a las 3:30", "a la una menos cuarto" → "a la
/// 12:45", "a las diez de la mañana" → "a las 10 de la mañana".
fn es_time(words: &[Word], i: usize, context: Context) -> Option<Match> {
    let article = words[i].lower.as_str();
    if !matches!(article, "la" | "las") {
        return None;
    }
    let after_time_word = preceding(words, i).is_some_and(|word| {
        matches!(word, "a" | "desde" | "hasta" | "de" | "entre" | "para" | "sobre" | "tipo")
    });
    if !after_time_word && !context.in_range(words, i, &["y", "a", "hasta"]) {
        return None;
    }
    let h = step(words, i)?;
    let hour_word = words[h].lower.as_str();
    let hour = es_word(hour_word).filter(|hour| (1..=24).contains(hour))?;
    // "la una", "las dos": the article agrees with the hour.
    if (article == "la") != (hour == 1) || matches!(hour_word, "un" | "uno") {
        return None;
    }
    let article = words[i].raw;
    let mut time = None;
    if let Some(j) = step(words, h) {
        match words[j].lower.as_str() {
            "y" => {
                if let Some(k) = step(words, j) {
                    time = match words[k].lower.as_str() {
                        "media" => Some((hour, 30, k + 1)),
                        "cuarto" => Some((hour, 15, k + 1)),
                        _ => es_number(words, k)
                            .filter(|(minute, _)| (1..=59).contains(minute) && (minute % 5 == 0 || *minute > 10))
                            .map(|(minute, end)| (hour, minute, end)),
                    };
                }
            }
            "menos" => {
                if let Some(k) = step(words, j) {
                    let before = if words[k].lower == "cuarto" {
                        Some((15, k + 1))
                    } else {
                        es_number(words, k).filter(|(minute, _)| (5..=30).contains(minute) && minute % 5 == 0)
                    };
                    time = before.map(|(minute, end)| (previous_hour(hour), 60 - minute, end));
                }
            }
            _ => {
                time = es_number(words, j)
                    .filter(|(minute, _)| (10..=59).contains(minute))
                    .map(|(minute, end)| (hour, minute, end));
            }
        }
    }
    if let Some((hour, minute, end)) = time {
        return Some(Match::time(end, format!("{article} {hour}:{minute:02}")));
    }
    // A bare hour needs a sign that it is one: "en punto", "de la mañana",
    // "hs", or the end of the clause ("a las tres." but not "a las tres chicas").
    let is = |index: Option<usize>, options: &[&str]| index.is_some_and(|n| options.contains(&words[n].lower.as_str()));
    let confirmed = match step(words, h) {
        None => true,
        Some(j) => {
            let k = step(words, j);
            is(Some(j), &["hs", "h", "horas", "hrs"])
                || (is(Some(j), &["en"]) && is(k, &["punto"]))
                || (is(Some(j), &["hasta", "a", "y"]) && is(k, &["la", "las"]))
                || (is(Some(j), &["de"])
                    && is(k, &["la"])
                    && is(k.and_then(|k| step(words, k)), &["mañana", "tarde", "noche", "madrugada"]))
        }
    };
    confirmed.then(|| Match::time(h + 1, format!("{article} {hour}")))
}

// ---------------------------------------------------------------- French

const FR_MONTHS: [&str; 15] = [
    "janvier", "février", "fevrier", "mars", "avril", "mai", "juin", "juillet", "août", "aout",
    "septembre", "octobre", "novembre", "décembre", "decembre",
];

fn fr_unit(word: &str) -> Option<u32> {
    Some(match word {
        "un" | "une" => 1,
        "deux" => 2,
        "trois" => 3,
        "quatre" => 4,
        "cinq" => 5,
        "six" => 6,
        "sept" => 7,
        "huit" => 8,
        "neuf" => 9,
        _ => return None,
    })
}

/// 0 to 19: "dix-sept", "seize".
fn fr_below_20(words: &[Word], i: usize) -> Option<(u32, usize)> {
    let word = words[i].lower.as_str();
    let value = match word {
        "zéro" | "zero" => 0,
        "dix" => 10,
        "onze" => 11,
        "douze" => 12,
        "treize" => 13,
        "quatorze" => 14,
        "quinze" => 15,
        "seize" => 16,
        _ => return fr_unit(word).map(|unit| (unit, i + 1)),
    };
    if value == 10 {
        if let Some(j) = step(words, i) {
            if let Some(unit) = fr_unit(&words[j].lower).filter(|unit| (7..=9).contains(unit)) {
                return Some((10 + unit, j + 1));
            }
        }
    }
    Some((value, i + 1))
}

/// 0 to 99: "vingt-deux", "trente et un", "soixante-dix", "quatre-vingt-dix-neuf".
fn fr_number(words: &[Word], i: usize) -> Option<(u32, usize)> {
    let word = words[i].lower.as_str();
    if word == "quatre" {
        if let Some(j) = step(words, i).filter(|j| matches!(words[*j].lower.as_str(), "vingt" | "vingts")) {
            if let Some((rest, end)) = step(words, j)
                .and_then(|k| fr_below_20(words, k))
                .filter(|(rest, _)| (1..=19).contains(rest))
            {
                return Some((80 + rest, end));
            }
            return Some((80, j + 1));
        }
    }
    let tens = match word {
        "vingt" => 20,
        "trente" => 30,
        "quarante" => 40,
        "cinquante" => 50,
        "soixante" => 60,
        _ => return fr_below_20(words, i),
    };
    if let Some(j) = step(words, i) {
        let next = words[j].lower.as_str();
        if next == "et" {
            if let Some(k) = step(words, j) {
                match words[k].lower.as_str() {
                    "un" | "une" => return Some((tens + 1, k + 1)),
                    "onze" if tens == 60 => return Some((71, k + 1)),
                    _ => {}
                }
            }
        }
        if tens == 60 {
            if let Some((rest, end)) = fr_below_20(words, j).filter(|(rest, _)| (10..=19).contains(rest)) {
                return Some((60 + rest, end));
            }
        }
        if let Some(unit) = fr_unit(next).filter(|unit| (2..=9).contains(unit)) {
            return Some((tens + unit, j + 1));
        }
    }
    Some((tens, i + 1))
}

/// "deux mille vingt-six", "mille neuf cent quatre-vingt-dix-neuf".
fn fr_year(words: &[Word], i: usize) -> Option<(u32, usize)> {
    let (thousands, mut end) = match words[i].lower.as_str() {
        "mille" | "mil" => (1, i + 1),
        word => {
            let thousands = fr_unit(word).filter(|value| *value >= 2)?;
            let j = step(words, i).filter(|j| matches!(words[*j].lower.as_str(), "mille" | "mil"))?;
            (thousands, j + 1)
        }
    };
    let mut value = thousands * 1000;
    if let Some(j) = step(words, end - 1) {
        let word = words[j].lower.as_str();
        if matches!(word, "cent" | "cents") {
            value += 100;
            end = j + 1;
        } else if let Some(unit) = fr_unit(word).filter(|unit| *unit >= 2) {
            if let Some(k) = step(words, j).filter(|k| matches!(words[*k].lower.as_str(), "cent" | "cents")) {
                value += unit * 100;
                end = k + 1;
            }
        }
    }
    if let Some(j) = step(words, end - 1) {
        if let Some((rest, after)) = fr_number(words, j).filter(|(rest, _)| *rest > 0) {
            value += rest;
            end = after;
        }
    }
    (1000..=2999).contains(&value).then_some((value, end))
}

/// "vingt-deux septembre (deux mille vingt-six)", "premier mai" → "1er mai".
fn fr_date(words: &[Word], i: usize) -> Option<Match> {
    let (day, end) = if words[i].lower == "premier" {
        (1, i + 1)
    } else {
        fr_number(words, i).filter(|(day, _)| (1..=31).contains(day))?
    };
    let m = step(words, end - 1).filter(|m| FR_MONTHS.contains(&words[*m].lower.as_str()))?;
    let day = if day == 1 { "1er".to_string() } else { day.to_string() };
    let mut text = format!("{day} {}", words[m].raw);
    let mut end = m + 1;
    if let Some((year, after)) = step(words, m).and_then(|y| fr_year(words, y)) {
        text = format!("{text} {year}");
        end = after;
    }
    Some(Match::date(end, text))
}

/// "mai deux mille vingt-six" → "mai 2026".
fn fr_month_year(words: &[Word], i: usize) -> Option<Match> {
    if !FR_MONTHS.contains(&words[i].lower.as_str()) {
        return None;
    }
    let (year, end) = step(words, i).and_then(|y| fr_year(words, y))?;
    Some(Match::date(end, format!("{} {year}", words[i].raw)))
}

/// "neuf heures trente" → "9 h 30", "deux heures et demie" → "2 h 30",
/// "à neuf heures" → "à 9 h" ("pendant deux heures" is a duration).
fn fr_time(words: &[Word], i: usize, context: Context) -> Option<Match> {
    let (hour, end) = fr_number(words, i).filter(|(hour, _)| *hour <= 24)?;
    let j = step(words, end - 1).filter(|j| matches!(words[*j].lower.as_str(), "heure" | "heures"))?;
    let mut time = None;
    if let Some(k) = step(words, j) {
        match words[k].lower.as_str() {
            "et" => {
                if let Some(n) = step(words, k) {
                    time = match words[n].lower.as_str() {
                        "demie" | "demi" => Some((hour, 30, n + 1)),
                        "quart" => Some((hour, 15, n + 1)),
                        _ => None,
                    };
                }
            }
            "moins" => {
                if let Some(n) = step(words, k) {
                    let quarter = (if words[n].lower == "le" { step(words, n) } else { Some(n) })
                        .filter(|q| words[*q].lower == "quart");
                    let before = match quarter {
                        Some(q) => Some((15, q + 1)),
                        None => fr_number(words, n).filter(|(minute, _)| (5..=30).contains(minute) && minute % 5 == 0),
                    };
                    time = before.map(|(minute, end)| (previous_hour(hour), 60 - minute, end));
                }
            }
            _ => {
                time = fr_number(words, k)
                    .filter(|(minute, _)| (1..=59).contains(minute))
                    .map(|(minute, end)| (hour, minute, end));
            }
        }
    }
    if let Some((hour, minute, end)) = time {
        return Some(Match::time(end, format!("{hour} h {minute:02}")));
    }
    let after_time_word = preceding(words, i)
        .is_some_and(|word| matches!(word, "à" | "vers" | "dès" | "avant" | "jusqu'à" | "jusqu’à" | "pour"));
    (after_time_word || context.in_range(words, i, &["à", "et"]))
        .then(|| Match::time(j + 1, format!("{hour} h")))
}

// ---------------------------------------------------------------- Lines

type Matcher = fn(&[Word], usize, Context) -> Option<Match>;

const MATCHERS: &[Matcher] = &[
    |words, i, _| en_half_quarter(words, i),
    |words, i, _| de_half_quarter(words, i),
    |words, i, _| en_month_date(words, i),
    |words, i, _| en_ordinal_date(words, i),
    |words, i, _| de_date(words, i),
    |words, i, _| de_month_year(words, i),
    |words, i, _| es_date(words, i),
    |words, i, _| es_month_year(words, i),
    |words, i, _| fr_date(words, i),
    |words, i, _| fr_month_year(words, i),
    en_time,
    de_clock,
    es_time,
    fr_time,
];

fn convert_line(line: &str) -> String {
    let tokens: Vec<&str> = line.split_whitespace().collect();
    let words = words_of(&tokens);
    let mut out: Vec<String> = Vec::with_capacity(tokens.len());
    let mut context = Context::default();
    let mut changed = false;
    let mut i = 0;
    while i < words.len() {
        let found = MATCHERS.iter().find_map(|matcher| {
            matcher(&words, i, context).filter(|found| found.end > i && words[found.end - 1].ends)
        });
        if let Some(found) = found {
            let (first, last) = (&words[i], &words[found.end - 1]);
            out.push(format!("{}{}{}", first.lead, found.text, last.tail));
            context.last_time_end = found.time.then_some(found.end);
            changed = true;
            i = found.end;
            continue;
        }
        let token = words[i].token;
        out.push(tokens[token].to_string());
        while i < words.len() && words[i].token == token {
            i += 1;
        }
    }
    if changed {
        out.join(" ")
    } else {
        line.to_string()
    }
}

/// `text` with spoken times and dates written in digits. Lines without one
/// come back unchanged.
pub fn times_and_dates_as_digits(text: &str) -> String {
    text.split('\n').map(convert_line).collect::<Vec<_>>().join("\n")
}

/// A dictation transcript with spoken times and dates in digits, in its text
/// and segments.
pub fn digits_for_dictation(mut transcript: TranscriptResult) -> TranscriptResult {
    transcript.plain_text = times_and_dates_as_digits(&transcript.plain_text);
    transcript.full_text = times_and_dates_as_digits(&transcript.full_text);
    for segment in &mut transcript.segments {
        segment.text = times_and_dates_as_digits(&segment.text);
    }
    transcript
}

#[cfg(test)]
mod tests {
    use super::times_and_dates_as_digits as digits;

    fn check(cases: &[(&str, &str)]) {
        for (spoken, written) in cases {
            assert_eq!(digits(spoken), *written, "for {spoken:?}");
        }
    }

    #[test]
    fn english_times() {
        check(&[
            (
                "The appointment starts at nine thirty and ends at eleven.",
                "The appointment starts at 9:30 and ends at 11.",
            ),
            ("Call me at three p.m. tomorrow.", "Call me at 3 p.m. tomorrow."),
            ("It ends at five forty-five PM.", "It ends at 5:45 PM."),
            ("We meet at seven o'clock.", "We meet at 7 o'clock."),
            ("Lunch is at half past twelve.", "Lunch is at 12:30."),
            ("It starts at a quarter to four.", "It starts at 3:45."),
            ("Open from three thirty to five.", "Open from 3:30 to 5."),
            ("Be there by eight oh five", "Be there by 8:05"),
            ("Landing at twenty one fifteen.", "Landing at 21:15."),
        ]);
    }

    #[test]
    fn english_dates() {
        check(&[
            (
                "Today is September twenty second, twenty twenty six.",
                "Today is September 22nd, 2026.",
            ),
            ("Today is September 22nd, twenty twenty six.", "Today is September 22nd, 2026."),
            ("the first of May two thousand and five", "the 1st of May 2005"),
            ("on the twenty-second of September", "on the 22nd of September"),
            ("Since September twenty twenty six we", "Since September 2026 we"),
            ("Born on March three, nineteen ninety nine.", "Born on March 3, 1999."),
            ("Due on the third of March.", "Due on the 3rd of March."),
            ("It was the twelfth December", "It was the 12th December"),
        ]);
    }

    #[test]
    fn english_numbers_that_are_no_time_or_date_keep_their_words() {
        for text in [
            "I have three kids and one of them is thirty.",
            "May one ask a question?",
            "In June two people came.",
            "Look at three options first.",
            "One by one.",
            "First of all, thanks.",
            "we will march two miles",
            "the second time at three thirty-year-olds",
        ] {
            assert_eq!(digits(text), text);
        }
    }

    #[test]
    fn german_times_and_dates() {
        check(&[
            (
                "Heute ist der zweiundzwanzigste September zweitausendsechsundzwanzig.",
                "Heute ist der 22. September 2026.",
            ),
            (
                "Der Termin beginnt um neun Uhr dreißig und endet um elf Uhr.",
                "Der Termin beginnt um 9:30 Uhr und endet um 11 Uhr.",
            ),
            ("Wir sehen uns am ersten Mai.", "Wir sehen uns am 1. Mai."),
            ("am dritten Oktober zweitausend sechsundzwanzig", "am 3. Oktober 2026"),
            ("im März zwanzig sechsundzwanzig", "im März 2026"),
            ("Treffen um halb drei", "Treffen um 2:30"),
            ("Viertel nach acht oder Viertel vor zwölf", "8:15 oder 11:45"),
            ("um neun dreißig treffen wir uns", "um 9:30 treffen wir uns"),
            ("Komm um elf.", "Komm um 11."),
            ("von neun Uhr bis siebzehn Uhr", "von 9 Uhr bis 17 Uhr"),
            ("ab ein Uhr", "ab 1 Uhr"),
            ("am einunddreißigsten Dezember", "am 31. Dezember"),
        ]);
    }

    #[test]
    fn german_numbers_that_are_no_time_or_date_keep_their_words() {
        for text in [
            "Ich habe eine Uhr gekauft.",
            "Es geht um zwei Prozent.",
            "Drei Leute kamen um ein bisschen zu reden.",
            "Die erste Woche war gut.",
            "Im Mai zweitausend Euro ausgegeben.",
            "halb so viel",
        ] {
            assert_eq!(digits(text), text);
        }
    }

    #[test]
    fn spanish_times_and_dates() {
        check(&[
            ("Nos vemos a las tres y media.", "Nos vemos a las 3:30."),
            (
                "el veintidós de septiembre de dos mil veintiséis",
                "el 22 de septiembre de 2026",
            ),
            ("a la una menos cuarto", "a la 12:45"),
            ("a las diez de la mañana", "a las 10 de la mañana"),
            ("a las nueve treinta", "a las 9:30"),
            ("el primero de mayo", "el 1 de mayo"),
            ("el treinta y uno de diciembre", "el 31 de diciembre"),
            ("en marzo de mil novecientos noventa y nueve", "en marzo de 1999"),
            ("desde las ocho hasta las cinco.", "desde las 8 hasta las 5."),
        ]);
    }

    #[test]
    fn spanish_numbers_that_are_no_time_or_date_keep_their_words() {
        for text in ["Las tres chicas vinieron.", "a las tres chicas les dije", "uno de ellos"] {
            assert_eq!(digits(text), text);
        }
    }

    #[test]
    fn french_times_and_dates() {
        check(&[
            ("Rendez-vous à neuf heures trente.", "Rendez-vous à 9 h 30."),
            ("Demain c'est le premier mai.", "Demain c'est le 1er mai."),
            (
                "le vingt-deux septembre deux mille vingt-six",
                "le 22 septembre 2026",
            ),
            ("à deux heures et demie", "à 2 h 30"),
            ("vers onze heures moins le quart", "vers 10 h 45"),
            ("en mai mille neuf cent quatre-vingt-dix-neuf", "en mai 1999"),
            ("le soixante-dix", "le soixante-dix"),
        ]);
    }

    #[test]
    fn french_durations_keep_their_words() {
        for text in ["Pendant deux heures.", "deux personnes"] {
            assert_eq!(digits(text), text);
        }
    }

    #[test]
    fn line_breaks_and_untouched_text_survive() {
        assert_eq!(
            digits("Hallo  zusammen,\n\num halb drei geht's los."),
            "Hallo  zusammen,\n\num 2:30 geht's los."
        );
        assert_eq!(digits(""), "");
        assert_eq!(digits("Nothing here."), "Nothing here.");
    }
}
