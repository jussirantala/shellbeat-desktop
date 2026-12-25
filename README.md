# Shellbeat Desktop

A music player for macOS and Windows that plays your music straight from an SSH/SFTP server and from local
folders. It is the desktop version of [Shellbeat](https://github.com/jussirantala/harbour-shellbeat) for
Sailfish OS. The server needs no extra software, only SSH.

Website: <https://jussirantala.github.io/shellbeat-desktop/>, made from `docs/` and published after every change there.

![Album list and the playing track](docs/albums.png)

## Features

**Library**
- Merges SFTP servers and local folders into one library of artists, albums and tracks, with search.
- Hides duplicates: a local copy wins, then lossless audio, then the higher bit rate.
- Each source has its own switch. Switched off, it disappears from the library without losing its index.
- Reads tags on the server when it has `ffprobe`, otherwise from parts of each file over SFTP. Rescans read
  only what changed, and saving a server scans only that server, or nothing when just its name or login changed.
- Playlists, with M3U8 export; the queue can be reordered and saved as a playlist.
- Select several artists, albums or tracks to play, queue or add them to a playlist.

**Playback**
- MP3, AAC and HE-AAC, ALAC, FLAC, Ogg Vorbis, Opus, WAV and AIFF, without added silence around the music.
- Downloads a server track ahead of playback, continues after a lost connection, and seeks anywhere at once.
- **Data saver:** a smaller Opus stream (needs `ffmpeg` on the server).
- Shuffle, repeat, media keys and the system's media controls, a mini player, and the queue and position from
  last time.

**Covers and lyrics**
- From the files and their folders. Lyrics can be plain or synchronized.
- Optional online lookups, all off by default: covers (MusicBrainz, Cover Art Archive), lyrics (LRCLIB) and a
  guitar tab search in the browser.

**Servers**
- Password, private key (OpenSSH, PEM, PuTTY) or SSH agent. To use a key in the agent, choose its `.pub` file;
  hardware keys work the same way.
- Shows a new server's key fingerprint before the first login and stops when the key changes.
- An alternative address, for example a VPN one, for when the main address cannot be reached.
- Passwords are kept in the macOS Keychain or the Windows Credential Manager.
- Save a copy of a track to your computer: the original file, or an MP3 of up to 320 kbps that the server makes
  (needs `ffmpeg` with `libmp3lame` there). Shellbeat never writes to the server.

The program is in English and Finnish.

![Lyrics next to the tracks of an album](docs/album-lyrics.png)

## Install

Needs macOS 11 or Windows 10 (x64), or newer. Download the `.dmg` (macOS) or the `.zip` (Windows) from the
[Releases](https://github.com/jussirantala/shellbeat-desktop/releases) page. The packages are not signed with a paid
certificate, so the system warns once:

- **macOS:** open the disk image and drag Shellbeat to Applications. After the first try to open it, choose
  System Settings > Privacy & Security > Open Anyway.
- **Windows:** unpack the zip and start `Shellbeat.exe`. In the SmartScreen window choose More info > Run anyway.

## Shortcuts

Use Cmd on macOS and Ctrl on Windows.

| Keys | Action |
|---|---|
| Space | Play or pause |
| Cmd/Ctrl+Left, Right | Previous, next track |
| Shift+Left, Right | Seek 10 seconds |
| Cmd/Ctrl+Up, Down | Volume |
| Cmd/Ctrl+1 to 6 | Artists, Albums, Playlists, Queue, Sources, Settings |
| Cmd/Ctrl+, | Settings |
| Cmd/Ctrl+F | Search |
| Esc, Alt+Left, Cmd/Ctrl+[, mouse back button | Back |
| Cmd/Ctrl+click, Shift+click, Cmd/Ctrl+A | Select several artists, albums or tracks |
| Delete | Remove the focused row of the queue or a playlist |

## Build

Needs [Rust](https://rustup.rs) and CMake.

```sh
cargo run --release          # macOS and Windows
tools/package-macos.sh       # Shellbeat.app in a disk image, in dist/
```

Pushing a `vX.Y.Z` tag builds the macOS (universal) and Windows (x64) packages and publishes them on the
Releases page.

## Contributing

Pull requests go to `main`. Use [Conventional Commits](https://www.conventionalcommits.org) for commit
messages, enable the hooks with `tools/install-hooks.sh`, and run `tools/check.sh` before pushing.

## License

Shellbeat Desktop is licensed under the PolyForm Noncommercial License 1.0.0, see [LICENSE.md](LICENSE.md).
The bundled Source Sans 3 font has its own licence, the SIL Open Font License, see
[assets/fonts/OFL.txt](assets/fonts/OFL.txt).
The licences of the libraries in the program are in [THIRD-PARTY-NOTICES.md](THIRD-PARTY-NOTICES.md), made by
`tools/third-party-notices.py`; run it again when the dependencies change.

## Support

If you like the project, you can support its development through the Sponsor button on GitHub.
