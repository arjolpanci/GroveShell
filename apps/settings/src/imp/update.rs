//! Finding, downloading and starting newer GroveShell releases.
//!
//! Releases are GitHub releases of this repository, each carrying the
//! Inno Setup installer and a `.sha256` file beside it (see
//! `.github/workflows/release.yml`). A check reads the latest release;
//! installing downloads the installer, verifies it against its checksum,
//! and starts it. The installer stops the running shell, replaces the
//! files and starts the new Settings, so nothing here has to.
//!
//! Network work runs on its own thread. What it found lives in a
//! process-wide [`Status`] behind a mutex, and every change is announced
//! to the tray window with `WM_UPDATE_CHANGED`, which repaints the About
//! page and, for a newly found release, shows a notification once.

use std::cmp::Ordering;
use std::path::PathBuf;
use std::sync::atomic::{AtomicIsize, Ordering as AtomicOrdering};
use std::sync::Mutex;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use windows::Win32::Foundation::{HWND, LPARAM, WPARAM};
use windows::Win32::UI::WindowsAndMessaging::{PostMessageW, WM_APP};

use super::http;

/// The repository releases come from.
pub(crate) const REPO: &str = "arjolpanci/GroveShell";
const LATEST_RELEASE: &str = "https://api.github.com/repos/arjolpanci/GroveShell/releases/latest";
/// How often the background check looks, at most.
const CHECK_EVERY: Duration = Duration::from_secs(24 * 60 * 60);

/// Posted to the tray window whenever [`status`] changes; `wparam` is 1
/// when a check that nobody asked for has just found a new release.
pub(crate) const WM_UPDATE_CHANGED: u32 = WM_APP + 4;

/// A release version: `major.minor.patch`, optionally `-pre`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Version {
    major: u64,
    minor: u64,
    patch: u64,
    pre: Option<String>,
}

impl Version {
    /// Parses `1.2.3`, `v1.2.3` or `1.2.3-beta.1`.
    pub(crate) fn parse(text: &str) -> Option<Self> {
        let text = text.trim().trim_start_matches('v');
        let (core, pre) = match text.split_once('-') {
            Some((core, pre)) if !pre.is_empty() => (core, Some(pre.to_string())),
            Some(_) => return None,
            None => (text, None),
        };
        let mut parts = core.split('.').map(|p| p.parse::<u64>().ok());
        let (major, minor, patch) = (parts.next()??, parts.next()??, parts.next()??);
        if parts.next().is_some() {
            return None;
        }
        Some(Self { major, minor, patch, pre })
    }

    /// The version this build was made as.
    pub(crate) fn current() -> Self {
        Self::parse(env!("CARGO_PKG_VERSION")).expect("the crate version is a valid version")
    }
}

impl Ord for Version {
    fn cmp(&self, other: &Self) -> Ordering {
        (self.major, self.minor, self.patch).cmp(&(other.major, other.minor, other.patch)).then_with(|| {
            // A pre-release comes before the release it leads up to.
            match (&self.pre, &other.pre) {
                (None, None) => Ordering::Equal,
                (None, Some(_)) => Ordering::Greater,
                (Some(_), None) => Ordering::Less,
                (Some(a), Some(b)) => a.cmp(b),
            }
        })
    }
}

impl PartialOrd for Version {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}

impl std::fmt::Display for Version {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}.{}.{}", self.major, self.minor, self.patch)?;
        if let Some(pre) = &self.pre {
            write!(f, "-{pre}")?;
        }
        Ok(())
    }
}

#[derive(Clone, Debug, PartialEq)]
pub(crate) struct Asset {
    pub(crate) name: String,
    pub(crate) url: String,
    pub(crate) size: u64,
}

#[derive(Clone, Debug, PartialEq)]
pub(crate) struct Release {
    pub(crate) version: Version,
    /// The release's page on GitHub, with its notes.
    pub(crate) page: String,
    pub(crate) installer: Asset,
    pub(crate) checksum: Option<Asset>,
}

/// Reads a release out of GitHub's `releases/latest` answer. The
/// installer is the `GroveShell-Setup-*.exe` asset; its checksum, when
/// published, is the asset of the same name plus `.sha256`.
pub(crate) fn parse_release(json: &serde_json::Value) -> Result<Release, String> {
    let tag = json["tag_name"].as_str().ok_or("the release has no tag")?;
    let version = Version::parse(tag).ok_or_else(|| format!("{tag} is not a version"))?;
    let assets: Vec<Asset> = json["assets"]
        .as_array()
        .map(|list| {
            list.iter()
                .filter_map(|a| {
                    Some(Asset {
                        name: a["name"].as_str()?.to_string(),
                        url: a["browser_download_url"].as_str()?.to_string(),
                        size: a["size"].as_u64().unwrap_or(0),
                    })
                })
                .collect()
        })
        .unwrap_or_default();
    let installer = assets
        .iter()
        .find(|a| a.name.starts_with("GroveShell-Setup") && a.name.ends_with(".exe"))
        .cloned()
        .ok_or_else(|| format!("release {version} has no installer"))?;
    let checksum = assets.iter().find(|a| a.name == format!("{}.sha256", installer.name)).cloned();
    let page = json["html_url"].as_str().map(str::to_string).unwrap_or_else(|| format!("https://github.com/{REPO}/releases"));
    Ok(Release { version, page, installer, checksum })
}

/// Where updating stands. The About page draws from this.
#[derive(Clone, Debug, PartialEq)]
pub(crate) enum Status {
    /// Not checked since Settings started.
    Idle,
    Checking,
    UpToDate,
    Available(Release),
    Downloading { release: Release, received: u64, total: u64 },
    /// The installer is running; it will stop and restart GroveShell.
    Installing(Release),
    Failed(String),
}

static STATUS: Mutex<Status> = Mutex::new(Status::Idle);
/// The tray window, told about every change (see `WM_UPDATE_CHANGED`).
static NOTIFY: AtomicIsize = AtomicIsize::new(0);

pub(crate) fn status() -> Status {
    STATUS.lock().map(|s| s.clone()).unwrap_or(Status::Idle)
}

fn set_status(next: Status, newly_found: bool) {
    if let Ok(mut s) = STATUS.lock() {
        *s = next;
    }
    let hwnd = NOTIFY.load(AtomicOrdering::Relaxed);
    if hwnd != 0 {
        // SAFETY: posting to the process-lifetime tray window.
        unsafe {
            let _ = PostMessageW(HWND(hwnd as *mut _), WM_UPDATE_CHANGED, WPARAM(newly_found as usize), LPARAM(0));
        }
    }
}

/// Registers the window told about changes. Called once, by the tray.
pub(crate) fn set_notify_window(hwnd: HWND) {
    NOTIFY.store(hwnd.0 as isize, AtomicOrdering::Relaxed);
}

fn busy(status: &Status) -> bool {
    matches!(status, Status::Checking | Status::Downloading { .. } | Status::Installing(_))
}

// ---------------------------------------------------------------------
// The record of past checks
// ---------------------------------------------------------------------

/// `<data_dir>/update-check`: when the last check ran, and the newest
/// version a notification has already been shown for.
fn record_path() -> Option<PathBuf> {
    groveshell_common::paths::data_dir().ok().map(|d| d.join("update-check"))
}

#[derive(Default, Debug, PartialEq)]
struct Record {
    checked: Option<u64>,
    notified: Option<String>,
}

fn parse_record(text: &str) -> Record {
    let mut record = Record::default();
    for line in text.lines() {
        match line.split_once('=') {
            Some(("checked", v)) => record.checked = v.trim().parse().ok(),
            Some(("notified", v)) => record.notified = Some(v.trim().to_string()).filter(|v| !v.is_empty()),
            _ => {}
        }
    }
    record
}

fn read_record() -> Record {
    record_path().and_then(|p| std::fs::read_to_string(p).ok()).map(|t| parse_record(&t)).unwrap_or_default()
}

fn write_record(record: &Record) {
    let Some(path) = record_path() else { return };
    let mut text = String::new();
    if let Some(checked) = record.checked {
        text.push_str(&format!("checked={checked}\n"));
    }
    if let Some(notified) = &record.notified {
        text.push_str(&format!("notified={notified}\n"));
    }
    if let Some(parent) = path.parent() {
        let _ = std::fs::create_dir_all(parent);
    }
    let _ = std::fs::write(path, text);
}

fn now_secs() -> u64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_secs()).unwrap_or(0)
}

/// When the last check ran, if one ever did.
pub(crate) fn last_checked() -> Option<SystemTime> {
    read_record().checked.map(|s| UNIX_EPOCH + Duration::from_secs(s))
}

/// "just now", "5 minutes ago", "yesterday"…
pub(crate) fn ago(then: SystemTime, now: SystemTime) -> String {
    let secs = now.duration_since(then).map(|d| d.as_secs()).unwrap_or(0);
    let plural = |n: u64, unit: &str| format!("{n} {unit}{} ago", if n == 1 { "" } else { "s" });
    match secs {
        0..=59 => "just now".to_string(),
        60..=3599 => plural(secs / 60, "minute"),
        3600..=86_399 => plural(secs / 3600, "hour"),
        86_400..=172_799 => "yesterday".to_string(),
        _ => plural(secs / 86_400, "day"),
    }
}

/// Whether a scheduled check is due: on, not busy, and a day since the
/// last one.
fn due(enabled: bool, last: Option<u64>, now: u64) -> bool {
    enabled && last.is_none_or(|last| now.saturating_sub(last) >= CHECK_EVERY.as_secs())
}

// ---------------------------------------------------------------------
// Checking and installing
// ---------------------------------------------------------------------

/// Looks for a newer release on a worker thread. `asked` is true when the
/// user pressed the button: only an unasked check shows a notification.
pub(crate) fn check(asked: bool) {
    if busy(&status()) {
        return;
    }
    set_status(Status::Checking, false);
    std::thread::spawn(move || {
        // A 404 means no release has been published yet: nothing newer.
        let result = http::get_bytes(LATEST_RELEASE, "application/vnd.github+json").and_then(|body| {
            let Some(body) = body else { return Ok(None) };
            let json: serde_json::Value =
                serde_json::from_slice(&body).map_err(|e| format!("GitHub sent something unreadable: {e}"))?;
            parse_release(&json).map(Some)
        });
        let mut record = read_record();
        match result {
            Ok(Some(release)) if release.version > Version::current() => {
                let version = release.version.to_string();
                let newly = !asked && record.notified.as_deref() != Some(version.as_str());
                record.checked = Some(now_secs());
                if newly {
                    record.notified = Some(version);
                }
                write_record(&record);
                tracing::info!(version = %release.version, "update: a newer release is available");
                set_status(Status::Available(release), newly);
            }
            Ok(latest) => {
                record.checked = Some(now_secs());
                write_record(&record);
                tracing::info!(latest = ?latest.map(|r| r.version.to_string()), "update: up to date");
                set_status(Status::UpToDate, false);
            }
            Err(e) => {
                tracing::warn!(error = %e, "update: the check failed");
                set_status(Status::Failed(e), false);
            }
        }
    });
}

/// The scheduled check: runs [`check`] if it is due.
pub(crate) fn check_if_due() {
    let enabled = super::config_store::current().general.check_for_updates;
    if due(enabled, read_record().checked, now_secs()) && !busy(&status()) {
        check(false);
    }
}

/// Downloads the available release's installer, verifies it, and starts
/// it. The installer takes it from there: it stops GroveShell (Settings
/// included), replaces the files and starts the new version.
pub(crate) fn install() {
    let Status::Available(release) = status() else { return };
    set_status(Status::Downloading { release: release.clone(), received: 0, total: release.installer.size }, false);
    std::thread::spawn(move || match download_and_verify(&release) {
        Ok(path) => match start_installer(&path) {
            Ok(()) => {
                tracing::info!(version = %release.version, "update: installer started");
                set_status(Status::Installing(release), false);
            }
            Err(e) => set_status(Status::Failed(e), false),
        },
        Err(e) => {
            tracing::warn!(error = %e, "update: download failed");
            set_status(Status::Failed(e), false);
        }
    });
}

fn download_and_verify(release: &Release) -> Result<PathBuf, String> {
    let dir = std::env::temp_dir().join("GroveShell-update");
    std::fs::create_dir_all(&dir).map_err(|e| format!("could not create {}: {e}", dir.display()))?;
    let path = dir.join(&release.installer.name);
    let mut last_shown = 0u64;
    http::download(&release.installer.url, &path, |received, total| {
        // A status change repaints the page; once per 256 KB is plenty.
        if received - last_shown >= 256 * 1024 || received == total {
            last_shown = received;
            let total = if total == 0 { release.installer.size } else { total };
            set_status(Status::Downloading { release: release.clone(), received, total }, false);
        }
    })?;

    let Some(checksum) = &release.checksum else {
        let _ = std::fs::remove_file(&path);
        return Err("the release has no checksum to verify the installer against".to_string());
    };
    let sums = http::get_bytes(&checksum.url, "text/plain")?.ok_or("the checksum file is missing")?;
    let expected = String::from_utf8_lossy(&sums)
        .split_whitespace()
        .next()
        .unwrap_or_default()
        .to_lowercase();
    let bytes = std::fs::read(&path).map_err(|e| format!("could not read the download: {e}"))?;
    if http::sha256_hex(&bytes)? != expected {
        let _ = std::fs::remove_file(&path);
        return Err("the download did not match its checksum; try again".to_string());
    }
    Ok(path)
}

/// Starts the installer, unelevated: Inno Setup asks for administrator
/// rights itself, and starting it unelevated is what lets it start the
/// new Settings back as the user afterwards. Outside this process's job,
/// because the installer closes Settings, and the job would take the
/// installer down with it.
fn start_installer(path: &std::path::Path) -> Result<(), String> {
    use std::os::windows::process::CommandExt;
    std::process::Command::new(path)
        .args(["/SILENT", "/SUPPRESSMSGBOXES", "/NORESTART", "/UPDATE=1"])
        .creation_flags(groveshell_common::jobobject::CREATE_BREAKAWAY_FROM_JOB)
        .spawn()
        .map(|_| ())
        .map_err(|e| format!("could not start the installer: {e}"))
}

/// Whether this is the copy installed in Program Files, rather than a
/// development build run from a checkout.
pub(crate) fn is_installed_copy() -> bool {
    let (Some(pf), Ok(exe)) = (std::env::var_os("ProgramFiles"), std::env::current_exe()) else { return false };
    let installed = PathBuf::from(pf).join("GroveShell");
    exe.parent().is_some_and(|dir| dir.to_string_lossy().eq_ignore_ascii_case(&installed.to_string_lossy()))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn v(text: &str) -> Version {
        Version::parse(text).unwrap()
    }

    #[test]
    fn versions_parse_with_or_without_a_v() {
        assert_eq!(v("v1.2.3"), v("1.2.3"));
        assert_eq!(v("1.2.3-beta.1").to_string(), "1.2.3-beta.1");
        for bad in ["1.2", "1.2.3.4", "one.two.three", "1.2.3-", ""] {
            assert!(Version::parse(bad).is_none(), "{bad:?} parsed");
        }
    }

    #[test]
    fn versions_order_numerically_not_alphabetically() {
        assert!(v("1.10.0") > v("1.9.0"));
        assert!(v("2.0.0") > v("1.99.99"));
        assert!(v("1.0.1") > v("1.0.0"));
    }

    #[test]
    fn a_pre_release_comes_before_its_release() {
        assert!(v("1.1.0-beta.1") < v("1.1.0"));
        assert!(v("1.1.0-beta.1") > v("1.0.0"));
        assert!(v("1.1.0-beta.2") > v("1.1.0-beta.1"));
    }

    #[test]
    fn this_build_has_a_valid_version() {
        let _ = Version::current();
    }

    fn release_json() -> serde_json::Value {
        serde_json::json!({
            "tag_name": "v1.2.0",
            "html_url": "https://github.com/arjolpanci/GroveShell/releases/tag/v1.2.0",
            "assets": [
                { "name": "GroveShell-Setup-1.2.0.exe.sha256", "browser_download_url": "https://x/sum", "size": 90 },
                { "name": "GroveShell-Setup-1.2.0.exe", "browser_download_url": "https://x/setup", "size": 12000000 },
            ]
        })
    }

    #[test]
    fn a_release_yields_its_installer_and_checksum() {
        let r = parse_release(&release_json()).unwrap();
        assert_eq!(r.version, v("1.2.0"));
        assert_eq!(r.installer.url, "https://x/setup");
        assert_eq!(r.installer.size, 12_000_000);
        assert_eq!(r.checksum.unwrap().url, "https://x/sum");
    }

    #[test]
    fn a_release_without_an_installer_is_an_error() {
        let mut json = release_json();
        json["assets"] = serde_json::json!([]);
        assert!(parse_release(&json).is_err());
    }

    #[test]
    fn the_record_round_trips() {
        let r = parse_record("checked=1700000000\nnotified=1.2.0\n");
        assert_eq!(r, Record { checked: Some(1_700_000_000), notified: Some("1.2.0".into()) });
        assert_eq!(parse_record("garbage"), Record::default());
    }

    #[test]
    fn a_check_is_due_once_a_day_and_only_when_on() {
        let day = CHECK_EVERY.as_secs();
        assert!(due(true, None, 1000), "never checked");
        assert!(!due(true, Some(1000), 1000 + day - 1));
        assert!(due(true, Some(1000), 1000 + day));
        assert!(!due(false, None, 1000), "switched off");
    }

    #[test]
    fn ago_reads_naturally() {
        let t = UNIX_EPOCH + Duration::from_secs(1_000_000);
        let at = |s: u64| t + Duration::from_secs(s);
        assert_eq!(ago(t, at(10)), "just now");
        assert_eq!(ago(t, at(60)), "1 minute ago");
        assert_eq!(ago(t, at(3 * 3600)), "3 hours ago");
        assert_eq!(ago(t, at(90_000)), "yesterday");
        assert_eq!(ago(t, at(5 * 86_400)), "5 days ago");
    }
}
