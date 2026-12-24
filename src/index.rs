//! Artist and album identity over the visible tracks, and the choice between duplicate copies.

use std::cmp::{Ordering, Reverse};
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::sync::LazyLock;

use regex::Regex;
use serde_json::json;
use unicode_normalization::UnicodeNormalization;
use unicode_properties::{GeneralCategoryGroup, UnicodeGeneralCategory};

use crate::grouping::{self, FeaturedCredit, key};
use crate::model::Track;

/// Simple case folding: one character stays one character.
fn fold(c: char) -> char {
    fn single(c: char, mut mapped: impl Iterator<Item = char>) -> char {
        match (mapped.next(), mapped.next()) {
            (Some(one), None) => one,
            _ => c,
        }
    }
    if c.is_ascii() {
        return c.to_ascii_lowercase();
    }
    if c == 'ı' {
        return c; // its upper case is a plain I, but it is its own letter
    }
    let lower = single(c, c.to_lowercase());
    let upper = single(lower, lower.to_uppercase());
    single(upper, upper.to_lowercase())
}

/// Case-insensitive ordering with the empty ("unknown") name last.
pub fn name_cmp(a: &str, b: &str) -> Ordering {
    a.is_empty()
        .cmp(&b.is_empty())
        .then_with(|| a.chars().map(fold).cmp(b.chars().map(fold)))
        .then_with(|| a.cmp(b))
}

pub fn name_less(a: &str, b: &str) -> bool {
    name_cmp(a, b).is_lt()
}

/// The album credit for grouping and display; it does not replace the track's performer.
pub fn album_credit(track: &Track) -> &str {
    if track.album_artist.is_empty() {
        &track.artist
    } else {
        &track.album_artist
    }
}

/// Which artist group every track belongs to. Artists are grouped by MusicBrainz id or by `grouping::key` of their name.
/// A credit such as "X feat. Y" belongs to the main artist X, and "X - Topic" to X; Y is only a guest of the track.
/// A group id is an opaque string; names given to `resolve` are accepted as well.
#[derive(Debug, Clone, Default)]
pub struct ArtistGroups {
    /// Group id -> label.
    labels: HashMap<String, String>,
    by_name: HashMap<String, String>,
    /// `bare_feat_name` of the library's credits, so that "Little Feat & Friends" stays whole.
    bare_feat_names: HashSet<String>,
    performers: Vec<Vec<String>>,
    credit: Vec<String>,
    listed: Vec<String>,
}

/// A name with the MusicBrainz id the tags give it; the id is empty when there is none.
#[derive(Clone)]
struct Credit {
    name: String,
    key: String,
    id: String,
}

impl Credit {
    fn new(name: &str, id: &str) -> Self {
        let name = grouping::without_topic_suffix(name);
        Self {
            key: key(&name),
            name: grouping::tidy(&name),
            id: id.to_owned(),
        }
    }

    /// The first of several names in one tag, or the whole tag. `ids` count only when it is clear whose they are: a
    /// credit with several ids ("A & B" as two artists) is not one artist and is grouped by name.
    fn all(
        credit: &str,
        values: &[String],
        ids: &[String],
        bare_feat_names: &HashSet<String>,
    ) -> Vec<Self> {
        let split = |credit: &str| grouping::split_featured(credit, bare_feat_names);
        if values.len() > 1 {
            let paired = ids.len() == values.len();
            let id = |i: usize| if paired { ids[i].as_str() } else { "" };
            return values
                .iter()
                .enumerate()
                .map(|(i, value)| Self::new(&split(value).main, id(i)))
                .collect();
        }
        let FeaturedCredit { main, featured } = split(credit);
        let id = match ids {
            [id] => id,
            [id, _] if !featured.is_empty() => id,
            _ => "",
        };
        vec![Self::new(&main, id)]
    }
}

impl ArtistGroups {
    fn build(tracks: &[Track]) -> Self {
        // Credits that end in a bare "feat" come first: "Little Feat & Friends" must not be split when the library has
        // such an artist.
        let bare_feat_names: HashSet<String> = tracks
            .iter()
            .flat_map(|t| {
                [&t.artist, &t.album_artist]
                    .into_iter()
                    .chain(&t.artist_values)
                    .chain(&t.album_artist_values)
            })
            .filter_map(|credit| grouping::bare_feat_name(credit))
            .collect();

        let mut credits: Vec<(Vec<Credit>, Credit)> = Vec::with_capacity(tracks.len());
        let mut ids_of_name: HashMap<String, BTreeSet<String>> = HashMap::new();
        for t in tracks {
            let performers = Credit::all(
                &t.artist,
                &t.artist_values,
                &t.artist_mbids,
                &bare_feat_names,
            );
            let album = if t.album_artist.is_empty() {
                performers[0].clone()
            } else {
                Credit::all(
                    &t.album_artist,
                    &t.album_artist_values,
                    &t.album_artist_mbids,
                    &bare_feat_names,
                )
                .swap_remove(0)
            };
            for credit in performers
                .iter()
                .chain([&album])
                .filter(|credit| !credit.id.is_empty())
            {
                ids_of_name
                    .entry(credit.key.clone())
                    .or_default()
                    .insert(credit.id.clone());
            }
            credits.push((performers, album));
        }

        // A credit with an id is the artist with that id. One without an id joins the artist of its name when the library
        // knows exactly one id for that name; otherwise it is grouped by name alone.
        let group_of = |credit: &Credit| {
            if !credit.id.is_empty() {
                return format!("mb:{}", credit.id);
            }
            match ids_of_name.get(&credit.key) {
                Some(ids) if ids.len() == 1 && !credit.key.is_empty() => {
                    ids.iter().map(|id| format!("mb:{id}")).collect()
                }
                _ => format!("n:{}", credit.key),
            }
        };
        let mut groups = Self {
            bare_feat_names,
            ..Self::default()
        };
        let mut variants: HashMap<String, HashMap<String, usize>> = HashMap::new();
        let mut listed: HashSet<String> = HashSet::new();
        for (performers, album) in &credits {
            let mut ids: Vec<String> = Vec::with_capacity(performers.len());
            for performer in performers {
                let group = group_of(performer);
                if ids.contains(&group) {
                    continue; // the same artist twice in one tag
                }
                *variants
                    .entry(group.clone())
                    .or_default()
                    .entry(performer.name.clone())
                    .or_default() += 1;
                match groups.by_name.get_mut(&performer.key) {
                    Some(known) if *known <= group => {}
                    Some(known) => known.clone_from(&group),
                    None => {
                        groups.by_name.insert(performer.key.clone(), group.clone());
                    }
                }
                listed.insert(group.clone());
                ids.push(group);
            }
            let credit = group_of(album);
            // The credit's own spelling counts for its group, unless it is the performer's spelling counted above.
            if !(ids.contains(&credit) && album.name == performers[0].name) {
                *variants
                    .entry(credit.clone())
                    .or_default()
                    .entry(album.name.clone())
                    .or_default() += 1;
            }
            groups.performers.push(ids);
            groups.credit.push(credit);
        }
        groups.labels = variants
            .into_iter()
            .map(|(id, names)| (id, grouping::choose_label(&names)))
            .collect();
        groups.listed = listed.into_iter().collect();
        groups
            .listed
            .sort_by(|a, b| name_cmp(&groups.labels[a], &groups.labels[b]).then_with(|| a.cmp(b)));
        groups
    }

    /// Group ids of the track's performers, in tag order.
    pub fn performers(&self, row: usize) -> &[String] {
        &self.performers[row]
    }

    /// Group id of the album credit (album artist, else the first performer), without any featured part.
    pub fn credit(&self, row: usize) -> &str {
        &self.credit[row]
    }

    /// The label to show; empty for the unknown artist.
    pub fn label(&self, id: &str) -> &str {
        self.labels.get(id).map_or("", String::as_str)
    }

    /// Group ids that have tracks as performer, in display order.
    pub fn listed(&self) -> &[String] {
        &self.listed
    }

    /// The group id for an id or a plain name.
    pub fn resolve(&self, id_or_name: &str) -> Option<&str> {
        if let Some((id, _)) = self.labels.get_key_value(id_or_name) {
            return Some(id);
        }
        let by_name = |name: &str| self.by_name.get(&key(name)).map(String::as_str);
        by_name(id_or_name).or_else(|| {
            let main = grouping::split_featured(id_or_name, &self.bare_feat_names).main;
            by_name(&grouping::without_topic_suffix(&main))
        })
    }
}

fn is_separator(c: char) -> bool {
    c == '/' || (cfg!(windows) && c == '\\')
}

/// Splits off the last component; remote paths always use '/'.
fn split_path(path: &str, local: bool) -> (&str, &str) {
    match path.rfind(|c| if local { is_separator(c) } else { c == '/' }) {
        None => (".", path),
        Some(0) => ("/", &path[1..]),
        Some(at) => (&path[..at], &path[at + 1..]),
    }
}

/// The number in a folder name like "CD 1" or "disc_02", 0 for other folders.
fn disc_folder_number(folder_name: &str) -> u32 {
    static DISC: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(r"(?i)^(?:cd|disc|disk)[ _-]*([0-9]+)$").expect("constant pattern")
    });
    DISC.captures(folder_name)
        .and_then(|found| found[1].parse().ok())
        .unwrap_or(0)
}

/// What album identity needs of one track.
struct Row<'a> {
    album_key: String,
    /// The folder of the release: disc folders of a known album count as their parent.
    folder: &'a str,
    disc: u32,
    has_identity: bool,
}

impl<'a> Row<'a> {
    fn new(track: &'a Track) -> Self {
        let local = track.source_id.is_empty();
        let (folder, _) = split_path(&track.path, local);
        let (parent, folder_name) = split_path(folder, local);
        let disc = disc_folder_number(folder_name);
        let album_key = key(&track.album);
        let has_identity = !album_key.is_empty() && !key(album_credit(track)).is_empty();
        // Do not infer a shared release for unknown tags or source-root disc folders.
        let at_root =
            matches!(parent, "/" | ".") || (cfg!(windows) && local && parent.ends_with(':'));
        let shared = has_identity && disc > 0 && !at_root;
        Self {
            album_key,
            folder: if shared { parent } else { folder },
            disc,
            has_identity,
        }
    }
}

/// The one year all known years of the rows agree on; 0 when no row has a year or the years differ.
fn agreed_year(tracks: &[Track], rows: &[usize]) -> i32 {
    let mut years = rows
        .iter()
        .map(|&row| tracks[row].year)
        .filter(|&year| year > 0);
    let first = years.next().unwrap_or(0);
    if years.all(|year| year == first) {
        first
    } else {
        0
    }
}

/// The most common known year of the rows; 0 when there is none or several are equally common.
fn common_year(tracks: &[Track], rows: &[usize]) -> i32 {
    let mut counts: HashMap<i32, usize> = HashMap::new();
    for year in rows
        .iter()
        .map(|&row| tracks[row].year)
        .filter(|&year| year > 0)
    {
        *counts.entry(year).or_default() += 1;
    }
    let best = counts.values().max();
    let mut winners = counts.iter().filter(|(_, count)| Some(*count) == best);
    match (winners.next(), winners.next()) {
        (Some((&year, _)), None) => year,
        _ => 0,
    }
}

/// One key per row. Rows with the same album title, album credit and source form one album whatever their folder, except
/// that releases with conflicting known years or conflicting release MBIDs stay apart. A release MBID names the release
/// on its own. Rows without an album title or credit are never merged across folders.
fn album_keys(tracks: &[Track], info: &[Row], groups: &ArtistGroups) -> Vec<String> {
    #[derive(Default)]
    struct Base<'a> {
        mbid_rows: BTreeMap<&'a str, Vec<usize>>,
        folders: BTreeMap<&'a str, Vec<usize>>,
    }
    struct Release {
        key: String,
        year: i32,
    }
    let folder_key = |row: usize| {
        let Row {
            album_key, folder, ..
        } = &info[row];
        json!([album_key, groups.credit(row), tracks[row].source_id, folder]).to_string()
    };
    let mut keys = vec![String::new(); tracks.len()];
    let mut bases: HashMap<(&str, &str, &str), Base> = HashMap::new();
    for (i, track) in tracks.iter().enumerate() {
        if !track.release_mbid.is_empty() {
            keys[i] = json!(["mb", track.release_mbid, track.source_id]).to_string();
        } else if !info[i].has_identity {
            keys[i] = folder_key(i);
        }
        if info[i].has_identity {
            let base = bases
                .entry((&info[i].album_key, groups.credit(i), &track.source_id))
                .or_default();
            if track.release_mbid.is_empty() {
                base.folders.entry(info[i].folder).or_default().push(i);
            } else {
                base.mbid_rows
                    .entry(&track.release_mbid)
                    .or_default()
                    .push(i);
            }
        }
    }
    for base in bases.into_values() {
        let mut releases: Vec<Release> = base
            .mbid_rows
            .values()
            .map(|rows| Release {
                key: keys[rows[0]].clone(),
                year: agreed_year(tracks, rows),
            })
            .collect();
        let mut folders: Vec<(i32, Vec<usize>)> = base
            .folders
            .into_values()
            .map(|rows| (agreed_year(tracks, &rows), rows))
            .collect();
        // Folders with a known year first, so that a folder without one joins the first release it can.
        folders.sort_by_key(|&(year, _)| year == 0);
        for (year, rows) in folders {
            let fits = |release: &Release| release.year == 0 || year == 0 || release.year == year;
            let target = releases.iter().position(fits).unwrap_or_else(|| {
                releases.push(Release {
                    key: folder_key(rows[0]),
                    year,
                });
                releases.len() - 1
            });
            let release = &mut releases[target];
            if release.year == 0 {
                release.year = year;
            }
            for row in rows {
                keys[row].clone_from(&release.key);
            }
        }
    }
    keys
}

#[derive(Debug, Clone, Default)]
struct Album {
    rows: Vec<usize>,
    label: String,
    year: i32,
}

/// Album identity over the visible tracks. Artist lists hold track performers, but link to full albums.
#[derive(Debug, Clone, Default)]
pub struct AlbumIndex {
    keys_by_row: Vec<String>,
    albums: HashMap<String, Album>,
    sorted_keys: Vec<String>,
    keys_by_artist: HashMap<String, Vec<String>>,
    search_text: Vec<String>,
    groups: ArtistGroups,
}

impl AlbumIndex {
    pub fn rebuild(tracks: &[Track]) -> Self {
        let groups = ArtistGroups::build(tracks);
        let info: Vec<Row> = tracks.iter().map(Row::new).collect();
        let keys_by_row = album_keys(tracks, &info, &groups);
        let search_text = tracks
            .iter()
            .map(|t| {
                [&t.title, &t.artist, &t.album, &t.album_artist]
                    .map(|text| grouping::search_text(text))
                    .join("\n")
            })
            .collect();

        let mut albums: HashMap<String, Album> = HashMap::new();
        for (row, key) in keys_by_row.iter().enumerate() {
            if let Some(album) = albums.get_mut(key) {
                album.rows.push(row);
            } else {
                albums.insert(
                    key.clone(),
                    Album {
                        rows: vec![row],
                        ..Album::default()
                    },
                );
            }
        }
        for album in albums.values_mut() {
            album.rows.sort_by(|&a, &b| {
                let (x, y) = (&tracks[a], &tracks[b]);
                let number = |t: &Track| if t.number == 0 { u32::MAX } else { t.number };
                (info[a].disc, number(x))
                    .cmp(&(info[b].disc, number(y)))
                    .then_with(|| name_cmp(&x.title, &y.title))
                    .then_with(|| (&x.path, &x.source_id).cmp(&(&y.path, &y.source_id)))
            });
            let mut titles: HashMap<String, usize> = HashMap::new();
            for &row in &album.rows {
                *titles
                    .entry(grouping::tidy(&tracks[row].album))
                    .or_default() += 1;
            }
            album.label = grouping::choose_label(&titles);
            album.year = common_year(tracks, &album.rows);
        }

        let sorted_keys = sorted_album_keys(&albums, &groups);
        let mut keys_by_artist: HashMap<String, Vec<String>> = HashMap::new();
        for key in &sorted_keys {
            let performers: HashSet<&String> = albums[key]
                .rows
                .iter()
                .flat_map(|&row| groups.performers(row))
                .collect();
            for id in performers {
                keys_by_artist
                    .entry(id.clone())
                    .or_default()
                    .push(key.clone());
            }
        }
        Self {
            keys_by_row,
            albums,
            sorted_keys,
            keys_by_artist,
            search_text,
            groups,
        }
    }

    pub fn key_for_row(&self, row: usize) -> &str {
        &self.keys_by_row[row]
    }

    /// The rows of the album in playing order; empty for an unknown key.
    pub fn rows(&self, key: &str) -> &[usize] {
        self.albums.get(key).map_or(&[], |album| &album.rows)
    }

    /// Every album in display order.
    pub fn keys(&self) -> &[String] {
        &self.sorted_keys
    }

    /// Albums with tracks by the artist; the argument is a group id or a plain name.
    pub fn keys_for_artist(&self, artist: &str) -> &[String] {
        self.groups
            .resolve(artist)
            .and_then(|id| self.keys_by_artist.get(id))
            .map_or(&[], Vec::as_slice)
    }

    /// Every track row of the artist, album by album.
    pub fn rows_for_artist(&self, artist: &str) -> Vec<usize> {
        let Some(id) = self.groups.resolve(artist) else {
            return Vec::new();
        };
        let rows = self
            .keys_for_artist(id)
            .iter()
            .flat_map(|key| self.rows(key));
        rows.copied()
            .filter(|&row| {
                self.groups
                    .performers(row)
                    .iter()
                    .any(|performer| performer == id)
            })
            .collect()
    }

    pub fn artists(&self) -> &ArtistGroups {
        &self.groups
    }

    /// The album title to show (empty for an album without a title).
    pub fn album_label(&self, key: &str) -> &str {
        self.albums.get(key).map_or("", |album| &album.label)
    }

    /// The most common year of the album's tracks, 0 when unknown or undecided.
    pub fn album_year(&self, key: &str) -> i32 {
        self.albums.get(key).map_or(0, |album| album.year)
    }

    /// True when the track's title, artist, album or album artist contains the needle (a `grouping::key`).
    pub fn matches(&self, row: usize, needle_key: &str) -> bool {
        self.search_text[row].contains(needle_key)
    }
}

/// Album keys by title, then credit. Spellings with the same grouping key sort as their first spelling, which keeps the
/// order total (sort_by may panic otherwise).
fn sorted_album_keys(albums: &HashMap<String, Album>, groups: &ArtistGroups) -> Vec<String> {
    fn first_spellings<'a>(names: impl Iterator<Item = &'a str>) -> HashMap<&'a str, &'a str> {
        let names: HashSet<&str> = names.collect();
        let mut first: HashMap<String, &str> = HashMap::new();
        let keyed: Vec<(&str, String)> = names.into_iter().map(|name| (name, key(name))).collect();
        for (name, key) in &keyed {
            let known = first.entry(key.clone()).or_insert(name);
            if name_less(name, known) {
                *known = name;
            }
        }
        keyed
            .iter()
            .map(|(name, key)| (*name, first[key]))
            .collect()
    }
    let credit = |album: &Album| groups.label(groups.credit(album.rows[0]));
    let titles = first_spellings(albums.values().map(|album| album.label.as_str()));
    let credits = first_spellings(albums.values().map(credit));
    let mut order: Vec<(&str, &str, &String)> = albums
        .iter()
        .map(|(key, album)| (titles[album.label.as_str()], credits[credit(album)], key))
        .collect();
    order.sort_by(|a, b| {
        name_cmp(a.0, b.0)
            .then_with(|| name_cmp(a.1, b.1))
            .then_with(|| a.2.cmp(b.2))
    });
    order.into_iter().map(|(_, _, key)| key.clone()).collect()
}

/// Matches whole path components: "/a" does not contain "/ab/x.mp3".
pub fn is_in_folder(path: &str, folder: &str) -> bool {
    // A chosen root folder ("/" or "D:\") already ends in its separator.
    path.strip_prefix(folder.trim_end_matches(is_separator))
        .is_some_and(|rest| rest.starts_with(is_separator))
}

/// The tracks of sources that are switched on: drops remote tracks of the disabled source ids and local tracks inside a
/// disabled folder. Run this before `duplicate_winners` so that only enabled copies compete.
pub fn enabled_tracks(
    tracks: &[Track],
    disabled_folders: &[String],
    disabled_sources: &HashSet<String>,
) -> Vec<Track> {
    let enabled = |t: &&Track| {
        if t.source_id.is_empty() {
            !disabled_folders
                .iter()
                .any(|folder| is_in_folder(&t.path, folder))
        } else {
            !disabled_sources.contains(&t.source_id)
        }
    };
    tracks.iter().filter(enabled).cloned().collect()
}

/// A title or artist without its "feat." part, spaces and punctuation.
fn duplicate_text(text: &str) -> String {
    static FEATURED: LazyLock<[Regex; 2]> = LazyLock::new(|| {
        [
            r"\(\s*feat\..*?\)|\[\s*feat\..*?\]",
            r"(?-u:\b)feat\..*\n?$",
        ]
        .map(|pattern| Regex::new(pattern).expect("constant pattern"))
    });
    let mut folded: String = grouping::case_fold(text).nfc().collect();
    if folded.contains("feat.") {
        for pattern in &*FEATURED {
            folded = pattern.replace_all(&folded, "").into_owned();
        }
    }
    folded.retain(|c| {
        !c.is_whitespace() && c.general_category_group() != GeneralCategoryGroup::Punctuation
    });
    folded
}

/// Maps every row to its best directly matching copy, or itself. Local copies win, then lossless ones, then the higher
/// bit rate and sample rate.
pub fn duplicate_winners(tracks: &[Track]) -> Vec<usize> {
    let mut winners: Vec<usize> = (0..tracks.len()).collect();
    let mut order = winners.clone();
    order.sort_by_key(|&row| {
        let t = &tracks[row];
        (
            Reverse((t.source_id.is_empty(), t.lossless, t.bitrate, t.sample_rate)),
            &t.source_id,
            &t.path,
        )
    });
    let releases: Vec<(String, String)> = tracks
        .iter()
        .map(|t| (key(&t.album), key(album_credit(t))))
        .collect();
    // Releases of the same title that are kept apart as albums (different credit, known years or release ids that
    // differ) may each hold the song. Copies in different folders of one album are duplicates.
    let separate_releases = |row: usize, candidate: usize| {
        let ((title, credit), (other_title, other_credit)) = (&releases[row], &releases[candidate]);
        if title.is_empty() || title != other_title {
            return false;
        }
        let (track, other) = (&tracks[row], &tracks[candidate]);
        credit != other_credit
            || (track.year != 0 && other.year != 0 && track.year != other.year)
            || (!track.release_mbid.is_empty()
                && !other.release_mbid.is_empty()
                && track.release_mbid != other.release_mbid)
    };
    // Only compare against visible representatives: duration tolerance is not transitive.
    // Song -> duration -> rows. Duration 0 is unknown; those copies are matched by file size instead.
    let mut visible: HashMap<(String, String), HashMap<u32, Vec<usize>>> = HashMap::new();
    let mut priority = vec![0; tracks.len()];
    for (i, &row) in order.iter().enumerate() {
        priority[row] = i;
        let track = &tracks[row];
        let title = duplicate_text(&track.title);
        let duration = track.duration_secs;
        if title.is_empty() || (duration == 0 && track.size == 0) {
            continue;
        }
        let by_duration = visible
            .entry((duplicate_text(&track.artist), title))
            .or_default();
        if duration == 0 {
            let similar_size = |other: u64| {
                u128::from(track.size.abs_diff(other)) * 20 <= u128::from(track.size.max(other))
            };
            let mut same_song = by_duration.get(&0).into_iter().flatten().copied();
            let copy = same_song
                .find(|&other| similar_size(tracks[other].size) && !separate_releases(row, other));
            winners[row] = copy.unwrap_or(row);
        } else {
            for near in duration.saturating_sub(3).max(1)..=duration.saturating_add(3) {
                let candidates = by_duration.get(&near).into_iter().flatten().copied();
                for candidate in candidates {
                    if priority[candidate] >= priority[winners[row]] {
                        break;
                    }
                    if !separate_releases(row, candidate) {
                        winners[row] = candidate;
                        break;
                    }
                }
            }
        }
        if winners[row] == row {
            by_duration.entry(duration).or_default().push(row);
        }
    }
    winners
}
