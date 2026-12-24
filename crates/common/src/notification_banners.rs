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

    fn give_back(&self, prior: Option<u32>) -> bool {
        match self.read(BANNER) {
            Ok(Some(0)) => self.set(prior),
            Ok(_) => true, // Respect a newer choice in Windows Settings.
            Err(_) => false,
        }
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

// Do not let a second UI process or simultaneous recovery overwrite the
// original record. The OS releases this lock even on hard termination.
fn lock(path: &Path) -> Option<fs::File> {
    let file = fs::File::options()
        .create(true)
        .truncate(false)
        .read(true)
        .write(true)
        .open(path.with_extension("lock"))
        .ok()?;
    file.try_lock().ok()?;
    Some(file)
}

pub fn restore() -> bool {
    let Some(path) = path() else { return false };
    if matches!(path.try_exists(), Ok(false)) {
        return true;
    }
    let Some(_guard) = lock(&path) else {
        return false;
    };
    restore_locked(&path)
}

fn restore_locked(path: &Path) -> bool {
    let ok = restore_from(path, |id, prior| match Key::open(id) {
        Ok(None) => true, // Uninstalled. Never recreate the sender.
        Ok(Some(key)) => key.give_back(prior),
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
    _guard: fs::File,
}

impl Session {
    pub fn begin() -> Option<Self> {
        let path = path()?;
        let guard = lock(&path)?;
        if !restore_locked(&path) {
            return None;
        }
        Some(Self {
            path,
            _guard: guard,
            journal: Journal::new(),
        })
    }

    pub fn claim(&mut self, id: &str) -> bool {
        let Ok(Some(key)) = Key::open(id) else {
            return false;
        };
        Self::claim_key(&self.path, &mut self.journal, id, &key)
    }

    fn claim_key(path: &Path, journal: &mut Journal, id: &str, key: &Key) -> bool {
        if !key.eligible() || journal.contains_key(id) {
            return false;
        }
        let Ok(prior @ (None | Some(1))) = key.read(BANNER) else {
            return false;
        };
        journal.insert(id.to_owned(), prior);
        if save(path, journal).is_err() {
            journal.remove(id);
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
            restore_locked(&self.path);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn concurrent_recovery_cannot_take_a_live_session() {
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join("sender.json");
        let guard = lock(&p).unwrap();
        assert!(lock(&p).is_none());
        drop(guard);
        assert!(lock(&p).is_some());
    }

    #[test]
    #[ignore = "creates and removes a private volatile test key under HKCU Software"]
    fn volatile_registry_roundtrip() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("test.json");
        let name = HSTRING::from(format!(
            r"Software\GroveShellBannerTest-{}",
            std::process::id()
        ));
        let mut handle = HKEY::default();
        let mut disposition = REG_CREATE_KEY_DISPOSITION::default();
        // SAFETY: local buffers and a unique volatile test key. No Windows sender is used.
        unsafe {
            RegCreateKeyExW(
                HKEY_CURRENT_USER,
                &name,
                0,
                None,
                REG_OPTION_VOLATILE,
                KEY_READ | KEY_WRITE,
                None,
                &mut handle,
                Some(&mut disposition),
            )
            .ok()
            .unwrap();
        }
        let key = Key(handle);
        assert_eq!(disposition, REG_CREATED_NEW_KEY);
        let mut journal = Journal::new();
        for prior in [None, Some(1), Some(0)] {
            if prior.is_some() {
                assert!(key.set(prior));
            }
            assert_eq!(
                Session::claim_key(&path, &mut journal, "test", &key),
                prior != Some(0)
            );
            assert_eq!(key.read(BANNER), Ok(Some(0)));
            assert!(restore_from(&path, |_, value| key.give_back(value)));
            assert_eq!(key.read(BANNER), Ok(prior));
            journal.clear();
        }
        // A failed journal write must leave the sender untouched.
        assert!(key.set(Some(1)));
        assert!(!Session::claim_key(
            &dir.path().join("missing/record.json"),
            &mut journal,
            "test",
            &key
        ));
        assert_eq!(key.read(BANNER), Ok(Some(1)));
        assert!(journal.is_empty());
        // A later explicit choice wins over our "absent" backup.
        assert!(key.set(None));
        assert!(Session::claim_key(&path, &mut journal, "test", &key));
        assert!(key.set(Some(1)));
        assert!(restore_from(&path, |_, value| key.give_back(value)));
        assert_eq!(key.read(BANNER), Ok(Some(1)));
        drop(key);
        // SAFETY: delete only the test-owned key created above.
        unsafe {
            RegDeleteKeyW(HKEY_CURRENT_USER, &name).ok().unwrap();
        }
    }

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
