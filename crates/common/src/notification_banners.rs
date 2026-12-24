//! Borrow only ShowBanner on existing sender keys. The recovery journal
//! contains sender IDs and previous values, never notification content.
use std::{
    collections::BTreeMap,
    fs,
    io::Write,
    path::{Path, PathBuf},
};
use windows::core::{w, HSTRING, PCWSTR};
use windows::Win32::Foundation::{ERROR_FILE_NOT_FOUND, ERROR_SUCCESS};
use windows::Win32::System::Registry::*;

const ROOT: &str = r"Software\Microsoft\Windows\CurrentVersion\Notifications\Settings";
const BANNER: PCWSTR = w!("ShowBanner");
type Journal = BTreeMap<String, Option<u32>>;

fn path() -> Option<PathBuf> {
    Some(
        crate::paths::data_dir()
            .ok()?
            .join("notification-banners.json"),
    )
}

pub fn is_recorded() -> bool {
    path().is_some_and(|p| p.exists())
}

fn valid(id: &str) -> bool {
    !id.is_empty() && !id.contains(['\\', '/', '\0']) && id.encode_utf16().count() <= 255
}

struct Key(HKEY);

impl Drop for Key {
    fn drop(&mut self) {
        // SAFETY: exactly one owner for each successfully opened key.
        unsafe {
            let _ = RegCloseKey(self.0);
        }
    }
}

impl Key {
    fn open(id: &str) -> Result<Option<Self>, ()> {
        if !valid(id) {
            return Err(());
        }
        let name = HSTRING::from(format!(r"{ROOT}\{id}"));
        let mut key = HKEY::default();
        // SAFETY: name and output live through the call. Never create sender keys.
        match unsafe {
            RegOpenKeyExW(
                HKEY_CURRENT_USER,
                &name,
                0,
                KEY_QUERY_VALUE | KEY_SET_VALUE,
                &mut key,
            )
        } {
            ERROR_SUCCESS => Ok(Some(Self(key))),
            ERROR_FILE_NOT_FOUND => Ok(None),
            _ => Err(()),
        }
    }

    fn read(&self, name: PCWSTR) -> Result<Option<u32>, ()> {
        let mut value = 0u32;
        let mut size = 4;
        // SAFETY: name is a static string. The DWORD buffer is four bytes.
        let result = unsafe {
            RegGetValueW(
                self.0,
                None,
                name,
                RRF_RT_REG_DWORD,
                None,
                Some((&mut value as *mut u32).cast()),
                Some(&mut size),
            )
        };
        match result {
            ERROR_SUCCESS if size == 4 => Ok(Some(value)),
            ERROR_FILE_NOT_FOUND => Ok(None),
            _ => Err(()),
        }
    }

    fn set(&self, value: Option<u32>) -> bool {
        // SAFETY: the key stays open and the byte slice lives through the write.
        let result = unsafe {
            match value {
                Some(n) => RegSetValueExW(self.0, BANNER, 0, REG_DWORD, Some(&n.to_le_bytes())),
                None => RegDeleteValueW(self.0, BANNER),
            }
        };
        result == ERROR_SUCCESS && self.read(BANNER) == Ok(value)
    }

    fn eligible(&self) -> bool {
        [w!("Enabled"), w!("ShowInActionCenter")]
            .into_iter()
            .all(|name| matches!(self.read(name), Ok(None | Some(1))))
    }
}

fn save(path: &Path, journal: &Journal) -> std::io::Result<()> {
    let tmp = path.with_extension("tmp");
    let mut file = fs::File::create(&tmp)?;
    file.write_all(&serde_json::to_vec(journal)?)?;
    file.sync_all()?;
    drop(file);
    fs::rename(tmp, path)
}

fn restore_from(path: &Path, mut apply: impl FnMut(&str, Option<u32>) -> bool) -> bool {
    let bytes = match fs::read(path) {
        Ok(b) => b,
        Err(e) => return e.kind() == std::io::ErrorKind::NotFound,
    };
    let Ok(mut journal) = serde_json::from_slice::<Journal>(&bytes) else {
        return false;
    };
    if journal
        .iter()
        .any(|(id, v)| !valid(id) || !matches!(v, None | Some(1)))
    {
        return false;
    }
    journal.retain(|id, prior| !apply(id, *prior));
    if journal.is_empty() {
        fs::remove_file(path).is_ok()
    } else {
        let _ = save(path, &journal);
        false
    }
}

pub fn restore() -> bool {
    let Some(path) = path() else { return false };
    let ok = restore_from(&path, |id, prior| match Key::open(id) {
        Ok(None) => true, // Uninstalled. Never recreate the sender.
        Ok(Some(key)) => match key.read(BANNER) {
            Ok(Some(0)) => key.set(prior),
            Ok(_) => true, // Respect a newer choice in Windows Settings.
            Err(_) => false,
        },
        Err(_) => false,
    });
    if !ok {
        tracing::warn!("notification banner recovery incomplete, retaining record");
    }
    ok
}

/// Held only by the notification worker, after a successful listener read.
pub struct Session {
    path: PathBuf,
    journal: Journal,
}

impl Session {
    pub fn begin() -> Option<Self> {
        if !restore() {
            return None;
        }
        Some(Self {
            path: path()?,
            journal: Journal::new(),
        })
    }

    pub fn claim(&mut self, id: &str) -> bool {
        let Ok(Some(key)) = Key::open(id) else {
            return false;
        };
        if !key.eligible() || self.journal.contains_key(id) {
            return false;
        }
        let Ok(prior @ (None | Some(1))) = key.read(BANNER) else {
            return false;
        };
        self.journal.insert(id.to_owned(), prior);
        if save(&self.path, &self.journal).is_err() {
            self.journal.remove(id);
            return false;
        }
        key.read(BANNER) == Ok(prior) && key.set(Some(0))
    }

    pub fn owns(&self, id: &str) -> bool {
        self.journal.contains_key(id)
            && self.path.is_file()
            && matches!(Key::open(id), Ok(Some(key)) if key.eligible() && key.read(BANNER) == Ok(Some(0)))
    }
}

impl Drop for Session {
    fn drop(&mut self) {
        if !self.journal.is_empty() {
            restore();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn interrupted_handoff_restores_absence_and_explicit_on_and_retries_only_failures() {
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join("journal.json");
        let mut saved = Journal::from([("one".into(), None)]);
        save(&p, &saved).unwrap();
        saved.insert("two".into(), Some(1));
        save(&p, &saved).unwrap();
        let mut restored = Journal::new();
        assert!(!restore_from(&p, |id, v| {
            restored.insert(id.into(), v);
            id == "one"
        }));
        assert_eq!(restored, saved);
        assert!(restore_from(&p, |id, v| {
            assert_eq!((id, v), ("two", Some(1)));
            true
        }));
        assert!(!p.exists());
        assert!(restore_from(&p, |_, _| unreachable!()));
    }

    #[test]
    fn unsafe_or_damaged_records_never_touch_settings() {
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join("journal.json");
        for bad in [r#"{"a\\b":1}"#, r#"{"sender":0}"#, "{"] {
            fs::write(&p, bad).unwrap();
            assert!(!restore_from(&p, |_, _| unreachable!()));
            assert!(p.exists());
        }
    }
}
