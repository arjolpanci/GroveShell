//! `groveshell-search`: the unelevated half of GroveShell's file search.
//!
//! Holds the in-memory file index, fed by the `GroveShellIndexer` service
//! for NTFS volumes and by its own crawler for the rest, and answers the
//! UI's queries over the `groveshell-search` pipe. Started by
//! `groveshell-settings` outside the shell's job object, so a problem
//! here never counts as a shell failure.

#[cfg(windows)]
mod sync;
#[cfg(windows)]
mod fallback;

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
            let volumes = shared.volumes.read().map_err(|_| std::io::Error::other("index lock poisoned"))?;
            let ready: Vec<_> = volumes
                .iter()
                .filter(|v| !v.fallback && matches!(v.status, VolumeStatus::Ready { .. }))
                .map(|v| (v.state.clone(), &v.index))
                .collect();
            let mut out = std::io::BufWriter::new(std::fs::File::create(&tmp)?);
            write_snapshot(&mut out, &ready)?;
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
        loop {
            std::thread::sleep(Duration::from_secs(3600));
        }
    }
}

fn main() {
    #[cfg(windows)]
    imp::main();
}
