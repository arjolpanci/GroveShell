# Contributing to GroveShell

For a bug report, include your Windows build, GroveShell version, steps to
reproduce, and what you expected and saw. For display issues, include
monitor layout and scaling. Review screenshots and logs for private data
before posting. Report vulnerabilities privately through GitHub Security
Advisories or directly to the maintainer.

## Build and test

On Windows 11 x64, install Git, stable Rust with the MSVC toolchain, and
Visual Studio Build Tools with **Desktop development with C++** and the
Windows SDK. From the repository root in PowerShell, run these checks
before and after your change.

```powershell
cargo build --workspace
cargo test --workspace
git diff --check
```

## Try a local build

Use a disposable Windows session for desktop testing. Save your work and
quit any installed copy first. The dashboard stops existing GroveShell
processes, rebuilds the workspace and starts the development shell.
Run it from a normal, unelevated PowerShell window.

```powershell
.\scripts\dev-start.ps1
```

Press **P** to ping the host. Press **S** to shut down and check that the
Windows taskbar and your windows return. **Q** exits only the dashboard
and leaves the shell running.

If the desktop becomes unusable, press **Ctrl+Shift+Esc** to open Task
Manager. Choose **Run new task**, start PowerShell, change to the repository
root and run `.\scripts\recover.ps1`.

## Make a change

- Keep Explorer available until the replacement controls can paint.
  Test clean shutdown and recovery after an interrupted startup.
- Keep slow work off input and animation paths. Recheck the target window
  before acting and respect changes in focus.
- Document the safety invariant of each new `unsafe` block. Release state
  borrows before calling Windows APIs that can reenter a window procedure.
- Add a regression test for each fix. For UI changes, try rapid input,
  mixed display scaling, reduced motion and the rendering fallback.
  For focus changes, also try minimized and elevated windows.
- For installer changes, compile the installer using the commands below.

## Submit a pull request

Create a topic branch from `main`. Keep commits focused and independently
buildable. Sign off each commit under the Developer Certificate of Origin
to certify that you have the right to submit the contribution.

```powershell
git diff --cached --check
git commit -s -m "Describe the change"
```

Open a pull request against `main`. Describe the problem, how the change
addresses it, what you tested and what remains unverified. Include a
screenshot for visible changes and explain any architectural or privilege
decisions that reviewers should consider.

## Build the installer locally

Install [Inno Setup 6](https://jrsoftware.org/isinfo.php), then run

```powershell
cargo build --workspace --release
powershell -File installer\make-assets.ps1
& "${env:ProgramFiles(x86)}\Inno Setup 6\ISCC.exe" /DAppVersion=0.0.0-dev installer\groveshell.iss
```

The installer lands in `target\installer`.

## Publish a release (maintainers)

Pushing a branch named `release/MAJOR.MINOR.PATCH` triggers the release
workflow. It sets the build version from the branch name, tests and builds
the workspace, and publishes the installer and SHA-256 checksum on GitHub
under `vMAJOR.MINOR.PATCH`. Leave the version on `main` unchanged.

Use a new version for every release. The workflow rejects existing tags.
A suffix such as `-beta.1` creates a prerelease that the updater skips.
Signing requires the repository secrets `WINDOWS_CERTIFICATE` (base64
encoded PFX) and `WINDOWS_CERTIFICATE_PASSWORD`.
