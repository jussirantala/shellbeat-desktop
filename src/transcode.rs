//! Data saver: the SFTP server transcodes a track to Ogg Opus with ffmpeg and the app streams its stdout.
//! Remote commands are built here; file names are always single-quoted for the remote POSIX shell.

/// Non-interactive SSH shells often lack the user's own bin directories; /usr/bin is added in case PATH is minimal.
const REMOTE_PATH_SETUP: &str =
    r#"PATH="$HOME/.local/bin:$HOME/bin:$PATH:/usr/bin"; export PATH; "#;

/// Exit status of [`ffmpeg_check_command`] when there is no ffmpeg.
pub const FFMPEG_MISSING_STATUS: i32 = 10;
/// Exit status of [`ffmpeg_check_command`] when ffmpeg has no libopus encoder.
pub const OPUS_MISSING_STATUS: i32 = 11;

/// A track plays as the original when its bitrate is at most this percentage of the Opus target.
pub const ORIGINAL_PASSTHROUGH_PERCENT: u64 = 110;

/// Single-quotes text for a POSIX shell, so quotes, spaces, $, backticks, ; and newlines stay literal.
pub fn shell_quote(text: &str) -> String {
    format!("'{}'", text.replace('\'', r"'\''"))
}

/// Exit status 0: ffmpeg with the libopus encoder exists.
pub fn ffmpeg_check_command() -> String {
    format!(
        "{REMOTE_PATH_SETUP}command -v ffmpeg >/dev/null 2>&1 || exit {FFMPEG_MISSING_STATUS}; \
         ffmpeg -hide_banner -v error -encoders 2>/dev/null | grep -q ' libopus ' || exit {OPUS_MISSING_STATUS}"
    )
}

/// Opus bitrate in kbit/s of a Data saver preset, `None` for an invalid preset.
pub fn opus_kbps_for_preset(preset: usize) -> Option<u32> {
    [64, 96, 128, 256, 320].get(preset).copied()
}

/// True if re-encoding an original of `bitrate_bps` (0 = unknown, never small enough) would save little data.
pub fn original_small_enough(bitrate_bps: u32, opus_kbps: u32) -> bool {
    bitrate_bps > 0
        && u64::from(bitrate_bps) * 100
            <= u64::from(opus_kbps) * 1000 * ORIGINAL_PASSTHROUGH_PERCENT
}

/// Writes the first audio stream of `path` from `start_secs` on as Ogg Opus to stdout; `exec` replaces the shell, so
/// closing the SSH channel ends ffmpeg. `None` for an unusable path (empty or containing NUL) or bitrate.
pub fn ffmpeg_transcode_command(path: &str, start_secs: f64, kbps: u32) -> Option<String> {
    if path.is_empty() || path.contains('\0') || !(8..=512).contains(&kbps) {
        return None;
    }
    let start = if start_secs > 0.0 {
        format!(" -ss {start_secs:.3}")
    } else {
        String::new()
    };
    let input = shell_quote(&option_safe_path(path));
    Some(format!(
        "{REMOTE_PATH_SETUP}exec ffmpeg -nostdin -v error{start} -i {input} \
         -map 0:a:0 -vn -c:a libopus -b:a {kbps}k -f ogg -"
    ))
}

/// A relative path gets a "./" prefix so that a leading '-' cannot be taken for an option.
pub(crate) fn option_safe_path(path: &str) -> String {
    if path.starts_with('/') {
        path.to_owned()
    } else {
        format!("./{path}")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Quoting is checked against a real POSIX shell: it must print every nasty name back unchanged.
    #[cfg(unix)]
    #[test]
    fn quoting_survives_a_real_shell() {
        let names = [
            "plain.mp3",
            "it's.mp3",
            "two words.mp3",
            "$HOME/$(id)/`id`.mp3",
            "a\"b\\c;d|e&f>g.mp3",
            "-rf.mp3",
            "line\nbreak.mp3",
            "'''",
            "*?[x].mp3",
            "Ä ö.flac",
            "",
        ];
        for name in names {
            let output = std::process::Command::new("/bin/sh")
                .arg("-c")
                .arg(format!("printf %s {}", shell_quote(name)))
                .output()
                .unwrap();
            assert_eq!(output.stdout, name.as_bytes());
        }
    }

    #[test]
    fn transcode_command() {
        assert_eq!(shell_quote("it's"), r"'it'\''s'");
        let command = ffmpeg_transcode_command("/music/it's $(x) `y`.flac", 12.5, 96).unwrap();
        assert!(command.ends_with(
            r"exec ffmpeg -nostdin -v error -ss 12.500 -i '/music/it'\''s $(x) `y`.flac' -map 0:a:0 -vn -c:a libopus -b:a 96k -f ogg -"
        ));
        let plain = ffmpeg_transcode_command("-x.mp3", 0.0, 320).unwrap();
        assert!(!plain.contains("-ss") && plain.contains("-i './-x.mp3'"));
        assert!(plain.contains("-c:a libopus -b:a 320k -f ogg -"));
        for (path, kbps) in [("", 64), ("/a\0b", 64), ("/a.mp3", 0), ("/a.mp3", 513)] {
            assert_eq!(ffmpeg_transcode_command(path, 0.0, kbps), None);
        }
        assert!(ffmpeg_check_command().contains("libopus"));
    }

    #[test]
    fn presets_and_passthrough() {
        let presets: Vec<_> = (0..6).map(opus_kbps_for_preset).collect();
        assert_eq!(
            presets,
            [Some(64), Some(96), Some(128), Some(256), Some(320), None]
        );
        for (kbps, threshold) in [
            (64, 70_400),
            (96, 105_600),
            (128, 140_800),
            (256, 281_600),
            (320, 352_000),
        ] {
            assert!(original_small_enough(threshold - 1, kbps));
            assert!(original_small_enough(threshold, kbps));
            assert!(!original_small_enough(threshold + 1, kbps));
        }
        assert!(!original_small_enough(0, 96) && !original_small_enough(1000, 0));
    }
}
