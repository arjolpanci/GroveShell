//! Indexing drives the service can't read (exFAT/FAT32/ReFS sticks and
//! disks): crawl once, then watch for changes.
//!
//! These drives have no change journal, so there is nothing to catch up
//! from: they are crawled afresh each time they appear, then kept current
//! with `ReadDirectoryChangesW`. Entries get numbers of our own, kept in a
//! path → number map, standing in for the record numbers NTFS provides.

use std::collections::HashMap;
use std::os::windows::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

#[cfg(test)]
use groveshell_search_core::index::search;
use groveshell_search_core::index::{Entry, VolumeIndex, FILE_ATTRIBUTE_DIRECTORY};
use groveshell_search_core::protocol::VolumeStatus;
use groveshell_search_core::snapshot::VolumeState;
use windows::core::PCWSTR;
use windows::Win32::Foundation::{CloseHandle, HANDLE};
use windows::Win32::Storage::FileSystem::{
    CreateFileW, GetDriveTypeW, GetLogicalDrives, GetVolumeInformationW, ReadDirectoryChangesW,
    FILE_FLAG_BACKUP_SEMANTICS, FILE_LIST_DIRECTORY, FILE_NOTIFY_CHANGE_ATTRIBUTES, FILE_NOTIFY_CHANGE_DIR_NAME,
    FILE_NOTIFY_CHANGE_FILE_NAME, FILE_SHARE_DELETE, FILE_SHARE_READ, FILE_SHARE_WRITE, OPEN_EXISTING,
};

use crate::sync::{Shared, Volume};

/// The root's own number; entries count up from `FIRST_ID`, clear of the
/// numbers the index treats as NTFS metafiles.
const ROOT_ID: u64 = 1;
const FIRST_ID: u64 = 1_000;
const POLL: Duration = Duration::from_secs(5);
const DRIVE_REMOVABLE: u32 = 2;
const DRIVE_FIXED: u32 = 3;

/// A crawled volume's path → number map.
pub struct FallbackVolume {
    root: PathBuf,
    ids: HashMap<PathBuf, u64>,
    next: u64,
}

/// A change `ReadDirectoryChangesW` reported, with full paths.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum FsChange {
    Added(PathBuf),
    Removed(PathBuf),
    Renamed { from: PathBuf, to: PathBuf },
    Modified(PathBuf),
}

impl FallbackVolume {
    pub fn new(root: PathBuf) -> Self {
        Self { root, ids: HashMap::new(), next: FIRST_ID }
    }

    pub fn new_index(&self) -> VolumeIndex {
        VolumeIndex::new(ROOT_ID, self.root.to_string_lossy().into_owned())
    }

    fn id_of(&self, path: &Path) -> Option<u64> {
        if path == self.root {
            return Some(ROOT_ID);
        }
        self.ids.get(path).copied()
    }

    fn id_for(&mut self, path: &Path) -> u64 {
        if let Some(id) = self.id_of(path) {
            return id;
        }
        let id = self.next;
        self.next += 1;
        self.ids.insert(path.to_path_buf(), id);
        id
    }

    /// Paths at or below `path`.
    fn subtree(&self, path: &Path) -> Vec<PathBuf> {
        self.ids.keys().filter(|p| p.starts_with(path)).cloned().collect()
    }
}

/// Adds `path` (which must exist) to the index, and if it is a folder,
/// everything under it. Folders the walk can't read are skipped.
fn add_path(fv: &mut FallbackVolume, index: &mut VolumeIndex, path: &Path) {
    let Ok(meta) = std::fs::symlink_metadata(path) else { return };
    if meta.file_type().is_symlink() {
        return;
    }
    let Some(parent) = path.parent() else { return };
    // A change can name a path whose parent was never seen (it appeared in
    // the same burst); add the parents first.
    if fv.id_of(parent).is_none() && parent.starts_with(&fv.root) && parent != fv.root {
        add_path(fv, index, parent);
    }
    let Some(parent_id) = fv.id_of(parent) else { return };
    let id = fv.id_for(path);
    let name = path.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
    index.upsert(Entry { frn: id, parent: parent_id, name, attributes: meta.file_attributes() });
    if meta.is_dir() {
        let mut stack = vec![path.to_path_buf()];
        while let Some(dir) = stack.pop() {
            let Ok(entries) = std::fs::read_dir(&dir) else { continue };
            let Some(dir_id) = fv.id_of(&dir) else { continue };
            for entry in entries.flatten() {
                let Ok(meta) = entry.metadata() else { continue };
                if meta.file_type().is_symlink() {
                    continue;
                }
                let child = entry.path();
                let id = fv.id_for(&child);
                index.upsert(Entry {
                    frn: id,
                    parent: dir_id,
                    name: entry.file_name().to_string_lossy().into_owned(),
                    attributes: meta.file_attributes(),
                });
                if meta.file_attributes() & FILE_ATTRIBUTE_DIRECTORY != 0 {
                    stack.push(child);
                }
            }
        }
    }
}

/// Indexes everything under the volume's root.
pub fn crawl(fv: &mut FallbackVolume, index: &mut VolumeIndex) {
    let root = fv.root.clone();
    let Ok(entries) = std::fs::read_dir(&root) else { return };
    for entry in entries.flatten() {
        add_path(fv, index, &entry.path());
    }
}

fn remove_path(fv: &mut FallbackVolume, index: &mut VolumeIndex, path: &Path) {
    for p in fv.subtree(path) {
        if let Some(id) = fv.ids.remove(&p) {
            index.remove(id);
        }
    }
}

/// Applies one reported change to the index.
pub fn apply_change(fv: &mut FallbackVolume, index: &mut VolumeIndex, change: FsChange) {
    match change {
        FsChange::Added(path) | FsChange::Modified(path) => add_path(fv, index, &path),
        FsChange::Removed(path) => remove_path(fv, index, &path),
        FsChange::Renamed { from, to } => {
            // The folder keeps its number, so everything under it follows
            // in the index without being touched; only the path map is
            // re-keyed.
            for old in fv.subtree(&from) {
                if let Some(id) = fv.ids.remove(&old) {
                    let rest = old.strip_prefix(&from).map(Path::to_path_buf).unwrap_or_default();
                    let new = if rest.as_os_str().is_empty() { to.clone() } else { to.join(rest) };
                    fv.ids.insert(new, id);
                }
            }
            if fv.id_of(&to).is_some() {
                add_path_entry_only(fv, index, &to);
            } else {
                add_path(fv, index, &to);
            }
        }
    }
}

/// Refreshes one known entry's name, parent and attributes.
fn add_path_entry_only(fv: &mut FallbackVolume, index: &mut VolumeIndex, path: &Path) {
    let (Some(id), Some(parent)) = (fv.id_of(path), path.parent().and_then(|p| fv.id_of(p))) else { return };
    let attributes = std::fs::symlink_metadata(path).map(|m| m.file_attributes()).unwrap_or(0);
    let name = path.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
    index.upsert(Entry { frn: id, parent, name, attributes });
}

/// Decodes a `ReadDirectoryChangesW` buffer into changes. An old-name /
/// new-name pair becomes one rename. Stops at the first malformed record.
pub fn decode_notifications(root: &Path, buf: &[u8]) -> Vec<FsChange> {
    const ADDED: u32 = 1;
    const REMOVED: u32 = 2;
    const MODIFIED: u32 = 3;
    const RENAMED_OLD: u32 = 4;
    const RENAMED_NEW: u32 = 5;
    let u32_at = |at: usize| buf.get(at..at + 4).map(|b| u32::from_le_bytes([b[0], b[1], b[2], b[3]]));
    let mut out = Vec::new();
    let mut pending_old: Option<PathBuf> = None;
    let mut at = 0usize;
    loop {
        let (Some(next), Some(action), Some(len)) = (u32_at(at), u32_at(at + 4), u32_at(at + 8)) else { break };
        let Some(name) = buf.get(at + 12..at + 12 + len as usize) else { break };
        let units: Vec<u16> = name.chunks_exact(2).map(|c| u16::from_le_bytes([c[0], c[1]])).collect();
        let path = root.join(String::from_utf16_lossy(&units));
        match action {
            ADDED => out.push(FsChange::Added(path)),
            REMOVED => out.push(FsChange::Removed(path)),
            MODIFIED => out.push(FsChange::Modified(path)),
            RENAMED_OLD => pending_old = Some(path),
            RENAMED_NEW => match pending_old.take() {
                Some(from) => out.push(FsChange::Renamed { from, to: path }),
                None => out.push(FsChange::Added(path)),
            },
            _ => {}
        }
        if next == 0 {
            break;
        }
        at += next as usize;
    }
    out
}

struct Owned(HANDLE);
impl Drop for Owned {
    fn drop(&mut self) {
        // SAFETY: owned by this value alone.
        unsafe {
            let _ = CloseHandle(self.0);
        }
    }
}

/// Watches `root` and applies changes to volume `guid` in `shared` until
/// the volume goes away. An overflowed buffer (too many changes at once)
/// means a fresh crawl.
fn watch(root: PathBuf, guid: String, mut fv: FallbackVolume, shared: Arc<Shared>) {
    let wide: Vec<u16> = root.as_os_str().to_string_lossy().encode_utf16().chain(std::iter::once(0)).collect();
    // SAFETY: `wide` outlives the call; the handle is closed by `Owned`.
    let Ok(handle) = (unsafe {
        CreateFileW(
            PCWSTR(wide.as_ptr()),
            FILE_LIST_DIRECTORY.0,
            FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE,
            None,
            OPEN_EXISTING,
            FILE_FLAG_BACKUP_SEMANTICS,
            None,
        )
    }) else {
        return;
    };
    let handle = Owned(handle);
    let mut buf = vec![0u8; 64 * 1024];
    loop {
        let mut returned = 0u32;
        // SAFETY: `buf` is a local buffer of the length passed; synchronous call.
        let ok = unsafe {
            ReadDirectoryChangesW(
                handle.0,
                buf.as_mut_ptr() as *mut _,
                buf.len() as u32,
                true,
                FILE_NOTIFY_CHANGE_FILE_NAME | FILE_NOTIFY_CHANGE_DIR_NAME | FILE_NOTIFY_CHANGE_ATTRIBUTES,
                Some(&mut returned),
                None,
                None,
            )
        };
        if ok.is_err() {
            return; // the drive went away
        }
        if returned == 0 {
            // Too many changes to report: crawl again, into a fresh index
            // built without holding the lock (a big drive takes minutes, and
            // queries wait while the lock is held), then swap it in.
            let mut fresh = FallbackVolume::new(root.clone());
            let mut index = fresh.new_index();
            crawl(&mut fresh, &mut index);
            fv = fresh;
            let Ok(mut volumes) = shared.volumes.write() else { return };
            let Some(v) = volumes.iter_mut().find(|v| v.state.volume_guid == guid) else { return };
            v.index = index;
        } else {
            let changes = decode_notifications(&root, &buf[..returned as usize]);
            let Ok(mut volumes) = shared.volumes.write() else { return };
            let Some(v) = volumes.iter_mut().find(|v| v.state.volume_guid == guid) else { return };
            for change in changes {
                apply_change(&mut fv, &mut v.index, change);
            }
        }
    }
}

/// A drive the fallback should index: (key, root). The key carries the
/// volume serial number, so a different stick in the same slot is a
/// different volume.
fn fallback_drives() -> Vec<(String, PathBuf)> {
    let mut out = Vec::new();
    // SAFETY: no preconditions.
    let mask = unsafe { GetLogicalDrives() };
    for i in 0..26u32 {
        if mask & (1 << i) == 0 {
            continue;
        }
        let root = format!("{}:\\", (b'A' + i as u8) as char);
        let wide: Vec<u16> = root.encode_utf16().chain(std::iter::once(0)).collect();
        let mut fs = [0u16; 32];
        let mut serial = 0u32;
        // SAFETY: `wide` and the buffers outlive the calls.
        let (kind, ok) = unsafe {
            let kind = GetDriveTypeW(PCWSTR(wide.as_ptr()));
            if kind != DRIVE_FIXED && kind != DRIVE_REMOVABLE {
                continue;
            }
            let ok = GetVolumeInformationW(PCWSTR(wide.as_ptr()), None, Some(&mut serial), None, None, Some(&mut fs));
            (kind, ok.is_ok())
        };
        let _ = kind;
        let fs = String::from_utf16_lossy(&fs[..fs.iter().position(|&c| c == 0).unwrap_or(fs.len())]);
        // NTFS belongs to the service, even when it isn't running: the
        // Files section then says so rather than crawling the system drive.
        if ok && !fs.eq_ignore_ascii_case("NTFS") {
            out.push((format!("fallback:{serial:08x}:{root}"), PathBuf::from(root)));
        }
    }
    out
}

/// Drops crawled volumes whose drive is gone (or now holds another
/// volume), so no result points at a path that no longer exists.
pub fn prune(volumes: &mut Vec<Volume>, drives: &[(String, PathBuf)]) {
    volumes.retain(|v| !v.fallback || drives.iter().any(|(key, _)| *key == v.state.volume_guid));
}

/// Keeps non-NTFS drives indexed as they come and go. Runs forever.
pub fn run_fallback(shared: Arc<Shared>) {
    loop {
        let drives = fallback_drives();
        if let Ok(mut volumes) = shared.volumes.write() {
            prune(&mut volumes, &drives);
        }
        for (key, root) in drives {
            let known = shared.volumes.read().is_ok_and(|v| v.iter().any(|v| v.state.volume_guid == key));
            if known {
                continue;
            }
            tracing::info!(drive = %root.display(), "indexing a non-NTFS drive");
            let mut fv = FallbackVolume::new(root.clone());
            let mut index = fv.new_index();
            if let Ok(mut volumes) = shared.volumes.write() {
                volumes.push(Volume {
                    state: VolumeState { volume_guid: key.clone(), journal_id: 0, next_usn: 0 },
                    index: fv.new_index(),
                    status: VolumeStatus::Indexing { done: 0 },
                    fallback: true,
                });
            }
            crawl(&mut fv, &mut index);
            if let Ok(mut volumes) = shared.volumes.write() {
                if let Some(v) = volumes.iter_mut().find(|v| v.state.volume_guid == key) {
                    v.index = index;
                    v.status = VolumeStatus::Fallback;
                }
            }
            let shared = shared.clone();
            std::thread::Builder::new().name("search-watch".into()).spawn(move || watch(root, key, fv, shared)).ok();
        }
        std::thread::sleep(POLL);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use groveshell_search_core::index::Exclusions;
    use groveshell_search_core::query::Query;
    use groveshell_search_core::rank::UsageHistory;

    fn find(index: &VolumeIndex, q: &str) -> Vec<String> {
        let ex = Exclusions { current_user_profile: r"c:\users\me".into(), users_dir: r"c:\users".into() };
        search(&[index], &Query::parse(q), &ex, &UsageHistory::default(), 0, 50).0.into_iter().map(|h| h.path).collect()
    }

    fn tree() -> (tempfile::TempDir, FallbackVolume, VolumeIndex) {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(dir.path().join("Photos").join("2026")).unwrap();
        std::fs::write(dir.path().join("Photos").join("2026").join("beach.jpg"), b"x").unwrap();
        std::fs::write(dir.path().join("notes.txt"), b"x").unwrap();
        let mut fv = FallbackVolume::new(dir.path().to_path_buf());
        let mut index = fv.new_index();
        crawl(&mut fv, &mut index);
        (dir, fv, index)
    }

    #[test]
    fn crawl_finds_nested_files_with_their_paths() {
        let (dir, _fv, index) = tree();
        let expected = dir.path().join("Photos").join("2026").join("beach.jpg");
        assert_eq!(find(&index, "beach"), vec![expected.to_string_lossy().to_string()]);
        assert_eq!(index.len(), 4);
    }

    #[test]
    fn renaming_a_folder_moves_its_children() {
        let (dir, mut fv, mut index) = tree();
        let from = dir.path().join("Photos");
        let to = dir.path().join("Pictures");
        std::fs::rename(&from, &to).unwrap();
        apply_change(&mut fv, &mut index, FsChange::Renamed { from, to: to.clone() });
        let expected = to.join("2026").join("beach.jpg");
        assert_eq!(find(&index, "beach"), vec![expected.to_string_lossy().to_string()]);
        // And a later change inside the renamed folder still lands right.
        std::fs::write(to.join("2026").join("dunes.jpg"), b"x").unwrap();
        apply_change(&mut fv, &mut index, FsChange::Added(to.join("2026").join("dunes.jpg")));
        assert_eq!(find(&index, "dunes").len(), 1);
    }

    #[test]
    fn removing_a_folder_removes_everything_under_it() {
        let (dir, mut fv, mut index) = tree();
        let photos = dir.path().join("Photos");
        std::fs::remove_dir_all(&photos).unwrap();
        apply_change(&mut fv, &mut index, FsChange::Removed(photos));
        assert!(find(&index, "beach").is_empty());
        assert_eq!(index.len(), 1);
    }

    #[test]
    fn a_folder_moved_in_is_crawled() {
        let (dir, mut fv, mut index) = tree();
        let outside = tempfile::tempdir().unwrap();
        std::fs::create_dir(outside.path().join("Music")).unwrap();
        std::fs::write(outside.path().join("Music").join("song.mp3"), b"x").unwrap();
        let moved = dir.path().join("Music");
        std::fs::rename(outside.path().join("Music"), &moved).unwrap();
        apply_change(&mut fv, &mut index, FsChange::Added(moved));
        assert_eq!(find(&index, "song").len(), 1);
    }

    #[test]
    fn an_unplugged_drive_disappears_from_results() {
        let (_dir, _fv, index) = tree();
        let volume = |key: &str, fallback: bool, index: VolumeIndex| Volume {
            state: VolumeState { volume_guid: key.into(), journal_id: 0, next_usn: 0 },
            index,
            status: VolumeStatus::Fallback,
            fallback,
        };
        let mut volumes = vec![volume("fallback:1:E:\\", true, index), volume("ntfs", false, VolumeIndex::new(5, r"C:\".into()))];
        prune(&mut volumes, &[]);
        assert_eq!(volumes.len(), 1);
        assert_eq!(volumes[0].state.volume_guid, "ntfs");
    }

    #[test]
    fn notifications_decode() {
        // Two FILE_NOTIFY_INFORMATION records: "a.txt" added, then "b" removed.
        let mut buf = Vec::new();
        let rec = |next: u32, action: u32, name: &str| {
            let units: Vec<u8> = name.encode_utf16().flat_map(u16::to_le_bytes).collect();
            let mut r = Vec::new();
            r.extend_from_slice(&next.to_le_bytes());
            r.extend_from_slice(&action.to_le_bytes());
            r.extend_from_slice(&(units.len() as u32).to_le_bytes());
            r.extend_from_slice(&units);
            while r.len() % 4 != 0 {
                r.push(0);
            }
            r
        };
        let first = rec(0, 1, "a.txt");
        let first = rec(first.len() as u32, 1, "a.txt");
        buf.extend_from_slice(&first);
        buf.extend_from_slice(&rec(0, 2, "b"));
        let root = std::path::Path::new(r"E:\");
        let changes = decode_notifications(root, &buf);
        assert_eq!(changes, vec![FsChange::Added(root.join("a.txt")), FsChange::Removed(root.join("b"))]);
    }

    #[test]
    fn a_rename_pair_decodes_into_one_change() {
        let rec = |next: u32, action: u32, name: &str| {
            let units: Vec<u8> = name.encode_utf16().flat_map(u16::to_le_bytes).collect();
            let mut r = Vec::new();
            r.extend_from_slice(&next.to_le_bytes());
            r.extend_from_slice(&action.to_le_bytes());
            r.extend_from_slice(&(units.len() as u32).to_le_bytes());
            r.extend_from_slice(&units);
            while r.len() % 4 != 0 {
                r.push(0);
            }
            r
        };
        let old = rec(0, 4, "old");
        let old = rec(old.len() as u32, 4, "old");
        let mut buf = old.clone();
        buf.extend_from_slice(&rec(0, 5, "new"));
        let root = std::path::Path::new(r"E:\");
        assert_eq!(decode_notifications(root, &buf), vec![FsChange::Renamed { from: root.join("old"), to: root.join("new") }]);
    }

    #[test]
    fn a_truncated_notification_buffer_does_not_panic() {
        assert!(decode_notifications(std::path::Path::new(r"E:\"), &[1, 2, 3]).is_empty());
        let mut bad = vec![0u8; 12];
        bad[8..12].copy_from_slice(&1000u32.to_le_bytes());
        assert!(decode_notifications(std::path::Path::new(r"E:\"), &bad).is_empty());
    }
}
