//! What is persisted of the play queue, and how playback moves through it.

use serde_json::{Value, json};

use crate::model::{Repeat, TrackRef};

#[derive(Debug, Clone, Default, PartialEq)]
pub struct QueueState {
    pub items: Vec<TrackRef>,
    /// Current item; `None` when the queue is empty.
    pub index: Option<usize>,
    pub position_ms: u64,
    pub shuffle: bool,
    pub repeat: Repeat,
}

pub fn serialize(state: &QueueState) -> Vec<u8> {
    let items: Vec<Value> = state
        .items
        .iter()
        .map(|item| json!({"s": item.source, "p": item.path, "t": item.title, "a": item.artist, "o": item.orig}))
        .collect();
    let repeat = match state.repeat {
        Repeat::Off => 0,
        Repeat::All => 1,
        Repeat::One => 2,
    };
    json!({"version": 1, "items": items, "index": state.index, "position": state.position_ms,
           "shuffle": state.shuffle, "repeat": repeat})
    .to_string()
    .into_bytes()
}

/// Tolerates garbage: invalid JSON gives an empty state; index, position and repeat are clamped to valid values.
pub fn parse(data: &[u8]) -> QueueState {
    let root: Value = serde_json::from_slice(data).unwrap_or_default();
    let text = |item: &Value, name: &str| item[name].as_str().unwrap_or_default().to_owned();
    let number = |value: &Value| usize::try_from(value.as_i64().unwrap_or(0).max(0)).unwrap_or(0);
    let items: Vec<TrackRef> = root["items"]
        .as_array()
        .into_iter()
        .flatten()
        .map(|item| TrackRef {
            source: text(item, "s"),
            path: text(item, "p"),
            title: text(item, "t"),
            artist: text(item, "a"),
            orig: number(&item["o"]),
        })
        .filter(|item| !item.path.is_empty())
        .collect();
    if items.is_empty() {
        return QueueState::default();
    }
    QueueState {
        index: Some(number(&root["index"]).min(items.len() - 1)),
        position_ms: root["position"].as_f64().unwrap_or(0.0) as u64, // the cast clamps negative numbers to 0
        shuffle: root["shuffle"].as_bool().unwrap_or(false),
        repeat: match root["repeat"].as_i64() {
            Some(1) => Repeat::All,
            Some(2) => Repeat::One,
            _ => Repeat::Off,
        },
        items,
    }
}

/// Index of the nearest available entry from `from` moving by `step` (+1/-1), not counting `from` itself.
pub fn next_playable_index(
    available: &[bool],
    from: usize,
    step: i32,
    wrap: bool,
) -> Option<usize> {
    let count = available.len();
    if from >= count || !matches!(step, 1 | -1) {
        return None;
    }
    let mut i = from;
    loop {
        i = match (i, step) {
            (0, -1) if wrap => count - 1,
            (0, -1) => return None,
            (_, -1) => i - 1,
            _ if i + 1 < count => i + 1,
            _ if wrap => 0,
            _ => return None,
        };
        if i == from {
            return None;
        }
        if available[i] {
            return Some(i);
        }
    }
}

/// What happens after the track `current`: `step` +1 is "next", -1 is "previous"; `user` is a button press, otherwise the
/// track ended by itself. Repeat one repeats only a track that ended; buttons move on and wrap like repeat all. Missing
/// tracks are skipped. Returns the index to play (`current` means "play it again"), or `None` for "stop".
pub fn advance_index(
    available: &[bool],
    current: usize,
    step: i32,
    repeat: Repeat,
    user: bool,
) -> Option<usize> {
    let playable = *available.get(current)?;
    if repeat == Repeat::One && !user && playable {
        return Some(current);
    }
    let repeats = repeat != Repeat::Off;
    // The only playable track repeats.
    next_playable_index(available, current, step, repeats)
        .or((repeats && playable).then_some(current))
}

/// Result[k] is the index of the item to put at position k; `keep` (the playing track) goes first and the rest follows
/// in random order. Deterministic for a given seed.
pub fn shuffle_order(count: usize, keep: Option<usize>, seed: u64) -> Vec<usize> {
    let mut order: Vec<usize> = (0..count).collect();
    let mut start = 0;
    if let Some(keep) = keep.filter(|&keep| keep < count) {
        order[..=keep].rotate_right(1);
        start = 1;
    }
    let mut state = seed;
    for i in (start + 1..count).rev() {
        // SplitMix64; the bias of the modulo is far below anything audible.
        state = state.wrapping_add(0x9E37_79B9_7F4A_7C15);
        let mut z = state;
        z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
        z ^= z >> 31;
        order.swap(i, start + (z % (i - start + 1) as u64) as usize);
    }
    order
}

/// Undoes a shuffle: `original_position[i]` is the `TrackRef::orig` of item i. Items without one (added while shuffled)
/// go last in their current order.
pub fn unshuffle_order(original_position: &[usize]) -> Vec<usize> {
    let mut order: Vec<usize> = (0..original_position.len()).collect();
    order.sort_by_key(|&i| original_position[i].wrapping_sub(1)); // 0 becomes the largest
    order
}

#[cfg(test)]
mod tests {
    use super::*;
    use Repeat::{All, Off, One};

    #[test]
    fn state_round_trip() {
        let item = |source: &str, path: &str, title: &str, artist: &str, orig| TrackRef {
            source: source.into(),
            path: path.into(),
            title: title.into(),
            artist: artist.into(),
            orig,
        };
        let state = QueueState {
            items: vec![
                item("", "/m/a.mp3", "A", "X", 2),
                item("src", "/srv/b \"q\".flac", "B\nline", "Y", 1),
                item("", "/m/c.mp3", "C", "", 0),
            ],
            index: Some(1),
            position_ms: 123_456,
            shuffle: true,
            repeat: One,
        };
        assert_eq!(parse(&serialize(&state)), state);
        assert_eq!(
            parse(&serialize(&QueueState::default())),
            QueueState::default()
        );
    }

    #[test]
    fn garbage_is_repaired() {
        for garbage in [
            "",
            "not json",
            "[1,2]",
            r#"{"items":[],"index":3}"#,
            r#"{"items":7}"#,
        ] {
            assert_eq!(parse(garbage.as_bytes()), QueueState::default());
        }
        let bad = parse(
            br#"{"items":[{"p":"/a.mp3","o":-3,"t":5},{"p":""},{"x":1},4,{"p":"/b.mp3"}],"index":99,"position":-5,"repeat":7}"#,
        );
        assert_eq!((bad.items.len(), bad.items[0].orig), (2, 0));
        assert_eq!((bad.index, bad.position_ms, bad.repeat), (Some(1), 0, Off));
        assert_eq!(
            parse(br#"{"items":[{"p":"/a.mp3"}],"index":-4}"#).index,
            Some(0)
        );
    }

    #[test]
    fn missing_tracks_are_skipped() {
        let available = [true, false, false, true, false];
        assert_eq!(next_playable_index(&available, 0, 1, false), Some(3));
        assert_eq!(next_playable_index(&available, 3, 1, false), None);
        assert_eq!(next_playable_index(&available, 3, 1, true), Some(0));
        assert_eq!(next_playable_index(&available, 3, -1, false), Some(0));
        assert_eq!(next_playable_index(&available, 0, -1, false), None);
        assert_eq!(next_playable_index(&available, 0, -1, true), Some(3));
        assert_eq!(next_playable_index(&[true], 0, 1, true), None); // only the current track
        assert_eq!(next_playable_index(&[false, false], 0, 1, true), None);
        assert_eq!(next_playable_index(&[], 0, 1, true), None);
        assert_eq!(next_playable_index(&available, 1, 1, false), Some(3)); // from a missing current track
    }

    #[test]
    fn repeat_modes() {
        let all = [true, true, true];
        // Off: the queue ends after the last track, buttons stop at the ends.
        assert_eq!(advance_index(&all, 0, 1, Off, false), Some(1));
        assert_eq!(advance_index(&all, 2, 1, Off, false), None);
        assert_eq!(advance_index(&all, 2, 1, Off, true), None);
        assert_eq!(advance_index(&all, 0, -1, Off, true), None);
        // All: wraps both ways, ended tracks and buttons alike.
        assert_eq!(advance_index(&all, 2, 1, All, false), Some(0));
        assert_eq!(advance_index(&all, 2, 1, All, true), Some(0));
        assert_eq!(advance_index(&all, 0, -1, All, true), Some(2));
        // One: a track that ends repeats; the buttons still move on.
        assert_eq!(advance_index(&all, 1, 1, One, false), Some(1));
        assert_eq!(advance_index(&all, 2, 1, One, false), Some(2));
        assert_eq!(advance_index(&all, 1, 1, One, true), Some(2));
        assert_eq!(advance_index(&all, 2, 1, One, true), Some(0));
        assert_eq!(advance_index(&all, 0, -1, One, true), Some(2));
        // A single track.
        assert_eq!(advance_index(&[true], 0, 1, Off, false), None);
        assert_eq!(advance_index(&[true], 0, 1, All, false), Some(0));
        assert_eq!(advance_index(&[true], 0, 1, One, false), Some(0));
        assert_eq!(advance_index(&[true], 0, 1, All, true), Some(0));
        // Missing tracks are skipped; a missing current track does not repeat.
        let gaps = [true, false, true];
        assert_eq!(advance_index(&gaps, 0, 1, Off, false), Some(2));
        assert_eq!(advance_index(&gaps, 2, 1, All, false), Some(0));
        assert_eq!(advance_index(&gaps, 1, 1, One, false), Some(2));
        assert_eq!(advance_index(&gaps, 0, 1, Off, true), Some(2));
        assert_eq!(advance_index(&gaps, 2, -1, Off, true), Some(0));
        assert_eq!(advance_index(&[false, false], 0, 1, All, false), None);
        assert_eq!(advance_index(&[false, false], 0, 1, All, true), None);
        assert_eq!(advance_index(&[false, true], 1, 1, All, false), Some(1));
        assert_eq!(advance_index(&[], 0, 1, All, false), None);
        assert_eq!(advance_index(&all, 3, 1, All, false), None);
    }

    #[test]
    fn shuffle_and_restore() {
        let order = shuffle_order(10, Some(4), 42);
        assert_eq!(order[0], 4); // the playing track stays first
        let mut sorted = order.clone();
        sorted.sort_unstable();
        assert_eq!(sorted, (0..10).collect::<Vec<_>>());
        assert_eq!(shuffle_order(10, Some(4), 42), order);
        assert!((1..20).any(|seed| shuffle_order(10, Some(4), seed) != order));
        assert!(shuffle_order(0, Some(0), 1).is_empty());
        assert_eq!(shuffle_order(1, Some(0), 1), [0]);
        assert_eq!(shuffle_order(3, Some(7), 1).len(), 3);
        assert_eq!(shuffle_order(3, None, 1).len(), 3);
        // Every item reaches every position.
        for position in 1..5 {
            let seen: std::collections::HashSet<_> = (0..200)
                .map(|seed| shuffle_order(5, Some(2), seed)[position])
                .collect();
            assert_eq!(seen.len(), 4);
        }

        let origin: Vec<usize> = order.iter().map(|i| i + 1).collect();
        let restored: Vec<usize> = unshuffle_order(&origin).iter().map(|&k| order[k]).collect();
        assert_eq!(restored, sorted);
        // One item removed while shuffled, one added: the added one goes last, the others keep their original order.
        let mut edited = origin;
        edited.remove(3);
        edited.push(0);
        let after = unshuffle_order(&edited);
        assert_eq!((after.len(), after[9]), (10, 9));
        assert!(after[..9].is_sorted_by_key(|&i| edited[i]));
        assert_eq!(unshuffle_order(&[0, 2, 0, 1]), [3, 1, 0, 2]);
        assert!(unshuffle_order(&[]).is_empty());
    }
}
