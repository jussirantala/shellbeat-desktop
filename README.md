# Shellbeat Desktop

Desktop version of [Shellbeat](https://github.com/jussirantala/harbour-shellbeat), a music player that
plays your music straight from an SSH/SFTP server and from local folders.

**Status:** in development. There is no release to install yet.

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
