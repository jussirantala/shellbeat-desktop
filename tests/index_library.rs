//! Grouping keys, artist and album identity, enabled sources and duplicate selection.

use std::collections::{HashMap, HashSet};
use std::time::{Duration, Instant};

use shellbeat::grouping::{
    bare_feat_name, choose_label, key, music_brainz_ids, search_text, split_featured, tidy,
    without_topic_suffix,
};
use shellbeat::index::{
    AlbumIndex, album_credit, duplicate_winners, enabled_tracks, is_in_folder, name_less,
};
use shellbeat::model::Track;

const ID_A: &str = "11111111-2222-3333-4444-555555555555";
const ID_B: &str = "aaaaaaaa-bbbb-cccc-dddd-eeeeeeeeeeee";
const ID_C: &str = "01234567-89ab-cdef-0123-456789abcdef";
const RELEASE: &str = "99999999-8888-7777-6666-555555555555";

fn track(path: &str, artist: &str, album_artist: &str, album: &str) -> Track {
    Track {
        path: path.into(),
        title: path.into(),
        artist: artist.into(),
        album_artist: album_artist.into(),
        album: album.into(),
        ..Track::default()
    }
}

fn strings(values: &[&str]) -> Vec<String> {
    values.iter().map(|value| value.to_string()).collect()
}

fn label(variants: &[(&str, usize)]) -> String {
    let variants: HashMap<String, usize> = variants
        .iter()
        .map(|(name, count)| (name.to_string(), *count))
        .collect();
    choose_label(&variants)
}

fn split_with(credit: &str, whole: &[&str]) -> String {
    let whole: HashSet<String> = whole
        .iter()
        .filter_map(|name| bare_feat_name(name))
        .collect();
    let split = split_featured(credit, &whole);
    format!("{}|{}", split.main, split.featured)
}

fn split(credit: &str) -> String {
    split_with(credit, &[])
}

#[track_caller]
fn same(a: &str, b: &str) {
    assert_eq!(key(a), key(b));
}

#[track_caller]
fn differ(a: &str, b: &str) {
    assert_ne!(key(a), key(b));
}

/// The first performer's group id.
fn performer(index: &AlbumIndex, row: usize) -> &str {
    &index.artists().performers(row)[0]
}

fn performer_label(index: &AlbumIndex, row: usize) -> &str {
    index.artists().label(performer(index, row))
}

fn sorted(mut rows: Vec<usize>) -> Vec<usize> {
    rows.sort_unstable();
    rows
}

#[test]
fn keys_ignore_case_spacing_and_typography() {
    same("ABBA", "  abba ");
    same("Abba", "A\u{200B}bba");
    same("Guns N\u{2019} Roses", "guns n' roses");
    same("Jay\u{2013}Z", "jay-z");
    same("ＡＢＢＡ", "abba");
    same("Two   Words", "two words");
    same("Wait…", "wait...");
    assert_eq!(key(""), "");
    assert_eq!(key("  \t "), "");
    differ("The Who", "Who"); // there is no "The" handling
    assert_eq!(tidy("  Ab\u{200B}  ba "), "Ab ba");
}

#[test]
fn keys_ignore_accents() {
    same("Motörhead", "Motorhead");
    same("Hääyö", "Haayo");
    same("Beyoncé", "BEYONCE");
    same("Cafe\u{301}", "Café"); // decomposed and composed forms
    same("Ørjan", "Orjan");
    same("Søren Æble", "Soren Aeble");
    same("œuvre", "oeuvre");
    same("Straße", "Strasse");
    same("STRAẞE", "Strasse");
    same("Łódź", "Lodz");
    same("Đorđe", "Dorde");
    same("Þor", "thor");
    same("İstanbul", "istanbul");
    same("ΟΔΟΣ", "οδος"); // final sigma
    // Letters of other scripts keep what makes them different.
    differ("Йо", "Ио");
    differ("か", "が");
    assert_eq!(key("가"), "가");
    differ("कि", "क");
    differ("Motörhead", "Motorhed");
}

#[test]
fn keys_drop_punctuation() {
    same("AC/DC", "ACDC");
    same("AC-DC", "AC DC");
    assert_eq!(key("ac/dc"), "acdc");
    assert_eq!(key("1200 Mic's"), "1200mics");
    same("1200 Mic's", "1200 Mics");
    same("Guns N' Roses", "Guns N Roses");
    same("Earth, Wind & Fire", "earth wind and fire");
    differ("AC/DC", "AC/DC 2");
    differ("Blink-182", "Blink-183");
    differ("Earth, Wind & Fire", "Earth");
    assert_eq!(key("Мелодия"), "мелодия");
    assert_eq!(key("宇多 - か"), "宇多か");
    assert_eq!(key("कि"), "कि"); // Devanagari keeps its vowel sign
    assert_eq!(key("\u{20000} x"), "\u{20000}x"); // a letter outside the BMP
    // Names without a letter or a number keep their characters, so they do not become one group.
    assert_eq!(key("!!!"), "!!!");
    assert_eq!(key("÷"), "÷");
    same("!!!", "  !!! ");
    differ("!!!", "???");
    assert!(!key(" - ").is_empty());
    assert_eq!(search_text("AC/DC"), "acdc");
    assert_eq!(
        search_text("Simon & Garfunkel"),
        "simongarfunkel\nsimonandgarfunkel"
    );
}

#[test]
fn a_standalone_and_is_an_ampersand() {
    same("Simon & Garfunkel", "Simon and Garfunkel");
    same("Simon AND Garfunkel", "simon & garfunkel");
    same("Earth, Wind & Fire", "earth, wind and fire");
    same("A and B and C", "A & B & C");
    same("a and and b", "a & & b");
    differ("Sandy Landy", "S & y L & y");
    assert_eq!(key("Band"), "band");
    assert_eq!(key("Brand New"), "brandnew");
    assert_eq!(key("And One"), "andone");
    assert_eq!(key("Dance and"), "danceand");
    assert_eq!(key("AC&DC"), "acdc");
    same("Hall &Oates", "Hall and Oates");
    // "n'" and "ja" are not conjunctions here.
    differ("Guns n' Roses", "Guns and Roses");
    differ("Tom ja Jerry", "Tom and Jerry");
    differ("Rock n Roll", "Rock and Roll");
}

#[test]
fn labels() {
    assert_eq!(label(&[("abba", 5), ("ABBA", 1), ("Abba", 9)]), "ABBA");
    assert_eq!(label(&[("Abba", 1), ("AbbA", 3)]), "AbbA");
    assert_eq!(label(&[("Aa", 1), ("aA", 1)]), "Aa");
    assert_eq!(label(&[("Motörhead", 1), ("Motorhead", 1)]), "Motörhead");
    assert_eq!(label(&[("AC/DC", 5), ("ACDC", 1)]), "AC/DC");
    assert_eq!(label(&[("AC/DC", 1), ("ACDC", 1), ("AC-DC", 1)]), "AC-DC");
    assert_eq!(label(&[("AC/DC", 2), ("ACDC", 1)]), "AC/DC");
    assert_eq!(
        label(&[("Guns N Roses", 1), ("Guns N' Roses", 1)]),
        "Guns N' Roses"
    );
    assert_eq!(label(&[("ACDC", 1), ("AC/DC", 1)]), "AC/DC");
    assert_eq!(label(&[]), "");
}

#[test]
fn featured_credits_split() {
    assert_eq!(
        split("Daft Punk feat. Pharrell Williams"),
        "Daft Punk|Pharrell Williams"
    );
    for credit in [
        "Daft Punk Feat Pharrell",
        "Daft Punk ft. Pharrell",
        "Daft Punk FT Pharrell",
        "Daft Punk featuring Pharrell",
        "Daft Punk (feat. Pharrell)",
        "Daft Punk (Feat Pharrell)",
        "Daft Punk [FT Pharrell]",
        "Daft Punk [ft. Pharrell]",
        "Daft Punk (featuring Pharrell)",
        "  Daft Punk  feat.  Pharrell  ",
    ] {
        assert_eq!(split(credit), "Daft Punk|Pharrell", "{credit}");
    }
    assert_eq!(
        split("Daft Punk featuring Pharrell & Nile"),
        "Daft Punk|Pharrell & Nile"
    );
    assert_eq!(split("5Lan FEAT Handy"), "5Lan|Handy");
    assert_eq!(split("5Lan ft Handy & Co"), "5Lan|Handy & Co");
    assert_eq!(split("  5Lan   Feat   Handy "), "5Lan|Handy");
    assert_eq!(split("A Feat B feat. C"), "A|B feat. C");
    assert_eq!(split("A feat. B Feat C"), "A|B Feat C");
    assert_eq!(split("Little Feat feat. Somebody"), "Little Feat|Somebody");
    assert_eq!(split("Little Feat Feat Somebody"), "Little Feat|Somebody");
    for whole in [
        "",
        "Little Feat",
        "Little Feat & Friends",
        "little feat and friends",
        "Daft Punk",
        "Defeat",
        "Defeat Handy",
        "Soft Machine",
        "Left feather",
        "Ft Lauderdale",
        "Feat Handy",
        "feat. Nobody",
        "Band ft.",
        "A, B & C / D and E",
        "Artist Feat",
        "Artist Ft",
        "Artist feat ",
        "Artist Featured Handy",
    ] {
        assert_eq!(split(whole), format!("{whole}|"));
    }
}

#[test]
fn a_whole_bare_name_is_not_split() {
    assert_eq!(bare_feat_name("Artist Feat"), Some(key("artist feat")));
    assert_eq!(bare_feat_name("Artist ft "), Some(key("Artist Ft")));
    for other in ["Feat", "Artist Feat Y", "Artist feat."] {
        assert_eq!(bare_feat_name(other), None);
    }
    assert_eq!(
        split_with("Artist Feat Y", &["Artist Feat"]),
        "Artist Feat Y|"
    );
    assert_eq!(split_with("Other Feat Y", &["Artist Feat"]), "Other|Y");
}

#[test]
fn topic_suffix() {
    for name in [
        "Aaliyah - Topic",
        "Aaliyah - TOPIC",
        "Aaliyah  -  topic ",
        "Aaliyah – Topic",
        "Aaliyah — Topic",
        "Aaliyah",
    ] {
        assert_eq!(without_topic_suffix(name), "Aaliyah");
    }
    assert_eq!(
        without_topic_suffix("Earth, Wind & Fire - Topic"),
        "Earth, Wind & Fire"
    );
    for name in [
        "Topic",
        "- Topic",
        "Aaliyah-Topic",
        "Aaliyah Topic",
        "Aaliyah - Topics",
        "Topic - Aaliyah",
        "",
        "ä topic",
    ] {
        assert_eq!(without_topic_suffix(name), name);
    }
}

#[test]
fn music_brainz_id_lists() {
    assert_eq!(
        music_brainz_ids(&format!("{ID_A}/{ID_B};{ID_A} junk")),
        [ID_A, ID_B]
    );
    assert_eq!(
        music_brainz_ids("  AAAAAAAA-BBBB-CCCC-DDDD-EEEEEEEEEEEE "),
        [ID_B]
    );
    assert!(music_brainz_ids("not-an-id 1234 11111111-2222-3333-4444-55555555555").is_empty());
    assert!(music_brainz_ids(&format!("fa{ID_A}")).is_empty());
    assert!(music_brainz_ids("").is_empty());
}

#[test]
fn names_order_without_case_and_unknown_last() {
    assert!(name_less("abba", "Beatles") && name_less("ABBA", "beatles"));
    assert!(name_less("ABBA", "abba") && !name_less("abba", "ABBA"));
    assert!(name_less("z", "") && !name_less("", "z") && !name_less("", ""));
    assert!(name_less("ärla", "Öl") && !name_less("Öl", "ärla"));
    assert_eq!(album_credit(&track("", "A", "", "")), "A");
    assert_eq!(album_credit(&track("", "A", "B", "")), "B");
}

#[test]
fn spellings_share_artist_and_album() {
    let numbered = |path, artist, album, number| Track {
        number,
        ..track(path, artist, "", album)
    };
    let mut tracks = vec![
        numbered("/m/abba/1.mp3", "Abba", "Gold", 1),
        numbered("/m/abba/2.mp3", "ABBA", "GOLD", 2),
        numbered("/m/abba/3.mp3", " abba ", "gold ", 3),
        numbered("/m/other/1.mp3", "Other", "Gold", 1),
    ];
    let index = AlbumIndex::rebuild(&tracks);
    let listed = index.artists().listed();
    assert_eq!(listed.len(), 2);
    assert_eq!(performer_label(&index, 0), "ABBA");
    assert_eq!(index.artists().performers(0), index.artists().performers(2));
    let abba = index.keys_for_artist("abba");
    assert_eq!(abba.len(), 1);
    assert_eq!(index.rows(&abba[0]), [0, 1, 2]);
    assert_eq!(index.album_label(&abba[0]), "GOLD");
    assert_ne!(index.key_for_row(3), index.key_for_row(0)); // the same title by another artist is another album
    assert_eq!(index.keys_for_artist("ABBA"), abba);
    assert_eq!(
        index.keys_for_artist(&listed[0]).len() + index.keys_for_artist(&listed[1]).len(),
        2
    );
    assert_eq!(index.rows_for_artist("Abba"), [0, 1, 2]);
    assert!(
        index.keys_for_artist("Nobody").is_empty() && index.rows_for_artist("Nobody").is_empty()
    );
    assert!(
        index.matches(0, &key("GOLD"))
            && index.matches(1, &key("abba"))
            && !index.matches(3, &key("abba"))
    );
    assert!(index.matches(3, ""));

    // A different folder with the same artist and title is the same album.
    tracks.push(numbered("/m/live/1.mp3", "Abba", "Gold", 1));
    let index = AlbumIndex::rebuild(&tracks);
    assert_eq!(
        (
            index.keys_for_artist("abba").len(),
            index.rows_for_artist("abba").len()
        ),
        (1, 4)
    );
    // Known conflicting years keep the folders apart; a folder without a year joins the first one.
    for t in &mut tracks[..3] {
        t.year = 1976;
    }
    tracks[4].year = 1992;
    assert_eq!(
        AlbumIndex::rebuild(&tracks).keys_for_artist("abba").len(),
        2
    );
    tracks[4].year = 0;
    let index = AlbumIndex::rebuild(&tracks);
    assert_eq!(index.keys_for_artist("abba").len(), 1);
    assert_eq!(index.album_year(index.key_for_row(4)), 1976);
    // Different release ids stay apart.
    for t in &mut tracks[..3] {
        t.release_mbid = "11111111-1111-1111-1111-111111111111".into();
    }
    tracks[4].release_mbid = "22222222-2222-2222-2222-222222222222".into();
    assert_eq!(
        AlbumIndex::rebuild(&tracks).keys_for_artist("abba").len(),
        2
    );

    // Empty album titles never merge across folders. Disc folders of one release share an album.
    tracks.extend([
        numbered("/m/n1/1.mp3", "Nobody", "", 1),
        numbered("/m/n2/1.mp3", "Nobody", "", 1),
        numbered("/m/box/CD 1/1.mp3", "Boxer", "Boxed", 1),
        numbered("/m/box/CD 2/1.mp3", "Boxer", "Boxed", 1),
        numbered("/m/box2/1.mp3", "Boxer", "Boxed", 1),
    ]);
    let index = AlbumIndex::rebuild(&tracks);
    assert_ne!(index.key_for_row(5), index.key_for_row(6));
    assert_eq!(index.key_for_row(7), index.key_for_row(8));
    assert_eq!(index.key_for_row(7), index.key_for_row(9));
    assert_eq!(index.rows(index.key_for_row(7)), [9, 7, 8]); // tracks outside disc folders first
}

#[test]
fn accents_share_artist_and_album() {
    let index = AlbumIndex::rebuild(&[
        track("/m/1.mp3", "Motorhead", "", "Overkill"),
        track("/m/2.mp3", "Motörhead", "", "Overkill"),
        track("/m/3.mp3", "motorhead", "", "OVERKILL"),
        track("/h/1.mp3", "Hääyö", "", "Yö"),
        track("/h/2.mp3", "Haayo", "", "Yo"),
    ]);
    assert_eq!(index.artists().listed().len(), 2);
    assert_eq!(performer_label(&index, 0), "Motörhead");
    assert_eq!(performer_label(&index, 3), "Hääyö");
    assert_eq!(index.artists().performers(3), index.artists().performers(4));
    assert_eq!(index.key_for_row(0), index.key_for_row(1));
    assert_eq!(index.album_label(index.key_for_row(0)), "OVERKILL");
    assert_eq!(
        index.keys_for_artist("motorhead"),
        index.keys_for_artist("Motörhead")
    );
    assert_eq!(index.rows_for_artist("MOTORHEAD"), [0, 1, 2]);
    assert!(index.matches(1, &key("motorhead")) && index.matches(0, &key("motörhead")));
    assert!(index.matches(3, &key("haayo")) && !index.matches(3, &key("motorhead")));
}

#[test]
fn ampersand_artists() {
    let index = AlbumIndex::rebuild(&[
        track("/s/1.mp3", "Simon & Garfunkel", "", "Bookends"),
        track("/s/2.mp3", "Simon and Garfunkel", "", "Bookends"),
        track("/e/1.mp3", "Earth, Wind & Fire", "", "That's the Way"),
        track("/e/2.mp3", "Earth", "", "Other"),
        track("/b/1.mp3", "Band", "", "Sandy"),
    ]);
    assert_eq!(index.artists().listed().len(), 4);
    assert_eq!(performer(&index, 0), performer(&index, 1));
    assert_ne!(performer(&index, 2), performer(&index, 3));
    assert_eq!(performer_label(&index, 2), "Earth, Wind & Fire");
    assert_eq!(index.key_for_row(0), index.key_for_row(1));
    assert_eq!(index.keys_for_artist("simon AND garfunkel").len(), 1);
    // Search finds either spelling, and "and" still finds words that contain it.
    for row in [0, 1] {
        for needle in [
            "simon and garf",
            "simon & garf",
            "simon and",
            "simon &",
            "and",
        ] {
            assert!(index.matches(row, &key(needle)));
        }
    }
    assert!(index.matches(2, &key("wind and fire")) && index.matches(2, &key("wind & fire")));
    assert!(index.matches(4, &key("and")) && !index.matches(3, &key("and")));
}

#[test]
fn guests_are_not_artists() {
    let index = AlbumIndex::rebuild(&[
        track("/d/1.mp3", "Daft Punk", "", "Discovery"),
        track("/d/2.mp3", "Daft Punk feat. Romanthony", "", "Discovery"),
        track("/d/3.mp3", "daft punk (ft. Todd Edwards)", "", "Discovery"),
        track("/x/1.mp3", "Pharrell", "", "Single"),
        track(
            "/x/2.mp3",
            "Pharrell feat. Somebody",
            "Daft Punk feat. Pharrell",
            "Collab",
        ),
    ]);
    assert_eq!(index.artists().listed().len(), 2);
    assert_eq!(performer_label(&index, 0), "Daft Punk");
    assert_eq!(index.rows(index.key_for_row(0)), [0, 1, 2]);
    assert_eq!(index.rows_for_artist("Daft Punk"), [0, 1, 2]);
    assert_eq!(
        index.rows_for_artist("Daft Punk feat. Romanthony"),
        [0, 1, 2]
    ); // a track's credit leads to the artist
    assert_eq!(
        index.keys_for_artist("daft punk ft. anyone"),
        index.keys_for_artist("Daft Punk")
    );
    assert_eq!(performer_label(&index, 4), "Pharrell");
    assert_eq!(index.artists().credit(4), performer(&index, 0));
    assert_eq!(index.rows_for_artist("Pharrell"), [4, 3]); // album by album: Collab, then Single
    assert!(index.matches(1, &key("romanthony")) && !index.matches(0, &key("romanthony")));
}

#[test]
fn punctuation_shares_artist_and_album() {
    let index = AlbumIndex::rebuild(&[
        track("/a/1.mp3", "AC/DC", "", "Back in Black"),
        track("/a/2.mp3", "AC/DC", "", "Back in Black"),
        track("/a/3.mp3", "AC/DC", "", "Back in Black"),
        track("/b/1.mp3", "ACDC", "", "Highway to Hell"),
        track("/b/2.mp3", "AC-DC", "AC DC", "Highway To Hell!"),
        track("/d/1.mp3", "AC DC", "", "Other"),
        track("/m/1.mp3", "1200 Mic's", "", "One"),
        track("/m/2.mp3", "1200 Mics", "", "One"),
        track("/s/1.mp3", "!!!", "", "Symbols"),
        track("/s/2.mp3", "÷", "", "Symbols"),
        track("/s/3.mp3", "Abba", "", "Symbols"),
        track("/e/1.mp3", "Earth, Wind & Fire", "", "EWF"),
        track("/e/2.mp3", "Earth", "", "EWF"),
    ]);
    let artists = index.artists();
    let acdc = performer(&index, 0);
    assert_eq!(artists.label(acdc), "AC/DC");
    assert_eq!(performer(&index, 6), performer(&index, 7));
    assert!(performer_label(&index, 6).starts_with("1200 Mic"));
    assert_eq!(
        (performer_label(&index, 8), performer_label(&index, 9)),
        ("!!!", "÷")
    );
    assert_eq!(artists.listed().len(), 7);
    assert_eq!(index.key_for_row(3), index.key_for_row(4));
    assert_ne!(index.key_for_row(3), index.key_for_row(0));
    assert_ne!(index.key_for_row(5), index.key_for_row(4));
    // Every way to the artist reaches all variants.
    for name in ["ac dc", acdc, "AC-DC", "ACDC"] {
        assert_eq!(sorted(index.rows_for_artist(name)), [0, 1, 2, 3, 4, 5]);
        assert_eq!(index.keys_for_artist(name).len(), 3);
    }
    for needle in ["acdc", "ac dc", "AC/DC", "ac-dc", "a c d c"] {
        assert!(
            (0..6).all(|row| performer(&index, row) == acdc && index.matches(row, &key(needle)))
        );
    }
    assert!(!index.matches(6, &key("acdc")));
    assert!(index.matches(6, &key("1200 mics")) && index.matches(7, &key("1200 mic's")));
    assert!(index.matches(8, &key("!!!")) && !index.matches(9, &key("!!!")));
    assert_eq!(artists.resolve("AC DC"), Some(acdc));
    assert_eq!(artists.resolve("1200 Mics"), Some(performer(&index, 6)));
}

#[test]
fn topic_artists() {
    let index = AlbumIndex::rebuild(&[
        track("/a/1.mp3", "Aaliyah - Topic", "", "One in a Million"),
        track("/a/2.mp3", "Aaliyah", "", "One in a Million"),
        track(
            "/a/3.mp3",
            "Aaliyah",
            "Aaliyah - Topic",
            "Age Ain't Nothing",
        ),
        track("/t/1.mp3", "Topic", "", "Single"),
        track("/t/2.mp3", "Topic - Topic", "", "Single"),
    ]);
    let artists = index.artists();
    assert_eq!(performer_label(&index, 0), "Aaliyah");
    assert_eq!(artists.credit(2), performer(&index, 0));
    assert_eq!(performer(&index, 3), performer(&index, 4));
    assert_eq!(performer_label(&index, 3), "Topic");
    assert_eq!(artists.listed().len(), 2);
    assert_eq!(
        artists.resolve("Aaliyah - Topic"),
        Some(performer(&index, 0))
    );
    assert_eq!(index.rows_for_artist("Aaliyah - Topic").len(), 3);
}

#[test]
fn bare_feat_artists() {
    let index = AlbumIndex::rebuild(&[
        track("/l/1.mp3", "5Lan", "", "Solo"),
        track("/l/2.mp3", "5Lan Feat Handy", "", "Solo"),
        track("/l/3.mp3", "Handy", "", "Handy"),
        track("/f/1.mp3", "Little Feat", "", "Dixie Chicken"),
        track("/f/2.mp3", "Little Feat & Friends", "", "Live"),
        track("/x/1.mp3", "Artist Feat", "", "A"),
        track("/x/2.mp3", "Artist Feat Y", "", "A"),
        track("/x/3.mp3", "Artist", "Artist Feat Z", "B"),
        track("/y/1.mp3", "Solo Ft Guest", "Solo Ft Guest", "C"),
        track("/y/2.mp3", "Solo", "", "C"),
    ]);
    let artists = index.artists();
    assert_eq!(performer(&index, 0), performer(&index, 1));
    assert_eq!(performer_label(&index, 0), "5Lan");
    assert_ne!(performer(&index, 2), performer(&index, 0));
    assert!(index.matches(1, &key("handy")) && !index.matches(0, &key("handy")));
    assert_eq!(performer_label(&index, 4), "Little Feat & Friends");
    // "Artist Feat" exists in the library, so "Artist Feat Y" and "Artist Feat Z" stay whole.
    assert_eq!(performer_label(&index, 6), "Artist Feat Y");
    assert_eq!(performer_label(&index, 7), "Artist");
    assert_eq!(artists.label(artists.credit(7)), "Artist Feat Z");
    assert_eq!(performer(&index, 8), performer(&index, 9));
    assert_eq!(artists.credit(8), performer(&index, 9));
    assert_eq!(
        artists.resolve("5Lan Feat Somebody"),
        Some(performer(&index, 0))
    );
    assert_eq!(artists.resolve("Artist Feat Y"), Some(performer(&index, 6)));
    assert_eq!(index.rows_for_artist("Little Feat & Friends"), [4]);
    assert_eq!(artists.listed().len(), 8);
}

#[test]
fn music_brainz_ids_decide_artist_and_album() {
    let by = |path, artist, album, id: &str| Track {
        artist_mbids: strings(&[id]),
        ..track(path, artist, "", album)
    };
    let mut tracks = vec![
        by("/m/1.mp3", "The Beatles", "Help!", ID_A),
        by("/m/2.mp3", "Beatles, The", "Help!", ID_A),
        by("/m/3.mp3", "BEATLES", "Other", ID_A),
        by("/n/1.mp3", "Nirvana", "Songs", ID_B),
        by("/n/2.mp3", "Nirvana", "Songs", ID_C),
    ];
    let index = AlbumIndex::rebuild(&tracks);
    assert_eq!(performer(&index, 0), performer(&index, 1));
    assert_eq!(performer(&index, 1), performer(&index, 2));
    assert_eq!(index.artists().listed().len(), 3);
    assert_ne!(index.key_for_row(3), index.key_for_row(4));
    assert_eq!(index.keys_for_artist(performer(&index, 0)).len(), 2);
    assert_eq!(index.rows_for_artist(performer(&index, 3)), [3]);
    // A name that two ids share is ambiguous; a name with exactly one id takes untagged tracks of that name in.
    tracks.push(track("/n/3.mp3", "Nirvana", "", "Songs"));
    tracks.push(track("/m/4.mp3", "beatles", "", "Help!"));
    let index = AlbumIndex::rebuild(&tracks);
    assert!(
        ![3, 4]
            .map(|row| performer(&index, row))
            .contains(&performer(&index, 5))
    );
    assert_eq!(performer(&index, 6), performer(&index, 0));
    assert_eq!(index.artists().listed().len(), 4);
    assert_eq!(
        index.artists().resolve("BEATLES"),
        Some(performer(&index, 0))
    );
    assert_eq!(
        index.rows_for_artist("The Beatles"),
        index.rows_for_artist(performer(&index, 0))
    );

    // The release id decides the album, across folders, spellings and credits, but not across sources.
    let on = |path, artist, album, id: &str| Track {
        release_mbid: id.into(),
        ..track(path, artist, "", album)
    };
    let mut tracks = vec![
        on("/a/1.mp3", "One", "Mix", RELEASE),
        on("/b/2.mp3", "Two", "MIX (Deluxe)", RELEASE),
        on("/c/3.mp3", "Three", "Mix", ""),
        on("/c/4.mp3", "Four", "Mix", ID_C),
    ];
    let index = AlbumIndex::rebuild(&tracks);
    assert_eq!(index.rows(index.key_for_row(0)), [0, 1]);
    assert_eq!(index.keys().len(), 3);
    tracks[1].source_id = "server".into();
    assert_eq!(AlbumIndex::rebuild(&tracks).keys().len(), 4);

    // Artists with several ids are not one artist, and a featured credit may carry two.
    let with = |path, artist, album, ids: &[&str]| Track {
        artist_mbids: strings(ids),
        ..track(path, artist, "", album)
    };
    let index = AlbumIndex::rebuild(&[
        with("/d/1.mp3", "Simon & Garfunkel", "Bookends", &[ID_A, ID_B]),
        with("/d/2.mp3", "Simon and Garfunkel", "Bookends", &[ID_A, ID_B]),
        with("/s/1.mp3", "Simon", "Songs", &[ID_A]),
        with("/s/2.mp3", "Simon feat. Paul", "Songs", &[ID_A, ID_C]),
    ]);
    assert_eq!(performer(&index, 0), performer(&index, 1));
    assert_ne!(performer(&index, 0), performer(&index, 2));
    assert!(performer_label(&index, 0).contains("Garfunkel"));
    assert_eq!(performer(&index, 3), performer(&index, 2));

    // The album artist id gives the album credit.
    let hits = |path, artist, id: &str, album_artist, album_id: &str| Track {
        artist_mbids: strings(&[id]),
        album_artist_mbids: strings(&[album_id]),
        ..track(path, artist, album_artist, "Hits")
    };
    let index = AlbumIndex::rebuild(&[
        hits("/v/1.mp3", "A", ID_A, "Various Artists", ID_B),
        hits("/v/2.mp3", "B", ID_B, "VA", ID_B),
        hits("/w/1.mp3", "C", ID_C, "Various Artists", ID_C),
    ]);
    assert_eq!(index.artists().credit(0), performer(&index, 1)); // the performer with that id
    assert_eq!(index.key_for_row(0), index.key_for_row(1));
    assert_ne!(index.key_for_row(0), index.key_for_row(2));
}

#[test]
fn several_values_are_several_artists() {
    let values = |path, artists: &[&str], album_artists: &[&str], album| Track {
        artist_values: if artists.len() > 1 {
            strings(artists)
        } else {
            Vec::new()
        },
        album_artist_values: if album_artists.len() > 1 {
            strings(album_artists)
        } else {
            Vec::new()
        },
        ..track(path, &artists.join(", "), &album_artists.join(", "), album)
    };
    let mut tracks = vec![
        values("/a/1.mp3", &["Alice", "Bob"], &[], "Duets"),
        values("/a/2.mp3", &["ALICE"], &[], "Duets"),
        values("/a/3.mp3", &["Bob", "Zed"], &[], "Other"),
        values("/a/4.mp3", &["Bob", "bob"], &["Carol", "Dave"], "Group"),
    ];
    let index = AlbumIndex::rebuild(&tracks);
    let artists = index.artists();
    let alice = performer(&index, 1);
    assert_eq!(
        [0, 1, 3].map(|row| artists.performers(row).len()),
        [2, 1, 1]
    );
    assert_eq!(performer(&index, 0), alice);
    assert_eq!(artists.listed().len(), 3); // Carol and Dave are only album credits
    assert_eq!(index.rows_for_artist("Alice"), [0, 1]);
    assert_eq!(
        (
            index.rows_for_artist("bob").len(),
            index.rows_for_artist("Zed")
        ),
        (3, vec![2])
    );
    assert_eq!(index.key_for_row(0), index.key_for_row(1));
    assert_eq!(artists.credit(0), alice);
    assert_eq!(
        [2, 3].map(|row| artists.label(artists.credit(row))),
        ["Bob", "Carol"]
    );
    assert_eq!(
        (
            index.keys_for_artist("Alice").len(),
            index.keys_for_artist("Bob").len()
        ),
        (1, 3)
    );
    assert!(index.matches(0, &key("bob")) && index.matches(0, &key("alice, bob")));
    // One id for every name pairs them up; any other number of ids is ignored.
    tracks[0].artist_mbids = strings(&[ID_A, ID_B]);
    tracks[2].artist_mbids = strings(&[ID_C]);
    let index = AlbumIndex::rebuild(&tracks);
    assert_eq!(
        index.artists().performers(0),
        [format!("mb:{ID_A}"), format!("mb:{ID_B}")]
    );
    assert_eq!(
        index.artists().performers(2),
        [format!("mb:{ID_B}"), "n:zed".to_owned()]
    );
}

#[test]
fn compilations_and_unknown_albums() {
    let numbered = |t: Track, number| Track { number, ..t };
    let unknown = track("/one/track.mp3", "", "", "");
    let index = AlbumIndex::rebuild(&[
        numbered(
            track("/c/2.flac", "Second Artist", "VARIOUS ARTISTS", "A  MIX"),
            2,
        ),
        track("/c/3.m4a", "Third Artist", "Various Artists", "A Mix"),
        numbered(
            track("/c/1.mp3", "First Artist", "Various Artists", "A Mix"),
            1,
        ),
        track("/other/1.mp3", "Another Band", "", "A Mix"),
        unknown.clone(),
        Track {
            path: "/two/track.mp3".into(),
            ..unknown.clone()
        },
        Track {
            path: "/two/track.mp3".into(),
            source_id: "other-source".into(),
            ..unknown
        },
    ]);
    let mix = index.key_for_row(2);
    assert_eq!(index.keys().len(), 5);
    assert_eq!(index.rows(mix), [2, 0, 1]); // tracks without a number last
    for artist in ["First Artist", "Second Artist", "Third Artist"] {
        assert_eq!(index.keys_for_artist(artist), [mix]);
    }
    assert_ne!(index.key_for_row(3), mix);
    assert_eq!(index.keys_for_artist("").len(), 3);
    assert_eq!(index.artists().label(performer(&index, 4)), "");
    assert_eq!(
        index.artists().listed().last().map(String::as_str),
        Some(performer(&index, 4))
    ); // unknown last
    assert_eq!(index.album_label(index.key_for_row(4)), "");
    assert!(
        index.keys()[..2]
            .iter()
            .all(|key| !index.album_label(key).is_empty())
    );
}

#[test]
fn albums_order_by_title_then_credit() {
    let year = |path, artist, album_artist, album, year| Track {
        year,
        ..track(path, artist, album_artist, album)
    };
    let index = AlbumIndex::rebuild(&[
        year(
            "/mix/CD 1/1.mp3",
            "Singer",
            "Various Artists",
            "The Mix",
            2006,
        ),
        year(
            "/mix/Disc 2/1.mp3",
            "Guest",
            "Various Artists",
            "THE MIX",
            2006,
        ),
        year(
            "/different/1.mp3",
            "Singer",
            "Various Artists",
            "The Mix",
            2010,
        ),
        year("/no-credit/1.mp3", "Solo", "", "The Mix", 2006),
        year("/later/1.mp3", "Singer", "", "Z Album", 2006),
        year("/years/1.mp3", "Yearly", "", "Undecided", 1999),
        year("/years/2.mp3", "Yearly", "", "Undecided", 2005),
    ]);
    let labels: Vec<&str> = index
        .keys()
        .iter()
        .map(|key| index.album_label(key))
        .collect();
    assert_eq!(
        labels,
        ["The Mix", "The Mix", "THE MIX", "Undecided", "Z Album"]
    );
    assert_eq!(index.keys()[0], index.key_for_row(3)); // Solo before Various Artists
    assert_eq!(index.rows(index.key_for_row(0)), [0, 1]);
    assert_eq!(sorted(index.rows_for_artist("Singer")), [0, 2, 4]);
    assert_eq!(
        [0, 2, 5].map(|row| index.album_year(index.key_for_row(row))),
        [2006, 2010, 0]
    );
    assert_eq!(
        (
            index.rows("no such key").len(),
            index.album_year("no such key")
        ),
        (0, 0)
    );
}

/// "AC/DC" and "ACDC" sort by credit, but "AC0" lies between them by title: the order must stay total.
#[test]
fn album_order_is_total() {
    let tracks: Vec<Track> = (0..300)
        .map(|i| {
            track(
                &format!("/{i}/1.mp3"),
                &format!("Artist {}", 999 - i),
                "",
                ["AC/DC", "ACDC", "AC0"][i % 3],
            )
        })
        .collect();
    let index = AlbumIndex::rebuild(&tracks);
    assert_eq!(index.keys().len(), 300);
    assert!(
        index.keys()[..200]
            .iter()
            .all(|key| index.album_label(key) != "AC0")
    );
}

#[test]
fn duplicates() {
    let mut a = Track {
        duration_secs: 120,
        bitrate: 128_000,
        sample_rate: 48_000,
        title: "A-Song!".into(),
        ..track("/a.mp3", "THE Artist (feat. Guest)", "", "")
    };
    let mut b = Track {
        title: "a song feat. Somebody".into(),
        duration_secs: 123,
        lossless: true,
        bitrate: 200_000,
        sample_rate: 44_100,
        source_id: "remote".into(),
        ..track("/b.flac", "The  Artist", "", "Other album")
    };
    let winners = |a: &Track, b: &Track| duplicate_winners(&[a.clone(), b.clone()]);
    assert_eq!(winners(&a, &b), [0, 0]); // local wins
    assert_eq!(winners(&b, &a), [1, 1]);
    b.source_id.clear();
    assert_eq!(winners(&a, &b), [1, 1]); // lossless wins
    b.duration_secs = 124;
    assert_eq!(winners(&a, &b), [0, 1]);
    b.duration_secs = 0;
    assert_eq!(winners(&a, &b), [0, 1]);
    (b.duration_secs, b.lossless, b.bitrate) = (120, false, 64_000);
    assert_eq!(winners(&a, &b), [0, 0]);
    (b.bitrate, b.sample_rate) = (a.bitrate, 96_000);
    assert_eq!(winners(&a, &b), [1, 1]);
    b.sample_rate = a.sample_rate;
    assert_eq!(winners(&a, &b), [0, 0]);
    b.artist = "Different artist".into();
    assert_eq!(winners(&a, &b), [0, 1]);

    // The same album title in two release folders: the copies are duplicates unless the releases differ.
    a = Track {
        path: "/one/a.mp3".into(),
        album: "Same Album".into(),
        ..a
    };
    b = Track {
        path: "/two/b.mp3".into(),
        bitrate: 64_000,
        ..a.clone()
    };
    assert_eq!(winners(&a, &b), [0, 0]);
    a.year = 1999;
    assert_eq!(winners(&a, &b), [0, 0]);
    b.year = 2005;
    assert_eq!(winners(&a, &b), [0, 1]);
    (b.year, b.album_artist) = (1999, "Someone Else".into());
    assert_eq!(winners(&a, &b), [0, 1]);
    b.album_artist.clear();
    a.release_mbid = ID_A.into();
    b.release_mbid = ID_B.into();
    assert_eq!(winners(&a, &b), [0, 1]);
    b.release_mbid.clear();
    assert_eq!(winners(&a, &b), [0, 0]);

    // Unknown lengths on both: file sizes within 5 % match; further apart, or an unknown size, do not.
    a.release_mbid.clear();
    (a.duration_secs, b.duration_secs) = (0, 0);
    (a.size, b.size) = (4_352_000, 4_432_246);
    assert_eq!(winners(&a, &b), [0, 0]);
    b.size = 4_352_000 * 11 / 10;
    assert_eq!(winners(&a, &b), [0, 1]);
    b.size = 0;
    assert_eq!(winners(&a, &b), [0, 1]);
    (b.size, b.duration_secs) = (4_432_246, 120);
    assert_eq!(winners(&a, &b), [0, 1]);
    // Absurd values from a damaged cache do not overflow.
    (a.size, b.size, b.duration_secs) = (u64::MAX, u64::MAX, 0);
    assert_eq!(winners(&a, &b), [0, 0]);
    (a.duration_secs, b.duration_secs) = (u32::MAX, u32::MAX);
    assert_eq!(winners(&a, &b), [0, 0]);
}

#[test]
fn enabled_sources() {
    let from = |source: &str, path| Track {
        source_id: source.into(),
        duration_secs: 200,
        ..track(path, "Artist", "", "")
    };
    let all = [
        from("", "/home/u/Music/a/one.mp3"),
        from("", "/home/u/Music/ab/two.mp3"),
        from("A", "/m/three.mp3"),
        from("B", "/m/four.mp3"),
    ];
    let shown = |folders: &[&str], sources: &[&str]| -> Vec<String> {
        let sources = strings(sources).into_iter().collect();
        enabled_tracks(&all, &strings(folders), &sources)
            .into_iter()
            .map(|t| t.path)
            .collect()
    };
    assert_eq!(shown(&[], &[]).len(), 4);
    // A disabled folder matches by whole path component: /a does not hide /ab.
    assert_eq!(
        shown(&["/home/u/Music/a"], &[])[0],
        "/home/u/Music/ab/two.mp3"
    );
    assert_eq!(
        shown(&[], &["A"]),
        [
            "/home/u/Music/a/one.mp3",
            "/home/u/Music/ab/two.mp3",
            "/m/four.mp3"
        ]
    );
    assert!(shown(&["/home/u/Music/a", "/home/u/Music/ab"], &["A", "B"]).is_empty());
    assert_eq!(shown(&[], &["/home"]).len(), 4); // an unknown source id hides nothing
    assert_eq!(shown(&["/"], &[]), ["/m/three.mp3", "/m/four.mp3"]);
    assert!(!is_in_folder("/home/u", "/home/u"));

    // Duplicate selection only sees enabled sources.
    let best = Track {
        lossless: true,
        title: "Song".into(),
        ..from("A", "/m/song.mp3")
    };
    let both = [
        best.clone(),
        Track {
            source_id: "B".into(),
            lossless: false,
            ..best
        },
    ];
    assert_eq!(duplicate_winners(&both), [0, 0]);
    let only_b = enabled_tracks(&both, &[], &HashSet::from(["A".to_owned()]));
    assert_eq!((only_b.len(), duplicate_winners(&only_b)), (1, vec![0]));
}

#[cfg(windows)]
#[test]
fn windows_paths() {
    assert!(
        is_in_folder(r"C:\Music\a.mp3", r"C:\Music") && is_in_folder(r"C:\Music\a.mp3", r"C:\")
    );
    assert!(!is_in_folder(r"C:\Music2\a.mp3", r"C:\Music"));
    let index = AlbumIndex::rebuild(&[
        track(r"C:\Music\Box\CD 1\1.mp3", "", "Boxer", "Boxed"),
        track(r"C:\Music\Box\CD 2\1.mp3", "", "Boxer", "Boxed"),
    ]);
    assert_eq!(index.rows(index.key_for_row(0)), [0, 1]);
}

#[test]
fn fifty_thousand_tracks() {
    let tracks: Vec<Track> = (0..50_000)
        .map(|i| Track {
            title: format!("Song number {} of the évening", i % 40_000),
            number: i % 12 + 1,
            year: 1970 + (i / 12 % 50) as i32,
            duration_secs: 180 + i % 60,
            ..track(
                &format!("/music/Artist {}/Album {}/{i}.flac", i / 120, i / 12),
                &format!("Ärtist & Friends {} feat. Guest {i}", i / 120),
                "",
                &format!("Album {}", i / 12),
            )
        })
        .collect();
    let start = Instant::now();
    let winners = duplicate_winners(&tracks);
    let duplicates = start.elapsed();
    let index = AlbumIndex::rebuild(&tracks);
    let total = start.elapsed();
    println!(
        "duplicate_winners {duplicates:?}, rebuild {:?}",
        total - duplicates
    );
    assert_eq!(
        (winners.len(), index.artists().listed().len()),
        (50_000, 417)
    );
    if !cfg!(debug_assertions) {
        assert!(total < Duration::from_secs(1), "{total:?}");
    }
}
