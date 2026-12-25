//! Playlist export as extended M3U.

use std::fmt::Write;

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct M3uEntry {
    /// File path or sftp:// URI.
    pub location: String,
    pub title: String,
    pub artist: String,
    /// 0 when unknown.
    pub duration_secs: u32,
}

fn is_control(c: char) -> bool {
    c < ' ' || c == '\x7f'
}

fn one_line(text: &str) -> String {
    let spaced = text.replace(
        |c| is_control(c) || matches!(c, '\u{2028}' | '\u{2029}'),
        " ",
    );
    spaced.trim().to_owned()
}

/// "sftp://host[:port]/path" with the path percent-encoded; never contains a user name.
pub fn sftp_uri(host: &str, port: u16, path: &str) -> String {
    let mut uri = String::from("sftp://");
    if host.contains(':') {
        uri += &format!("[{}]", host.replace('%', "%25"));
    } else {
        uri += host;
    }
    if port != 22 && port > 0 {
        uri += &format!(":{port}");
    }
    if !path.starts_with('/') {
        uri.push('/');
    }
    for byte in crate::ssh::path_bytes(path) {
        if byte.is_ascii_alphanumeric() || b"/-._~".contains(&byte) {
            uri.push(char::from(byte));
        } else {
            let _ = write!(uri, "%{byte:02X}");
        }
    }
    uri
}

/// Entries whose location contains a line break are skipped; line breaks and control characters in titles are replaced
/// by spaces so that a tag cannot inject extra lines.
pub fn build_m3u8(entries: &[M3uEntry]) -> String {
    let mut text = String::from("#EXTM3U\n");
    for entry in entries {
        if entry.location.is_empty()
            || entry
                .location
                .contains(['\n', '\r', '\u{2028}', '\u{2029}'])
        {
            continue;
        }
        let (artist, title) = (one_line(&entry.artist), one_line(&entry.title));
        let separator = if artist.is_empty() || title.is_empty() {
            ""
        } else {
            " - "
        };
        let duration = match entry.duration_secs {
            0 => -1,
            seconds => i64::from(seconds),
        };
        let _ = writeln!(
            text,
            "#EXTINF:{duration},{artist}{separator}{title}\n{}",
            entry.location
        );
    }
    text
}

/// File name (without directory) for an exported playlist, with path separators and other troublesome characters
/// replaced.
pub fn m3u_file_name(playlist_name: &str) -> String {
    let safe = playlist_name.replace(|c| is_control(c) || r#"/\:*?"<>|"#.contains(c), "_");
    let mut units = 0;
    let short: String = safe
        .trim()
        .trim_start_matches('.')
        .chars()
        .take_while(|c| {
            units += c.len_utf16();
            units <= 100
        })
        .collect();
    let name = match short.trim_end_matches(['.', ' ']).trim_start() {
        "" => "playlist",
        name => name,
    };
    let reserved = if is_device_name(name) { "_" } else { "" };
    format!("{reserved}{name}.m3u8")
}

/// Windows opens a device for these names, whatever extension follows.
fn is_device_name(name: &str) -> bool {
    let stem = name.split('.').next().unwrap_or_default().trim_end();
    let stem = stem.to_ascii_uppercase();
    let port = stem.strip_prefix("COM").or(stem.strip_prefix("LPT"));
    matches!(&*stem, "CON" | "PRN" | "AUX" | "NUL" | "CONIN$" | "CONOUT$")
        || port.is_some_and(|n| {
            let mut digits = n.chars();
            digits.next().is_some_and(|c| "0123456789¹²³".contains(c)) && digits.next().is_none()
        })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sftp_uris() {
        assert_eq!(
            sftp_uri("host.example", 22, "/music/a b/ü#.mp3"),
            "sftp://host.example/music/a%20b/%C3%BC%23.mp3"
        );
        assert_eq!(
            sftp_uri("host.example", 22, "/a\u{ffff}F6.mp3"),
            "sftp://host.example/a%F6.mp3"
        );
        assert_eq!(
            sftp_uri("host.example", 2222, "rel/x.mp3"),
            "sftp://host.example:2222/rel/x.mp3"
        );
        assert_eq!(
            sftp_uri("2001:db8::1", 2222, "/x.mp3"),
            "sftp://[2001:db8::1]:2222/x.mp3"
        );
        assert_eq!(
            sftp_uri("fe80::1%wlan0", 22, "/x.mp3"),
            "sftp://[fe80::1%25wlan0]/x.mp3"
        );
        assert_eq!(
            sftp_uri("2001:db8::1", 22, "/x.mp3"),
            "sftp://[2001:db8::1]/x.mp3"
        );
        assert_eq!(sftp_uri("h", 22, "/a@b/c"), "sftp://h/a%40b/c"); // no user name part
    }

    #[test]
    fn playlist_text() {
        let entry = |location: &str, title: &str, artist: &str, duration_secs| M3uEntry {
            location: location.into(),
            title: title.into(),
            artist: artist.into(),
            duration_secs,
        };
        let text = build_m3u8(&[
            entry("/home/u/Music/a.mp3", "Song", "Band", 215),
            entry(
                "sftp://h/x.flac",
                "Evil\n#EXTINF:1,injected\r\n/etc/passwd",
                "A\tB",
                0,
            ),
            entry("/bad\nname.mp3", "Skipped", "", 10),
            entry("", "No location", "", 10),
            entry("/m/only-title.mp3", "T", "", 61),
            entry("/m/only-artist.mp3", "", "X", 61),
        ]);
        assert_eq!(
            text,
            "#EXTM3U\n#EXTINF:215,Band - Song\n/home/u/Music/a.mp3\n\
             #EXTINF:-1,A B - Evil #EXTINF:1,injected  /etc/passwd\nsftp://h/x.flac\n\
             #EXTINF:61,T\n/m/only-title.mp3\n#EXTINF:61,X\n/m/only-artist.mp3\n"
        );
        assert_eq!(build_m3u8(&[]), "#EXTM3U\n");
    }

    #[test]
    fn windows_device_names_and_trailing_dots() {
        for name in [
            "CON", "nul", "Com1", "LPT9", "COM²", "aux.old", "PRN .x", "CONIN$", "con. ",
        ] {
            assert!(m3u_file_name(name).starts_with('_'), "{name}");
        }
        assert_eq!(m3u_file_name("NUL"), "_NUL.m3u8");
        for name in ["CONcert", "COM", "COM10", "LPTx", "a.con", "Null"] {
            assert_eq!(m3u_file_name(name), format!("{name}.m3u8"));
        }
        assert_eq!(m3u_file_name("Mix... . "), "Mix.m3u8");
        // Also when the length limit makes the end.
        let long = format!("{} . tail", "x".repeat(98));
        assert_eq!(m3u_file_name(&long), format!("{}.m3u8", "x".repeat(98)));
    }

    #[test]
    fn file_names() {
        assert_eq!(m3u_file_name("Road trip"), "Road trip.m3u8");
        assert_eq!(m3u_file_name("../../etc/passwd"), "_.._etc_passwd.m3u8");
        assert_eq!(
            m3u_file_name("a/b\\c:d*e?f\"g<h>i|j"),
            "a_b_c_d_e_f_g_h_i_j.m3u8"
        );
        for empty in ["...", "", "  "] {
            assert_eq!(m3u_file_name(empty), "playlist.m3u8");
        }
        assert_eq!(m3u_file_name(".hidden"), "hidden.m3u8");
        assert_eq!(m3u_file_name("tab\there\nnewline"), "tab_here_newline.m3u8");
        assert_eq!(m3u_file_name(&"x".repeat(300)).len(), 100 + 5);
    }
}
