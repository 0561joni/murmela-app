//! Phonetic keys for matching dictionary terms the engine misheard (plan E3).
//!
//! Each key maps letters that sound alike to the same symbols, so "Weisgerber"
//! and "Weißgerber", or "percentil" and "Perzentil", end up close:
//! - German: Kölner Phonetik;
//! - English: a Metaphone-style key;
//! - French and Spanish: a simplified key (accents folded, silent h, c/k/qu
//!   → k, …).
//!
//! The keys only rank candidates; `vocabulary.rs` decides with a cost that
//! also weighs the spelling.

/// Lower case, accents and ß folded, letters only.
pub fn fold(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    for ch in text.chars().flat_map(char::to_lowercase) {
        match ch {
            'ß' => out.push_str("ss"),
            'æ' => out.push_str("ae"),
            'œ' => out.push_str("oe"),
            'à' | 'á' | 'â' | 'ã' | 'ä' | 'å' | 'ā' => out.push('a'),
            'ç' | 'č' | 'ć' => out.push('c'),
            'è' | 'é' | 'ê' | 'ë' | 'ē' | 'ě' => out.push('e'),
            'ì' | 'í' | 'î' | 'ï' | 'ī' => out.push('i'),
            'ñ' | 'ń' | 'ň' => out.push('n'),
            'ò' | 'ó' | 'ô' | 'õ' | 'ö' | 'ø' | 'ō' => out.push('o'),
            'ù' | 'ú' | 'û' | 'ü' | 'ū' | 'ů' => out.push('u'),
            'ý' | 'ÿ' => out.push('y'),
            'š' | 'ś' => out.push('s'),
            'ž' | 'ź' | 'ż' => out.push('z'),
            'ř' => out.push('r'),
            'ł' => out.push('l'),
            c if c.is_ascii_alphabetic() => out.push(c),
            _ => {}
        }
    }
    out
}

/// The phonetic key of `text` for `language` ("de", "en", "fr", "es", …;
/// anything else gets the English key).
pub fn key(text: &str, language: Option<&str>) -> String {
    let language = language
        .map(|code| code.split(['-', '_']).next().unwrap_or(code))
        .unwrap_or("en");
    match language {
        "de" => cologne(text),
        "fr" | "es" | "it" | "pt" => romance(text, language),
        _ => english(text),
    }
}

/// Kölner Phonetik (Postel 1969), as digits.
pub fn cologne(text: &str) -> String {
    let letters: Vec<char> = fold(text).chars().collect();
    let mut codes: Vec<char> = Vec::with_capacity(letters.len() * 2);
    for (index, &letter) in letters.iter().enumerate() {
        let previous = index.checked_sub(1).map(|i| letters[i]);
        let next = letters.get(index + 1).copied();
        let code: &str = match letter {
            'a' | 'e' | 'i' | 'j' | 'o' | 'u' | 'y' => "0",
            'h' => "",
            'b' => "1",
            'p' => {
                if next == Some('h') {
                    "3"
                } else {
                    "1"
                }
            }
            'd' | 't' => {
                if matches!(next, Some('c' | 's' | 'z')) {
                    "8"
                } else {
                    "2"
                }
            }
            'f' | 'v' | 'w' => "3",
            'g' | 'k' | 'q' => "4",
            'c' => {
                let hard_next = matches!(next, Some('a' | 'h' | 'k' | 'o' | 'q' | 'u' | 'x'));
                if index == 0 {
                    if hard_next || matches!(next, Some('l' | 'r')) {
                        "4"
                    } else {
                        "8"
                    }
                } else if hard_next && !matches!(previous, Some('s' | 'z')) {
                    "4"
                } else {
                    "8"
                }
            }
            'x' => {
                if matches!(previous, Some('c' | 'k' | 'q')) {
                    "8"
                } else {
                    "48"
                }
            }
            'l' => "5",
            'm' | 'n' => "6",
            'r' => "7",
            's' | 'z' => "8",
            _ => "",
        };
        codes.extend(code.chars());
    }
    let mut out = String::new();
    for (index, code) in codes.iter().enumerate() {
        if index > 0 && codes[index - 1] == *code {
            continue;
        }
        if *code == '0' && index > 0 {
            continue;
        }
        out.push(*code);
    }
    out
}

fn is_vowel(c: char) -> bool {
    matches!(c, 'a' | 'e' | 'i' | 'o' | 'u')
}

/// A Metaphone-style key: consonant skeleton with English spelling rules,
/// the first letter kept even when it is a vowel.
pub fn english(text: &str) -> String {
    let mut word: Vec<char> = fold(text).chars().collect();
    // Silent or simplified openings.
    let opening: String = word.iter().take(2).collect();
    match opening.as_str() {
        "kn" | "gn" | "pn" | "wr" | "ae" => {
            word.remove(0);
        }
        "wh" => {
            word.remove(1);
        }
        _ => {}
    }
    if word.first() == Some(&'x') {
        word[0] = 's';
    }
    let at = |i: usize| word.get(i).copied();
    let mut out = String::new();
    let mut index = 0;
    while index < word.len() {
        let c = word[index];
        let next = at(index + 1);
        let previous = index.checked_sub(1).and_then(at);
        if previous == Some(c) && c != 'c' {
            index += 1;
            continue;
        }
        let emitted: &str = match c {
            'a' | 'e' | 'i' | 'o' | 'u' => {
                if index == 0 {
                    "a"
                } else {
                    ""
                }
            }
            'b' => {
                if previous == Some('m') && next.is_none() {
                    ""
                } else {
                    "b"
                }
            }
            'c' => {
                if next == Some('i') && at(index + 2) == Some('a') {
                    "x"
                } else if next == Some('h') {
                    index += 1;
                    if previous == Some('s') {
                        "k"
                    } else {
                        "x"
                    }
                } else if matches!(next, Some('i' | 'e' | 'y')) {
                    if previous == Some('s') {
                        ""
                    } else {
                        "s"
                    }
                } else if next == Some('k') {
                    index += 1;
                    "k"
                } else {
                    "k"
                }
            }
            'd' => {
                if next == Some('g') && matches!(at(index + 2), Some('e' | 'i' | 'y')) {
                    index += 1;
                    "j"
                } else {
                    "t"
                }
            }
            'g' => {
                if next == Some('h') && !at(index + 2).is_some_and(is_vowel) {
                    index += 1;
                    ""
                } else if next == Some('n') && (at(index + 2).is_none() || at(index + 2) == Some('s')) {
                    ""
                } else if matches!(next, Some('i' | 'e' | 'y')) {
                    "j"
                } else {
                    "k"
                }
            }
            'h' => {
                if next.is_some_and(is_vowel) && !matches!(previous, Some('c' | 's' | 'p' | 't' | 'g')) {
                    "h"
                } else {
                    ""
                }
            }
            'k' => {
                if previous == Some('c') {
                    ""
                } else {
                    "k"
                }
            }
            'p' => {
                if next == Some('h') {
                    index += 1;
                    "f"
                } else {
                    "p"
                }
            }
            'q' => "k",
            's' => {
                if next == Some('h') {
                    index += 1;
                    "x"
                } else if next == Some('i') && matches!(at(index + 2), Some('o' | 'a')) {
                    "x"
                } else if next == Some('c') && at(index + 2) == Some('h') {
                    index += 2;
                    "sk"
                } else {
                    "s"
                }
            }
            't' => {
                if next == Some('h') {
                    index += 1;
                    "0"
                } else if next == Some('i') && matches!(at(index + 2), Some('o' | 'a')) {
                    "x"
                } else if next == Some('c') && at(index + 2) == Some('h') {
                    ""
                } else {
                    "t"
                }
            }
            'v' => "f",
            'w' | 'y' => {
                if next.is_some_and(is_vowel) {
                    if c == 'w' {
                        "w"
                    } else {
                        "y"
                    }
                } else {
                    ""
                }
            }
            'x' => "ks",
            'z' => "s",
            other if other.is_ascii_alphabetic() => {
                out.push(other);
                ""
            }
            _ => "",
        };
        out.push_str(emitted);
        index += 1;
    }
    dedupe(&out)
}

/// French and Spanish (and other Romance) spelling folded to a consonant
/// skeleton: silent h, c/k/qu → k, soft c/ç → s, ph → f, gn/ñ → n, v → b in
/// Spanish, final silent letters dropped in French.
pub fn romance(text: &str, language: &str) -> String {
    let mut word: Vec<char> = fold(text).chars().collect();
    if language == "fr" {
        // Final silent e, s, t, x, d (one of them).
        if word.len() > 3 && matches!(word.last(), Some('e' | 's' | 't' | 'x' | 'd')) {
            word.pop();
        }
    }
    let at = |i: usize| word.get(i).copied();
    let mut out = String::new();
    let mut index = 0;
    while index < word.len() {
        let c = word[index];
        let next = at(index + 1);
        let emitted: &str = match c {
            'a' | 'e' | 'i' | 'o' | 'u' | 'y' => {
                if index == 0 {
                    "a"
                } else {
                    ""
                }
            }
            'h' => "",
            'c' => {
                if next == Some('h') {
                    index += 1;
                    if language == "es" {
                        "x"
                    } else {
                        "s"
                    }
                } else if matches!(next, Some('e' | 'i' | 'y')) {
                    "s"
                } else {
                    "k"
                }
            }
            'q' => {
                if next == Some('u') {
                    index += 1;
                }
                "k"
            }
            'k' => "k",
            'g' => {
                if next == Some('n') {
                    index += 1;
                    "n"
                } else if matches!(next, Some('e' | 'i' | 'y')) {
                    "j"
                } else {
                    "g"
                }
            }
            'j' => "j",
            'p' => {
                if next == Some('h') {
                    index += 1;
                    "f"
                } else {
                    "p"
                }
            }
            'v' => {
                if language == "es" {
                    "b"
                } else {
                    "v"
                }
            }
            'w' => "v",
            'z' => "s",
            'x' => "ks",
            'l' => {
                if next == Some('l') && language == "es" {
                    index += 1;
                    "y"
                } else {
                    "l"
                }
            }
            other if other.is_ascii_alphabetic() => {
                out.push(other);
                ""
            }
            _ => "",
        };
        out.push_str(emitted);
        index += 1;
    }
    dedupe(&out)
}

fn dedupe(key: &str) -> String {
    let mut out = String::with_capacity(key.len());
    for c in key.chars() {
        if !out.ends_with(c) {
            out.push(c);
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cologne_matches_the_published_examples() {
        assert_eq!(cologne("Müller-Lüdenscheidt"), "65752682");
        assert_eq!(cologne("Wikipedia"), "3412");
        assert_eq!(cologne("Breschnew"), "17863");
        assert_eq!(cologne("Weißgerber"), cologne("Weisgerber"));
        assert_eq!(cologne("Meyer"), cologne("Maier"));
    }

    #[test]
    fn english_keys_group_spellings_that_sound_alike() {
        assert_eq!(english("Smith"), english("Smyth"));
        assert_eq!(english("Clarke"), english("Clark"));
        assert_eq!(english("Philips"), english("Filips"));
        assert_ne!(english("Clark"), english("Spark"));
    }

    #[test]
    fn romance_keys_fold_accents_and_silent_letters() {
        assert_eq!(romance("Lefèvre", "fr"), romance("Lefevre", "fr"));
        assert_eq!(romance("Joaquín", "es"), romance("Joaquin", "es"));
        assert_eq!(romance("Herrera", "es"), romance("Herera", "es"));
        assert_eq!(fold("Özdemir"), "ozdemir");
    }

    #[test]
    fn unknown_languages_use_the_english_key() {
        assert_eq!(key("Clarke", None), english("Clarke"));
        assert_eq!(key("Weißgerber", Some("de-DE")), cologne("Weißgerber"));
    }
}
