//! `groveshell-search`: the unelevated half of GroveShell's file search.
//!
//! Holds the in-memory file index, fed by the `GroveShellIndexer` service
//! for NTFS volumes and by its own crawler for the rest, and answers the
//! UI's queries over the `groveshell-search` pipe. Started by
//! `groveshell-settings` outside the shell's job object, so a problem
//! here never counts as a shell failure.

// Release builds have no console: launched from Explorer or a shortcut,
// a console-subsystem exe drags a cmd window along for its whole life.
#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

#[cfg(windows)]
mod sync;
#[cfg(windows)]
mod fallback;
#[cfg(windows)]
mod server;

#[cfg(windows)]
mod imp {
    use std::path::PathBuf;
    use std::sync::atomic::Ordering;
    use std::sync::Arc;
    use std::time::Duration;

    use groveshell_search_core::protocol::VolumeStatus;
    use groveshell_search_core::snapshot::{read_snapshot, write_snapshot};

    use crate::fallback::run_fallback;
    use crate::sync::{run_sync, Shared, Volume};

    const SNAPSHOT_EVERY: Duration = Duration::from_secs(300);

    pub fn snapshot_path() -> Option<PathBuf> {
        groveshell_common::paths::data_dir().ok().map(|d| d.join("search-index.bin"))
    }

    fn load_snapshot() -> Vec<Volume> {
        let Some(path) = snapshot_path() else { return Vec::new() };
        let Ok(file) = std::fs::File::open(&path) else { return Vec::new() };
        match read_snapshot(&mut std::io::BufReader::new(file)) {
            Ok(volumes) => volumes
                .into_iter()
                .map(|(state, index)| {
                    let entries = index.len();
                    Volume { state, index, status: VolumeStatus::Ready { entries }, fallback: false }
                })
                .collect(),
            Err(e) => {
                tracing::warn!(error = %e, "ignoring an unreadable index snapshot");
                Vec::new()
            }
        }
    }

    /// Writes the NTFS volumes' index to disk if it changed since the last
    /// write. Written to a temporary file first, so a crash mid-write
    /// leaves the previous snapshot intact.
    pub fn save_snapshot(shared: &Shared) {
        if !shared.dirty.swap(false, Ordering::SeqCst) {
            return;
        }
        let Some(path) = snapshot_path() else { return };
        let tmp = path.with_extension("tmp");
        let written = (|| -> std::io::Result<()> {
            let mut out = std::io::BufWriter::new(std::fs::File::create(&tmp)?);
            save_snapshot_to(shared, &mut out)?;
            std::io::Write::flush(&mut out)?;
            Ok(())
        })();
        match written.and_then(|()| std::fs::rename(&tmp, &path)) {
            Ok(()) => tracing::debug!("index snapshot saved"),
            Err(e) => {
                tracing::warn!(error = %e, "could not save the index snapshot");
                shared.dirty.store(true, Ordering::SeqCst);
            }
        }
    }

    /// Writes the NTFS volumes' snapshot to `out`.
    ///
    /// Serialized into memory under the read lock, then written with the
    /// lock released: while a writer waits for the lock, every query waits
    /// too, and the disk write can take seconds.
    pub fn save_snapshot_to(shared: &Shared, out: &mut impl std::io::Write) -> std::io::Result<()> {
        let bytes = {
            let volumes = shared.volumes.read().map_err(|_| std::io::Error::other("index lock poisoned"))?;
            let ready: Vec<_> = volumes
                .iter()
                .filter(|v| !v.fallback && matches!(v.status, VolumeStatus::Ready { .. }))
                .map(|v| (v.state.clone(), &v.index))
                .collect();
            let mut bytes = Vec::new();
            write_snapshot(&mut bytes, &ready)?;
            bytes
        };
        out.write_all(&bytes)
    }

    fn single_instance() -> bool {
        use windows::core::w;
        use windows::Win32::Foundation::{GetLastError, ERROR_ALREADY_EXISTS};
        use windows::Win32::System::Threading::CreateMutexW;
        // SAFETY: the mutex is held for the life of the process.
        unsafe {
            let created = CreateMutexW(None, true, w!("Local\\GroveShellSearch"));
            created.is_ok() && GetLastError() != ERROR_ALREADY_EXISTS
        }
    }

    pub fn main() {
        let _log = groveshell_common::logging::init("search");
        if !single_instance() {
            tracing::info!("groveshell-search is already running");
            return;
        }
        let shared = Arc::new(Shared::new(load_snapshot()));
        {
            let shared = shared.clone();
            std::thread::Builder::new().name("search-sync".into()).spawn(move || run_sync(shared)).ok();
        }
        {
            let shared = shared.clone();
            std::thread::Builder::new().name("search-fallback".into()).spawn(move || run_fallback(shared)).ok();
        }
        {
            let shared = shared.clone();
            std::thread::Builder::new()
                .name("search-snapshot".into())
                .spawn(move || loop {
                    std::thread::sleep(SNAPSHOT_EVERY);
                    save_snapshot(&shared);
                })
                .ok();
        }
        crate::server::serve(shared);
    }
}

fn main() {
    #[cfg(windows)]
    imp::main();
}

#[cfg(all(test, windows))]
mod tests {
    use std::sync::Arc;
    use std::time::{Duration, Instant};

    use groveshell_search_core::index::{Entry, VolumeIndex};
    use groveshell_search_core::protocol::VolumeStatus;
    use groveshell_search_core::snapshot::VolumeState;

    use crate::sync::{Shared, Volume};

    /// A destination as slow as a busy disk.
    struct SlowDisk;
    impl std::io::Write for SlowDisk {
        fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
            std::thread::sleep(Duration::from_millis(400));
            Ok(buf.len())
        }
        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }

    #[test]
    fn saving_a_snapshot_does_not_hold_up_the_index_while_writing() {
        // A journal batch waiting for the write lock blocks every query
        // behind it, so the lock must not be held across the disk write.
        let mut index = VolumeIndex::new(5, r"C:\".into());
        index.upsert(Entry { frn: 10, parent: 5, name: "a.txt".into(), attributes: 0 });
        let shared = Arc::new(Shared::new(vec![Volume {
            state: VolumeState { volume_guid: "v".into(), journal_id: 1, next_usn: 1 },
            index,
            status: VolumeStatus::Ready { entries: 1 },
            fallback: false,
        }]));
        let saver = {
            let shared = shared.clone();
            std::thread::spawn(move || crate::imp::save_snapshot_to(&shared, &mut SlowDisk).unwrap())
        };
        std::thread::sleep(Duration::from_millis(100));
        let started = Instant::now();
        drop(shared.volumes.write().unwrap());
        let waited = started.elapsed();
        saver.join().unwrap();
        assert!(waited < Duration::from_millis(200), "an index update waited {waited:?} for the snapshot write");
    }
}
