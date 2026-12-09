//! Windows' minimize animation, turned off while the shell draws its own.
//!
//! The dock's genie needs Windows to stop playing its own minimize
//! animation, and the only switch for that is the system-wide one behind
//! "Animate windows when minimizing and maximizing". It is the user's
//! setting, so it is handled like the touchpad swipes
//! (`touchpad_gestures`): what it was is written down *before* it is
//! changed, a record on disk always wins over the live value, and the
//! shell, the recovery tool and `groveshell-cli` can all put it back,
//! including after a crash.

use std::path::{Path, PathBuf};

/// `<data_dir>/minimize-animation`.
pub fn path() -> crate::Result<PathBuf> {
    Ok(crate::paths::data_dir()?.join("minimize-animation"))
}

/// The setting as it was before the shell changed it, or `None` for no
/// record (or one that is not a whole record).
pub fn read(path: &Path) -> Option<bool> {
    match std::fs::read_to_string(path).ok()?.trim() {
        "on" => Some(true),
        "off" => Some(false),
        _ => None,
    }
}

/// Returns whether the record reached the disk. The caller must not
/// change the setting if it did not.
pub fn write(path: &Path, original: bool) -> bool {
    if let Some(parent) = path.parent() {
        let _ = std::fs::create_dir_all(parent);
    }
    match std::fs::write(path, if original { "on\n" } else { "off\n" }) {
        Ok(()) => true,
        Err(e) => {
            tracing::warn!(error = ?e, "could not record the minimize animation setting; leaving it alone");
            false
        }
    }
}

pub fn clear(path: &Path) {
    let _ = std::fs::remove_file(path);
}

/// Whether the setting has to be written to become `wanted`. Writing it
/// broadcasts a settings change to every window, so it is skipped when
/// it already is; an unreadable setting is written to be sure.
pub fn needs_change(current: Option<bool>, wanted: bool) -> bool {
    current != Some(wanted)
}

/// Whether a record is on disk: the shell has the animation off, or had
/// it off and never put it back.
pub fn is_recorded() -> bool {
    path().ok().as_deref().and_then(read).is_some()
}

#[cfg(windows)]
mod system {
    use windows::Win32::UI::WindowsAndMessaging::{
        SystemParametersInfoW, ANIMATIONINFO, SPIF_SENDCHANGE, SPIF_UPDATEINIFILE, SPI_GETANIMATION, SPI_SETANIMATION,
    };

    /// Whether Windows animates windows as they minimize.
    pub fn current() -> Option<bool> {
        let mut info = ANIMATIONINFO { cbSize: std::mem::size_of::<ANIMATIONINFO>() as u32, iMinAnimate: 0 };
        // SAFETY: `info` is a live local of the size it declares.
        unsafe {
            SystemParametersInfoW(SPI_GETANIMATION, info.cbSize, Some(&mut info as *mut ANIMATIONINFO as *mut _), Default::default())
                .ok()?;
        }
        Some(info.iMinAnimate != 0)
    }

    /// Turns Windows' minimize animation on or off, for this session and
    /// for later ones (it is a saved user setting).
    pub fn set(on: bool) -> bool {
        let mut info = ANIMATIONINFO { cbSize: std::mem::size_of::<ANIMATIONINFO>() as u32, iMinAnimate: on as i32 };
        // SAFETY: as above.
        unsafe {
            SystemParametersInfoW(
                SPI_SETANIMATION,
                info.cbSize,
                Some(&mut info as *mut ANIMATIONINFO as *mut _),
                SPIF_UPDATEINIFILE | SPIF_SENDCHANGE,
            )
            .is_ok()
        }
    }

    /// Turns the animation off for the shell, writing down first what it
    /// was. An existing record is kept: it holds the user's own setting
    /// from before a session that never put it back. Whether it is off.
    pub fn suppress() -> bool {
        let Ok(path) = super::path() else { return false };
        if super::read(&path).is_none() {
            let Some(now) = current() else { return false };
            if !super::write(&path, now) {
                return false;
            }
        }
        // Run on every config reload: only touch the setting if needed.
        !super::needs_change(current(), false) || set(false)
    }

    /// Puts the setting back as recorded and forgets the record. `None`
    /// when there was nothing to put back.
    pub fn restore() -> Option<bool> {
        let path = super::path().ok()?;
        let original = super::read(&path)?;
        if set(original) {
            super::clear(&path);
        }
        Some(original)
    }
}

#[cfg(windows)]
pub use system::{current, restore, set, suppress};

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn record_round_trips_original_value() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("minimize-animation");
        for original in [true, false] {
            assert!(write(&path, original));
            assert_eq!(read(&path), Some(original));
        }
        clear(&path);
        assert_eq!(read(&path), None);
    }

    #[test]
    fn missing_or_garbled_record_reads_none() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("minimize-animation");
        assert_eq!(read(&path), None);
        std::fs::write(&path, "maybe").unwrap();
        assert_eq!(read(&path), None);
    }

    #[test]
    fn the_setting_is_only_written_when_it_differs() {
        assert!(!needs_change(Some(false), false), "already off: no system-wide broadcast");
        assert!(needs_change(Some(true), false));
        assert!(needs_change(None, false), "unknown: write it to be sure");
    }
}
