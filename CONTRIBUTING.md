# Contributing to GroveShell

This project is in Phase 0 (foundation). Read `docs/PROJECT_PLAN.md` before
proposing changes — it defines the phase roadmap, non-goals, and the
per-task workflow expected when working with a coding agent (§17).

## Ground rules

- Every change must keep `cargo build --workspace` and `cargo test --workspace`
  passing on Windows.
- New `unsafe` blocks must be narrowly scoped and carry a safety comment
  explaining the invariant being relied upon.
- Architectural decisions — especially anything touching undocumented APIs,
  privilege escalation, or shell-mode behavior — get an ADR under `docs/adr/`.
- No feature that changes what's visible/interactive on the desktop ships
  without a note on which phase (per `docs/PROJECT_PLAN.md` §16) it belongs to.
- Sign off your commits (Developer Certificate of Origin): add
  `Signed-off-by: Your Name <email>` to commit messages (`git commit -s`).

## Development setup

Windows 11 x64, Rust stable (`rustup default stable`). No other SDKs are
required for Phase 0.

## Releasing

Releases are cut from release branches. Pushing a branch named
`release/MAJOR.MINOR.PATCH` runs `.github/workflows/release.yml`, which
builds and tests GroveShell at that version, builds the installer
(`installer/groveshell.iss`), and publishes GitHub release
`vMAJOR.MINOR.PATCH` with the installer and its SHA-256 attached.
Installed copies find it through their daily update check.

```powershell
git switch -c release/1.0.0
git push -u origin release/1.0.0
```

- The version comes from the branch name and is written into the build;
  `Cargo.toml` on `main` doesn't need bumping.
- A suffix such as `release/1.1.0-beta.1` publishes a pre-release, which the
  update check skips.
- Each version is released once. Pushing to a branch whose tag already exists
  fails; fixes go out from the next version's branch.
- Code signing switches on when the repository has the secrets
  `WINDOWS_CERTIFICATE` (the .pfx, base64) and
  `WINDOWS_CERTIFICATE_PASSWORD`.

To build the installer locally, install [Inno Setup 6](https://jrsoftware.org/isinfo.php) and run:

```powershell
cargo build --workspace --release
powershell -File installer\make-assets.ps1
& "${env:ProgramFiles(x86)}\Inno Setup 6\ISCC.exe" /DAppVersion=0.0.0-dev installer\groveshell.iss
```

The installer lands in `target\installer`.
