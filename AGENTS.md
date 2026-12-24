# Agent instructions for shellbeat-desktop

Desktop version of [Shellbeat](https://github.com/jussirantala/harbour-shellbeat), a music player for
local folders and SSH/SFTP servers, for macOS and Windows. One Rust crate with an egui interface.

- Build and test: `cargo test`, `cargo clippy --all-targets -- -D warnings`, `cargo fmt`.
- Releases: see the header of `.github/workflows/release.yml`.

## Commits

- Use [Conventional Commits](https://www.conventionalcommits.org/): `type(scope): summary`.
  Types: feat, fix, docs, test, refactor, perf, build, ci, chore.
  Mark breaking changes with `!` or a `BREAKING CHANGE:` footer.
- Commit after every completed change, in small logical commits. Do not leave finished work uncommitted.
- Keep `README.md` up to date with every user-visible change.
- Commit author email: `5900968+jussirantala@users.noreply.github.com`.
- The pre-commit hook runs `tools/check.sh --staged`. Run `tools/install-hooks.sh` once after cloning.
  Never bypass it with `--no-verify`; fix the reported problem instead.
- Commit only code that builds. Never commit build output, music files, private keys,
  passwords, host names, IP addresses or user names of real servers.

## Rules

- Test fixtures are generated at test time; never add real music to the repository.
- Never log or store secrets in plain text outside the app's private data directory.
- `plan.md` is a local, git-ignored plan. Keep it updated but never commit it.
- License: PolyForm Noncommercial 1.0.0.
