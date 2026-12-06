//! About: which GroveShell this is, whether a newer one is out, and where
//! the project lives.
//!
//! The update rows are a picture of `update::status()`; the work itself
//! (checking, downloading, starting the installer) happens in `update`,
//! which asks for a repaint whenever its status changes.

use std::time::SystemTime;

use groveshell_ui_kit::glyph;
use groveshell_ui_kit::rows::{Card, Control, Hero, HeroImage, Row, Severity};

use super::Page;
use crate::imp::update::{self, Status, Version};

const ROW_UPDATE: u32 = 1;
const ROW_RELEASE_NOTES: u32 = 2;
const ROW_AUTO_CHECK: u32 = 3;
const ROW_REPOSITORY: u32 = 10;
const ROW_ISSUE: u32 = 11;
const ROW_LICENSE: u32 = 12;
const ROW_LOGS: u32 = 13;

/// The logo, rendered by `build.rs` from `media/logo.png`.
const LOGO_SIZE: u32 = 128;
static LOGO: &[u8] = include_bytes!(concat!(env!("OUT_DIR"), "/logo-about.bgra"));

pub(crate) struct AboutPage;

impl AboutPage {
    pub(crate) fn new() -> Self {
        Self
    }
}

/// "12.4 MB".
fn megabytes(bytes: u64) -> String {
    format!("{:.1} MB", bytes as f64 / (1024.0 * 1024.0))
}

/// The update row for `status`: what it says, and the button it offers.
fn update_row(status: &Status, last_checked: Option<SystemTime>, now: SystemTime) -> Row {
    let current = Version::current();
    let checked = last_checked.map(|t| format!("Last checked {}", update::ago(t, now)));
    let row = Row::new(ROW_UPDATE, "").with_glyph(glyph::SYNC);
    match status {
        Status::Idle | Status::UpToDate => Row {
            title: "You're up to date".into(),
            description: Some(checked.unwrap_or_else(|| "Not checked yet".into())),
            control: Control::Action { label: "Check now" },
            ..row
        },
        Status::Checking => Row {
            title: "Checking for updates…".into(),
            description: Some(format!("Looking for releases newer than {current}")),
            control: Control::None,
            ..row
        },
        Status::Available(release) => Row {
            title: format!("GroveShell {} is available", release.version),
            description: Some(format!(
                "You have {current}. Installing asks for administrator rights and restarts GroveShell"
            )),
            glyph: Some(glyph::DOWNLOAD),
            control: Control::Action { label: "Install" },
            ..row
        },
        Status::Downloading { release, received, total } => Row {
            title: format!("Downloading GroveShell {}…", release.version),
            description: Some(if *total > 0 {
                format!("{} of {}", megabytes(*received), megabytes(*total))
            } else {
                megabytes(*received)
            }),
            glyph: Some(glyph::DOWNLOAD),
            control: Control::None,
            ..row
        },
        Status::Installing(release) => Row {
            title: format!("Installing GroveShell {}", release.version),
            description: Some("Approve the installer's prompt; GroveShell restarts when it's done".into()),
            glyph: Some(glyph::DOWNLOAD),
            control: Control::Status { severity: Severity::Ok },
            ..row
        },
        Status::Failed(reason) => Row {
            title: "Couldn't update".into(),
            description: Some(reason.clone()),
            glyph: Some(glyph::WARNING),
            control: Control::Action { label: "Try again" },
            ..row
        },
    }
}

/// Opens a URL or folder with whatever Windows associates with it.
fn open(target: &str) {
    use windows::core::{w, HSTRING};
    use windows::Win32::UI::Shell::ShellExecuteW;
    use windows::Win32::UI::WindowsAndMessaging::SW_SHOWNORMAL;
    // SAFETY: plain shell call with live strings.
    unsafe {
        ShellExecuteW(None, w!("open"), &HSTRING::from(target), None, None, SW_SHOWNORMAL);
    }
}

impl Page for AboutPage {
    fn cards(&self) -> Vec<Card> {
        let status = update::status();
        let build = if update::is_installed_copy() { "" } else { " · development build" };
        let hero = Hero {
            image: Some(HeroImage { pixels: LOGO, width: LOGO_SIZE, height: LOGO_SIZE }),
            title: "GroveShell".into(),
            subtitle: format!("Version {}{build}", Version::current()),
            detail: Some("A GNOME-style desktop shell for Windows 11 · © 2026 Arjol Panci".into()),
        };

        let mut updates = vec![update_row(&status, update::last_checked(), SystemTime::now())];
        if let Status::Available(release) | Status::Downloading { release, .. } | Status::Installing(release) = &status {
            updates.push(
                Row::new(ROW_RELEASE_NOTES, format!("What's new in {}", release.version))
                    .with_description("Release notes on GitHub")
                    .with_glyph(glyph::DOCUMENT)
                    .with_control(Control::Link),
            );
        }
        updates.push(
            Row::new(ROW_AUTO_CHECK, "Check for updates automatically")
                .with_description("Look for a new version about once a day. Installing always waits for you")
                .with_glyph(glyph::SYNC)
                .with_control(Control::Toggle { on: crate::imp::config_store::current().general.check_for_updates }),
        );

        let links = vec![
            Row::new(ROW_REPOSITORY, "GroveShell on GitHub")
                .with_description(format!("github.com/{}", update::REPO))
                .with_glyph(glyph::CODE)
                .with_control(Control::Link),
            Row::new(ROW_ISSUE, "Report a problem")
                .with_description("Open an issue; the logs folder below helps")
                .with_glyph(glyph::BUG)
                .with_control(Control::Link),
            Row::new(ROW_LOGS, "Open the logs folder")
                .with_description(
                    groveshell_common::paths::log_dir().map(|d| d.display().to_string()).unwrap_or_default(),
                )
                .with_glyph(glyph::FOLDER)
                .with_control(Control::Link),
            Row::new(ROW_LICENSE, "License")
                .with_description("MIT or Apache-2.0, at your option")
                .with_glyph(glyph::DOCUMENT)
                .with_control(Control::Link),
        ];

        vec![
            Card::with_hero(hero, Vec::new()),
            Card::with_caption("Updates", updates),
            Card::with_caption("Project", links),
        ]
    }

    fn on_activate(&mut self, id: u32) {
        match id {
            ROW_UPDATE => match update::status() {
                Status::Available(_) => update::install(),
                Status::Idle | Status::UpToDate | Status::Failed(_) => update::check(true),
                _ => {}
            },
            ROW_RELEASE_NOTES => {
                if let Status::Available(r) | Status::Downloading { release: r, .. } | Status::Installing(r) =
                    update::status()
                {
                    open(&r.page);
                }
            }
            ROW_AUTO_CHECK => crate::imp::config_store::update(|c| {
                c.general.check_for_updates = !c.general.check_for_updates;
            }),
            ROW_REPOSITORY => open(&format!("https://github.com/{}", update::REPO)),
            ROW_ISSUE => open(&format!("https://github.com/{}/issues/new", update::REPO)),
            ROW_LICENSE => open(&format!("https://github.com/{}/blob/main/LICENSE-MIT", update::REPO)),
            ROW_LOGS => {
                if let Ok(dir) = groveshell_common::paths::log_dir() {
                    open(&dir.display().to_string());
                }
            }
            _ => {}
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    fn release(version: &str) -> update::Release {
        update::Release {
            version: Version::parse(version).unwrap(),
            page: "https://example.com".into(),
            installer: update::Asset { name: "GroveShell-Setup.exe".into(), url: "https://x".into(), size: 10 },
            checksum: None,
        }
    }

    #[test]
    fn the_logo_is_the_size_it_claims() {
        assert_eq!(LOGO.len(), (LOGO_SIZE * LOGO_SIZE * 4) as usize);
    }

    #[test]
    fn each_status_offers_the_button_that_moves_it_on() {
        let now = SystemTime::now();
        let label = |s: &Status| match update_row(s, None, now).control {
            Control::Action { label } => Some(label),
            _ => None,
        };
        assert_eq!(label(&Status::UpToDate), Some("Check now"));
        assert_eq!(label(&Status::Available(release("9.0.0"))), Some("Install"));
        assert_eq!(label(&Status::Failed("offline".into())), Some("Try again"));
        assert_eq!(label(&Status::Checking), None, "no second check while one runs");
        assert_eq!(label(&Status::Downloading { release: release("9.0.0"), received: 1, total: 2 }), None);
    }

    #[test]
    fn up_to_date_says_when_it_last_looked() {
        let now = SystemTime::now();
        let row = update_row(&Status::UpToDate, Some(now - Duration::from_secs(7200)), now);
        assert_eq!(row.description.as_deref(), Some("Last checked 2 hours ago"));
    }

    /// Writes `target/settings-about-<status>-<dpi>.bmp` for a look at the
    /// page without opening Settings. GDI has no alpha, so the logo's
    /// transparent corners come out black here; the window draws it
    /// through Direct2D.
    #[test]
    #[ignore = "writes preview images"]
    fn render_about_previews() {
        use groveshell_ui_kit::rows::{layout::layout_page, paint::paint_page};
        use windows::Win32::Foundation::RECT;
        use windows::Win32::Graphics::Gdi::*;
        let statuses = [
            ("current", Status::UpToDate),
            ("available", Status::Available(release("1.1.0"))),
            ("downloading", Status::Downloading { release: release("1.1.0"), received: 5 << 20, total: 12 << 20 }),
        ];
        for (name, status) in statuses {
            for dpi in [96u32, 144] {
                let (width, height) = ((780 * dpi / 96) as i32, (720 * dpi / 96) as i32);
                let mut cards = AboutPage::new().cards();
                cards[1].rows[0] = update_row(&status, Some(SystemTime::now() - Duration::from_secs(600)), SystemTime::now());
                let viewport = RECT { left: 0, top: 0, right: width, bottom: height };
                let layout = layout_page(&cards, viewport, dpi);
                // SAFETY: a memory DC and DIB owned by this test, freed below.
                unsafe {
                    let info = BITMAPINFO {
                        bmiHeader: BITMAPINFOHEADER {
                            biSize: 40,
                            biWidth: width,
                            biHeight: -height,
                            biPlanes: 1,
                            biBitCount: 32,
                            biCompression: BI_RGB.0,
                            ..Default::default()
                        },
                        ..Default::default()
                    };
                    let dc = CreateCompatibleDC(None);
                    let mut bits = std::ptr::null_mut();
                    let bitmap = CreateDIBSection(dc, &info, DIB_RGB_COLORS, &mut bits, None, 0).unwrap();
                    let old = SelectObject(dc, bitmap);
                    let mut canvas = groveshell_ui_kit::canvas::GdiCanvas::new(dc, dpi);
                    use groveshell_ui_kit::canvas::Canvas;
                    canvas.fill_rect(viewport, windows::Win32::Foundation::COLORREF(groveshell_ui_kit::design::color::surface_base()));
                    // The "available" preview shows the Install button and
                    // the auto-check switch under the pointer.
                    let lit = |id: u32| if name == "available" && (id == ROW_UPDATE || id == ROW_AUTO_CHECK) { 1.0 } else { 0.0 };
                    paint_page(&mut canvas, &cards, &layout, viewport, None, &lit, 0, dpi);
                    let _ = GdiFlush();
                    let size = (width * height * 4) as usize;
                    let mut bytes = Vec::new();
                    bytes.extend_from_slice(b"BM");
                    bytes.extend_from_slice(&((54 + size) as u32).to_le_bytes());
                    bytes.extend_from_slice(&[0; 4]);
                    bytes.extend_from_slice(&54u32.to_le_bytes());
                    bytes.extend_from_slice(std::slice::from_raw_parts(&info.bmiHeader as *const _ as *const u8, 40));
                    bytes.extend_from_slice(std::slice::from_raw_parts(bits as *const u8, size));
                    let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join(format!("../../target/settings-about-{name}-{dpi}.bmp"));
                    std::fs::write(path, bytes).unwrap();
                    SelectObject(dc, old);
                    let _ = DeleteObject(bitmap);
                    let _ = DeleteDC(dc);
                }
            }
        }
    }

    #[test]
    fn download_progress_reads_in_megabytes() {
        let row = update_row(
            &Status::Downloading { release: release("9.0.0"), received: 5 * 1024 * 1024, total: 12 * 1024 * 1024 },
            None,
            SystemTime::now(),
        );
        assert_eq!(row.description.as_deref(), Some("5.0 MB of 12.0 MB"));
    }
}
