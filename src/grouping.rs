//! Keys that decide which artist, album and search texts are "the same". They only group and search; tags never change.

use std::cmp::Reverse;
use std::collections::{HashMap, HashSet};
use std::sync::LazyLock;

use regex::Regex;
use unicode_normalization::UnicodeNormalization;
use unicode_properties::{GeneralCategory, GeneralCategoryGroup, UnicodeGeneralCategory};

/// Zero-width characters, joiners, direction marks, soft hyphen, BOM. Those above the BMP (flag emoji tags) stay.
fn is_invisible(c: char) -> bool {
    !c.is_ascii() && c <= '\u{FFFF}' && c.general_category() == GeneralCategory::Format
}

fn simplified(text: &str) -> String {
    let mut result = String::with_capacity(text.len());
    for word in text.split_whitespace() {
        if !result.is_empty() {
            result.push(' ');
        }
        result.push_str(word);
    }
    result
}

/// The text for display: invisible characters removed and whitespace collapsed, otherwise as tagged.
pub fn tidy(text: &str) -> String {
    if text.is_ascii() {
        return simplified(text);
    }
    simplified(
        &text
            .chars()
            .filter(|&c| !is_invisible(c))
            .collect::<String>(),
    )
}

fn plain_punctuation(c: char) -> char {
    match c {
        '\u{2018}'..='\u{201B}' | '\u{2032}' | '\u{02BC}' | '\u{00B4}' | '`' => '\'',
        '\u{201C}'..='\u{201F}' | '\u{2033}' => '"',
        '\u{2010}'..='\u{2015}' | '\u{2212}' => '-',
        _ => c,
    }
}

/// The combining diacritical blocks. Marks of other scripts change the letter and are kept.
fn is_diacritic_mark(c: char) -> bool {
    matches!(c, '\u{0300}'..='\u{036F}' | '\u{1AB0}'..='\u{1AFF}' | '\u{1DC0}'..='\u{1DFF}'
        | '\u{20D0}'..='\u{20FF}' | '\u{FE20}'..='\u{FE2F}')
}

/// Full Unicode case folding. Going through upper case also folds the likes of final sigma and sharp s.
pub(crate) fn case_fold(text: &str) -> String {
    if text.is_ascii() {
        return text.to_ascii_lowercase();
    }
    let mut result = String::with_capacity(text.len());
    for c in text.chars() {
        if c.is_ascii() {
            result.push(c.to_ascii_lowercase());
        } else if c == 'ı' {
            result.push(c); // its upper case is a plain I, but it is its own letter
        } else {
            let upper = c.to_lowercase().flat_map(char::to_uppercase);
            result.extend(upper.flat_map(char::to_lowercase));
        }
    }
    result
}

/// Drops the accents of Latin and Greek letters. Cyrillic keeps its marks: Й and И, Ё and Е are different letters.
fn without_accents(text: &str) -> String {
    let mut base = '\0';
    let kept = text.nfkd().filter(|&c| {
        if is_diacritic_mark(c) {
            return matches!(base, '\u{0400}'..='\u{052F}');
        }
        base = c;
        true
    });
    kept.nfc().filter(|&c| !is_invisible(c)).collect() // NFC puts Hangul and kana back together
}

/// The text of a name before the "and" mapping and the stripping.
fn folded_text(text: &str) -> String {
    if text.is_ascii() {
        return simplified(&text.replace('`', "'")).to_ascii_lowercase();
    }
    let mut plain = String::with_capacity(text.len());
    for c in text.chars().filter(|&c| !is_invisible(c)) {
        match c {
            '…' => plain.push_str("..."),
            _ => plain.push(plain_punctuation(c)),
        }
    }
    let folded = case_fold(&simplified(&without_accents(&plain)));
    let mut result = String::with_capacity(folded.len());
    for c in folded.chars() {
        // Letters without a decomposition that are spelled with plain letters elsewhere.
        match c {
            'ø' => result.push('o'),
            'æ' => result.push_str("ae"),
            'œ' => result.push_str("oe"),
            'ß' => result.push_str("ss"),
            'ł' => result.push('l'),
            'đ' => result.push('d'),
            'þ' => result.push_str("th"),
            _ => result.push(c),
        }
    }
    result
}

/// A word "and" between two others is the same as " & "; at either end of the text it is left alone.
fn ampersand_for_and(folded: String) -> String {
    if !folded.contains(" and ") {
        return folded;
    }
    let mut words: Vec<&str> = folded.split(' ').collect();
    let last = words.len() - 1;
    for word in &mut words[1..last] {
        if *word == "and" {
            *word = "&";
        }
    }
    words.join(" ")
}

fn is_letter_or_number(c: char) -> bool {
    if c.is_ascii() {
        return c.is_ascii_alphanumeric();
    }
    matches!(
        c.general_category_group(),
        GeneralCategoryGroup::Letter | GeneralCategoryGroup::Number
    )
}

/// Only the letters and numbers of any script with their combining marks. A text with none ("!!!", "÷") keeps its
/// characters, so that such names do not all become one empty key.
fn letters_and_numbers(text: &str) -> String {
    let belongs = |c: &char| {
        is_letter_or_number(*c)
            || (!c.is_ascii() && c.general_category_group() == GeneralCategoryGroup::Mark)
    };
    let result: String = text.chars().filter(belongs).collect();
    if result.is_empty() {
        text.to_owned()
    } else {
        result
    }
}

/// Grouping key of a name or title: "AC/DC", "ac-dc" and "ACDC" share one, and so do "Motörhead" and "Motorhead", and
/// "Simon & Garfunkel" and "Simon and Garfunkel". Empty text gives an empty key.
pub fn key(text: &str) -> String {
    letters_and_numbers(&ampersand_for_and(folded_text(text)))
}

/// What a search matches against: the key, and for a text with " & " also the key with "and" for the ampersand, so that
/// "simon and" and "simon &" both find Simon & Garfunkel while a search for "and" still finds "Band".
pub fn search_text(text: &str) -> String {
    let mapped = ampersand_for_and(folded_text(text));
    let mut result = letters_and_numbers(&mapped);
    if mapped.contains(" & ") {
        result.push('\n');
        result.push_str(&letters_and_numbers(&mapped.replace(" & ", " and ")));
    }
    result
}

/// The valid MusicBrainz ids (UUIDs) in the text, lowercase and without repeats, in order. Everything else is ignored.
pub fn music_brainz_ids(text: &str) -> Vec<String> {
    let mut ids = Vec::new();
    for word in text.split(|c: char| !c.is_ascii_hexdigit() && c != '-') {
        if word.len() == 36 && word.split('-').map(str::len).eq([8, 4, 4, 4, 12]) {
            let id = word.to_ascii_lowercase();
            if !ids.contains(&id) {
                ids.push(id);
            }
        }
    }
    ids
}

/// An artist credit split into the main artist and the featured artists; `featured` is empty when nothing was split.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FeaturedCredit {
    pub main: String,
    pub featured: String,
}

fn regex(pattern: &str) -> Regex {
    Regex::new(pattern).expect("constant pattern")
}

/// For a credit that ends in a bare "feat" or "ft" with a name before it ("Little Feat"): the key of the whole credit,
/// to be passed in the `whole_bare_names` of `split_featured`.
pub fn bare_feat_name(credit: &str) -> Option<String> {
    static TRAILING_WORD: LazyLock<Regex> = LazyLock::new(|| regex(r"(?i)\s+(?:feat|ft)\s*$"));
    let word = TRAILING_WORD.find(credit)?;
    (!credit[..word.start()].trim().is_empty()).then(|| key(credit))
}

/// "X feat. Y", "X ft. Y", "X featuring Y", "X (feat Y)" and "X [ft Y]" in any case give main "X" and featured "Y". The
/// bare words split too ("X Feat Y"), except in band names that contain the word ("Little Feat & Friends") and when
/// `whole_bare_names` holds the key of the text up to and including the word. Nothing else is split, and credits that
/// would leave no main artist are returned whole.
pub fn split_featured(credit: &str, whole_bare_names: &HashSet<String>) -> FeaturedCredit {
    static FEATURED: LazyLock<Regex> = LazyLock::new(|| {
        regex(concat!(
            r"(?i)(?:\s*[(\[]\s*(?:featuring|feat|ft)\b(?:\.\s*|\s+)(.+?)\s*[)\]]\s*$)",
            r"|(?:\s+(?:featuring\b(?:\.\s*|\s+)|(?:feat|ft)\.\s*)(.+)\n?$)"
        ))
    });
    static BARE_WORD: LazyLock<Regex> = LazyLock::new(|| regex(r"(?i)\s+(?:feat|ft)\b"));

    let split = |main: &str, featured: &str| FeaturedCredit {
        main: main.to_owned(),
        featured: featured.to_owned(),
    };
    let dotted = FEATURED.captures(credit).and_then(|captures| {
        let guest = captures.get(1).or(captures.get(2))?;
        Some((captures.get(0)?.start(), guest.as_str().trim()))
    });
    // The leftmost split wins, but a bare word is passed over when the text up to and including it is a whole name.
    for word in BARE_WORD.find_iter(credit) {
        if dotted.is_some_and(|(start, _)| word.start() >= start) {
            break;
        }
        let rest = &credit[word.end()..];
        let (main, guest) = (credit[..word.start()].trim(), rest.trim());
        if !rest.starts_with(char::is_whitespace) || main.is_empty() || guest.is_empty() {
            continue;
        }
        let base = key(&credit[..word.end()]);
        if base == "littlefeat" || whole_bare_names.contains(&base) {
            continue;
        }
        return split(main, guest);
    }
    match dotted {
        Some((start, guest)) if !guest.is_empty() && !credit[..start].trim().is_empty() => {
            split(credit[..start].trim(), guest)
        }
        _ => split(credit, ""),
    }
}

/// The artist name without a trailing " - Topic" (any case, any dash with spaces around it), as YouTube Music tags
/// artists. A name that is only "Topic" is returned as it is.
pub fn without_topic_suffix(name: &str) -> String {
    let plain = tidy(name);
    let artist = || {
        let cut = plain.len().checked_sub(" topic".len())?;
        if !plain.get(cut..)?.eq_ignore_ascii_case(" topic") {
            return None;
        }
        let rest = &plain[..cut];
        let dash = rest.chars().next_back()?;
        if dash != '\u{2212}' && dash.general_category() != GeneralCategory::DashPunctuation {
            return None;
        }
        let artist = rest[..rest.len() - dash.len_utf8()]
            .strip_suffix(' ')?
            .trim();
        (!artist.is_empty()).then(|| artist.to_owned())
    };
    artist().unwrap_or_else(|| name.to_owned())
}

/// Picks the label of a group out of its spellings (spelling -> number of tracks): most uppercase letters, then more
/// tracks, then more punctuation, then more non-ASCII letters, then the lexically smallest.
pub fn choose_label(variants: &HashMap<String, usize>) -> String {
    let count = |text: &str, test: fn(char) -> bool| text.chars().filter(|&c| test(c)).count();
    let rank = |(text, tracks): &(&String, &usize)| {
        (
            count(text, |c| {
                c.general_category() == GeneralCategory::UppercaseLetter
            }),
            **tracks,
            count(text, |c| !is_letter_or_number(c) && !c.is_whitespace()),
            count(text, |c| {
                !c.is_ascii() && c.general_category_group() == GeneralCategoryGroup::Letter
            }),
        )
    };
    let best = variants
        .iter()
        .max_by_key(|variant| (rank(variant), Reverse(variant.0)));
    best.map(|(text, _)| text.clone()).unwrap_or_default()
}
