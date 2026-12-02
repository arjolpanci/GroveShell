//! Keeping the file index in step with the indexer service.
//!
//! One control connection lists the volumes; then each volume gets its
//! own connections, because a journal tail holds its connection for as
//! long as it runs. A volume resumes from the snapshot's USN when the
//! journal still covers it, and is enumerated afresh otherwise. While a
//! volume is re-enumerated its old index stays searchable; the new one
//! replaces it whole when complete.

use std::fs::File;
use std::io;
use std::os::windows::io::FromRawHandle;
use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, RwLock};
use std::time::Duration;

use groveshell_search_core::index::VolumeIndex;
use groveshell_search_core::journal::apply;
use groveshell_search_core::protocol::{
    read_frame, write_request, IndexerRequest, IndexerResponse, SearchState, StatusPayload, VolumeInfo,
    VolumeStatus, INDEXER_PROTOCOL_VERSION,
};
use groveshell_search_core::snapshot::VolumeState;
use windows::core::PCWSTR;
use windows::Win32::Foundation::{CloseHandle, ERROR_FILE_NOT_FOUND, ERROR_PIPE_BUSY, GENERIC_READ, GENERIC_WRITE};
use windows::Win32::Storage::FileSystem::{CreateFileW, FILE_SHARE_NONE, OPEN_EXISTING};
use windows::Win32::System::Pipes::{GetNamedPipeServerProcessId, WaitNamedPipeW};
use windows::Win32::System::Services::{
    CloseServiceHandle, OpenSCManagerW, OpenServiceW, QueryServiceStatusEx, SC_MANAGER_CONNECT,
    SC_STATUS_PROCESS_INFO, SERVICE_QUERY_STATUS, SERVICE_STATUS_PROCESS,
};

const PIPE_PATH: &str = r"\\.\pipe\groveshell-indexer";
const SERVICE_NAME: &str = "GroveShellIndexer";
const MAX_BACKOFF: Duration = Duration::from_secs(30);

/// One indexed volume.
pub struct Volume {
    pub state: VolumeState,
    pub index: VolumeIndex,
    pub status: VolumeStatus,
    /// Indexed by the unelevated crawler (`fallback`), not the service.
    pub fallback: bool,
}

/// What the sync threads, the fallback crawler and the UI server share.
pub struct Shared {
    pub volumes: RwLock<Vec<Volume>>,
    /// A problem with the service as a whole, if any.
    pub service_problem: Mutex<Option<SearchState>>,
    /// Set whenever an NTFS volume's index changes, cleared by a snapshot.
    pub dirty: AtomicBool,
}

impl Shared {
    pub fn new(volumes: Vec<Volume>) -> Self {
        Self { volumes: RwLock::new(volumes), service_problem: Mutex::new(None), dirty: AtomicBool::new(false) }
    }

    fn set_problem(&self, problem: Option<SearchState>) {
        if let Ok(mut p) = self.service_problem.lock() {
            *p = problem;
        }
    }

    pub fn status(&self) -> StatusPayload {
        let volumes: Vec<(String, VolumeStatus)> = self
            .volumes
            .read()
            .map(|v| v.iter().map(|v| (v.index.mount().to_string(), v.status)).collect())
            .unwrap_or_default();
        let problem = self.service_problem.lock().ok().and_then(|p| *p);
        let indexing = volumes.iter().any(|(_, s)| matches!(s, VolumeStatus::Indexing { .. }));
        let state = problem.unwrap_or(if indexing { SearchState::Indexing } else { SearchState::Ready });
        StatusPayload { state, volumes }
    }
}

#[derive(Debug, PartialEq, Eq)]
pub enum SyncPlan {
    TailFrom(i64),
    Reenumerate,
}

/// Whether a volume can carry on from its snapshot or must be enumerated
/// again: only the same journal, with the snapshot's USN not past what
/// the journal has written, can be resumed. (A USN the journal has since
/// overwritten is caught by the service, which answers `JournalReset`.)
pub fn decide(snapshot: Option<&VolumeState>, live: &VolumeInfo) -> SyncPlan {
    match snapshot {
        Some(s) if s.journal_id == live.journal_id && s.next_usn <= live.next_usn => SyncPlan::TailFrom(s.next_usn),
        _ => SyncPlan::Reenumerate,
    }
}

/// Whether `dir` is GroveShell's install folder under `program_files`.
pub fn is_installed_dir(dir: &Path, program_files: &Path) -> bool {
    let norm = |p: &Path| p.to_string_lossy().trim_end_matches('\\').to_lowercase();
    norm(dir) == norm(&program_files.join("GroveShell"))
}

/// The folder this executable runs from, if it is the installed copy.
pub fn installed_dir() -> Option<PathBuf> {
    let dir = std::env::current_exe().ok()?.parent()?.to_path_buf();
    let program_files = PathBuf::from(std::env::var_os("ProgramFiles")?);
    is_installed_dir(&dir, &program_files).then_some(dir)
}

/// Stops serving anything the service indexed, and reports why: for a copy
/// the service will never answer, its volumes (loaded from a snapshot
/// the installed copy wrote) would otherwise be searched forever, never
/// updated.
pub fn give_up_on_service(shared: &Shared, reason: SearchState) {
    if let Ok(mut volumes) = shared.volumes.write() {
        volumes.retain(|v| v.fallback);
    }
    shared.set_problem(Some(reason));
}

/// Keeps every NTFS volume's index current, reconnecting with backoff
/// whenever the service goes away. Runs forever.
pub fn run_sync(shared: Arc<Shared>) {
    if installed_dir().is_none() {
        tracing::info!("not the installed copy; file search on NTFS volumes is off");
        give_up_on_service(&shared, SearchState::NeedsInstalledCopy);
        return;
    }
    let mut backoff = Duration::from_secs(1);
    loop {
        match sync_once(&shared) {
            Ok(()) => backoff = Duration::from_secs(1),
            Err(e) => tracing::debug!(error = %e, "indexer session ended"),
        }
        std::thread::sleep(backoff);
        backoff = (backoff * 2).min(MAX_BACKOFF);
    }
}

/// How often the service's volume list is asked again, to notice drives
/// that were plugged in, unplugged or remounted.
const POLL_VOLUMES: Duration = Duration::from_secs(10);

/// Drops volumes the service no longer reports (unplugged, reformatted),
/// so no result points at a drive that is gone, and follows mount points
/// that moved. Crawled (fallback) volumes are not the service's to drop.
pub fn reconcile(volumes: &mut Vec<Volume>, live: &[VolumeInfo]) {
    volumes.retain(|v| v.fallback || live.iter().any(|l| l.volume_guid == v.state.volume_guid));
    for v in volumes.iter_mut() {
        if let Some(mount) = live.iter().find(|l| l.volume_guid == v.state.volume_guid).and_then(|l| l.mounts.first()) {
            v.index.set_mount(mount.clone());
        }
    }
}

/// The live volumes with no supervisor running: new ones, and ones whose
/// sync ended (an error, a journal problem) and should start over.
pub fn to_start(live: &[VolumeInfo], running: &HashSet<String>) -> Vec<VolumeInfo> {
    live.iter().filter(|v| !running.contains(&v.volume_guid)).cloned().collect()
}

fn list_volumes(shared: &Shared) -> io::Result<Vec<VolumeInfo>> {
    let mut conn = connect(shared)?;
    write_request(&mut conn, &IndexerRequest::Volumes)?;
    match read_frame(&mut conn)? {
        IndexerResponse::Volumes { version, volumes } if version == INDEXER_PROTOCOL_VERSION => Ok(volumes),
        other if other.version() != INDEXER_PROTOCOL_VERSION => {
            give_up_on_service(shared, SearchState::NeedsUpdate);
            Err(io::Error::other("indexer speaks another protocol version"))
        }
        _ => Err(io::Error::other("unexpected answer to Volumes")),
    }
}

/// One session with the service: every volume gets its own supervisor
/// thread, and the volume list is asked again every [`POLL_VOLUMES`] so
/// drives that come, go or stop syncing are handled on their own. Ends
/// (with an error) only when the service itself can't be reached.
fn sync_once(shared: &Arc<Shared>) -> io::Result<()> {
    let mut running: HashMap<String, std::thread::JoinHandle<()>> = HashMap::new();
    loop {
        let live = list_volumes(shared)?;
        shared.set_problem(None);
        if let Ok(mut volumes) = shared.volumes.write() {
            reconcile(&mut volumes, &live);
        }
        running.retain(|_, handle| !handle.is_finished());
        let names: HashSet<String> = running.keys().cloned().collect();
        for info in to_start(&live, &names) {
            let shared = shared.clone();
            let guid = info.volume_guid.clone();
            let handle = std::thread::spawn(move || {
                if let Err(e) = sync_volume(&shared, &info) {
                    tracing::debug!(error = %e, volume = %info.volume_guid, "volume sync ended; it restarts at the next poll");
                }
            });
            running.insert(guid, handle);
        }
        std::thread::sleep(POLL_VOLUMES);
    }
}

fn sync_volume(shared: &Shared, info: &VolumeInfo) -> io::Result<()> {
    let snapshot = shared
        .volumes
        .read()
        .ok()
        .and_then(|v| v.iter().find(|v| v.state.volume_guid == info.volume_guid).map(|v| v.state.clone()));
    let (mut journal, mut from) = match decide(snapshot.as_ref(), info) {
        SyncPlan::TailFrom(usn) => (info.journal_id, usn),
        SyncPlan::Reenumerate => enumerate(shared, info)?,
    };
    loop {
        match tail(shared, info, journal, from)? {
            TailOutcome::Reset => (journal, from) = enumerate(shared, info)?,
        }
    }
}

fn set_volume_status(shared: &Shared, guid: &str, status: VolumeStatus) {
    if let Ok(mut volumes) = shared.volumes.write() {
        if let Some(v) = volumes.iter_mut().find(|v| v.state.volume_guid == guid) {
            v.status = status;
        }
    }
}

fn enumerate(shared: &Shared, info: &VolumeInfo) -> io::Result<(u64, i64)> {
    let mount = info.mounts.first().cloned().unwrap_or_default();
    // The volume shows as indexing straight away, even before its first
    // enumeration finishes.
    if let Ok(mut volumes) = shared.volumes.write() {
        match volumes.iter_mut().find(|v| v.state.volume_guid == info.volume_guid) {
            Some(v) => v.status = VolumeStatus::Indexing { done: 0 },
            None => volumes.push(Volume {
                state: VolumeState { volume_guid: info.volume_guid.clone(), journal_id: 0, next_usn: 0 },
                index: VolumeIndex::new(info.root_frn, mount.clone()),
                status: VolumeStatus::Indexing { done: 0 },
                fallback: false,
            }),
        }
    }
    let mut conn = connect(shared)?;
    write_request(&mut conn, &IndexerRequest::Enumerate { volume_guid: info.volume_guid.clone() })?;
    let mut fresh = VolumeIndex::new(info.root_frn, mount);
    loop {
        match read_frame(&mut conn)? {
            IndexerResponse::Records { records, .. } => {
                for r in records {
                    apply(&mut fresh, r);
                }
                set_volume_status(shared, &info.volume_guid, VolumeStatus::Indexing { done: fresh.len() });
            }
            IndexerResponse::EnumerateDone { journal_id, next_usn, .. } => {
                fresh.shrink();
                let entries = fresh.len();
                if let Ok(mut volumes) = shared.volumes.write() {
                    if let Some(v) = volumes.iter_mut().find(|v| v.state.volume_guid == info.volume_guid) {
                        v.index = fresh;
                        v.state = VolumeState { volume_guid: info.volume_guid.clone(), journal_id, next_usn };
                        v.status = VolumeStatus::Ready { entries };
                    }
                }
                shared.dirty.store(true, Ordering::SeqCst);
                tracing::info!(entries, volume = %info.volume_guid, "volume indexed");
                return Ok((journal_id, next_usn));
            }
            IndexerResponse::Error { message, .. } => return Err(io::Error::other(message)),
            _ => return Err(io::Error::other("unexpected answer to Enumerate")),
        }
    }
}

enum TailOutcome {
    Reset,
}

fn tail(shared: &Shared, info: &VolumeInfo, journal_id: u64, from_usn: i64) -> io::Result<TailOutcome> {
    let mut conn = connect(shared)?;
    write_request(&mut conn, &IndexerRequest::Tail { volume_guid: info.volume_guid.clone(), journal_id, from_usn })?;
    loop {
        match read_frame(&mut conn)? {
            IndexerResponse::Records { records, next_usn, .. } => {
                if let Ok(mut volumes) = shared.volumes.write() {
                    if let Some(v) = volumes.iter_mut().find(|v| v.state.volume_guid == info.volume_guid) {
                        for r in records {
                            apply(&mut v.index, r);
                        }
                        v.state.next_usn = next_usn;
                        v.status = VolumeStatus::Ready { entries: v.index.len() };
                    }
                }
                shared.dirty.store(true, Ordering::SeqCst);
            }
            IndexerResponse::JournalReset { .. } => return Ok(TailOutcome::Reset),
            IndexerResponse::Error { message, .. } => return Err(io::Error::other(message)),
            _ => return Err(io::Error::other("unexpected answer to Tail")),
        }
    }
}

/// Opens a connection to the indexer service, after checking the pipe's
/// server really is the `GroveShellIndexer` service (its process id,
/// asked of the service manager, must match the pipe's server process):
/// the pipe's DACL protects the service from other clients, but not this
/// process from another program squatting on the pipe name.
fn connect(shared: &Shared) -> io::Result<File> {
    let name: Vec<u16> = PIPE_PATH.encode_utf16().chain(std::iter::once(0)).collect();
    for attempt in 0..2 {
        // SAFETY: `name` is nul-terminated and outlives the call.
        let opened = unsafe {
            CreateFileW(PCWSTR(name.as_ptr()), (GENERIC_READ | GENERIC_WRITE).0, FILE_SHARE_NONE, None, OPEN_EXISTING, Default::default(), None)
        };
        match opened {
            Ok(handle) => {
                let mut server_pid = 0u32;
                // SAFETY: `handle` is our pipe client handle.
                let ok = unsafe { GetNamedPipeServerProcessId(handle, &mut server_pid) }.is_ok();
                if !ok || service_pid() != Some(server_pid) {
                    // SAFETY: owned here.
                    unsafe {
                        let _ = CloseHandle(handle);
                    }
                    shared.set_problem(Some(SearchState::ServiceMissing));
                    return Err(io::Error::other("the indexer pipe is not served by the GroveShell service"));
                }
                // SAFETY: owned by nothing else; `File` closes it.
                return Ok(unsafe { File::from_raw_handle(handle.0 as *mut _) });
            }
            Err(e) if e.code() == ERROR_PIPE_BUSY.to_hresult() && attempt == 0 => {
                // SAFETY: as above.
                unsafe {
                    let _ = WaitNamedPipeW(PCWSTR(name.as_ptr()), 2_000);
                }
            }
            Err(e) => {
                if e.code() == ERROR_FILE_NOT_FOUND.to_hresult() {
                    shared.set_problem(Some(SearchState::ServiceMissing));
                }
                return Err(e.into());
            }
        }
    }
    Err(io::Error::other("indexer pipe stayed busy"))
}

/// The running `GroveShellIndexer` service's process id.
fn service_pid() -> Option<u32> {
    let name: Vec<u16> = SERVICE_NAME.encode_utf16().chain(std::iter::once(0)).collect();
    // SAFETY: handles are closed before returning; the status buffer is a
    // local struct of the size passed.
    unsafe {
        let manager = OpenSCManagerW(PCWSTR::null(), PCWSTR::null(), SC_MANAGER_CONNECT).ok()?;
        let service = OpenServiceW(manager, PCWSTR(name.as_ptr()), SERVICE_QUERY_STATUS);
        let pid = service.ok().and_then(|service| {
            let mut status = SERVICE_STATUS_PROCESS::default();
            let mut needed = 0u32;
            let buf = std::slice::from_raw_parts_mut(
                &mut status as *mut _ as *mut u8,
                std::mem::size_of::<SERVICE_STATUS_PROCESS>(),
            );
            let ok = QueryServiceStatusEx(service, SC_STATUS_PROCESS_INFO, Some(buf), &mut needed).is_ok();
            let _ = CloseServiceHandle(service);
            (ok && status.dwProcessId != 0).then_some(status.dwProcessId)
        });
        let _ = CloseServiceHandle(manager);
        pid
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use groveshell_search_core::protocol::VolumeInfo;
    use groveshell_search_core::snapshot::VolumeState;

    fn live(journal_id: u64, next_usn: i64) -> VolumeInfo {
        VolumeInfo { volume_guid: "v".into(), mounts: vec![r"C:\".into()], root_frn: 5, journal_id, next_usn }
    }

    fn snap(journal_id: u64, next_usn: i64) -> VolumeState {
        VolumeState { volume_guid: "v".into(), journal_id, next_usn }
    }

    #[test]
    fn a_matching_snapshot_resumes_from_its_usn() {
        assert_eq!(decide(Some(&snap(7, 100)), &live(7, 500)), SyncPlan::TailFrom(100));
        assert_eq!(decide(Some(&snap(7, 500)), &live(7, 500)), SyncPlan::TailFrom(500));
    }

    #[test]
    fn a_new_journal_means_starting_over() {
        assert_eq!(decide(Some(&snap(7, 100)), &live(8, 500)), SyncPlan::Reenumerate);
    }

    #[test]
    fn no_snapshot_means_starting_over() {
        assert_eq!(decide(None, &live(7, 500)), SyncPlan::Reenumerate);
    }

    #[test]
    fn a_snapshot_ahead_of_the_journal_means_starting_over() {
        assert_eq!(decide(Some(&snap(7, 900)), &live(7, 500)), SyncPlan::Reenumerate);
    }

    fn volume(guid: &str, fallback: bool) -> Volume {
        Volume {
            state: VolumeState { volume_guid: guid.into(), journal_id: 1, next_usn: 1 },
            index: groveshell_search_core::index::VolumeIndex::new(5, r"C:\".into()),
            status: VolumeStatus::Ready { entries: 0 },
            fallback,
        }
    }

    #[test]
    fn a_copy_the_service_wont_answer_drops_service_volumes() {
        // A snapshot of the installed copy's index would otherwise be
        // searched forever, never updated, by a copy run from a build folder.
        let shared = Shared::new(vec![volume("ntfs", false), volume("stick", true)]);
        give_up_on_service(&shared, SearchState::NeedsInstalledCopy);
        let volumes = shared.volumes.read().unwrap();
        assert_eq!(volumes.len(), 1);
        assert!(volumes[0].fallback);
        drop(volumes);
        assert_eq!(shared.status().state, SearchState::NeedsInstalledCopy);
    }

    #[test]
    fn an_unplugged_ntfs_disk_leaves_the_index() {
        let mut volumes = vec![volume("internal", false), volume("usb-ssd", false), volume("stick", true)];
        let mut moved = live(7, 1);
        moved.volume_guid = "internal".into();
        moved.mounts = vec![r"D:\".into()];
        reconcile(&mut volumes, &[moved]);
        let guids: Vec<&str> = volumes.iter().map(|v| v.state.volume_guid.as_str()).collect();
        assert_eq!(guids, vec!["internal", "stick"]);
        assert_eq!(volumes[0].index.mount(), r"D:\");
    }

    #[test]
    fn new_and_stopped_volumes_get_a_supervisor() {
        let mut a = live(1, 1);
        a.volume_guid = "a".into();
        let mut b = live(1, 1);
        b.volume_guid = "b".into();
        let running: std::collections::HashSet<String> = ["a".to_string()].into_iter().collect();
        let start: Vec<String> = to_start(&[a, b], &running).into_iter().map(|v| v.volume_guid).collect();
        assert_eq!(start, vec!["b"]);
    }

    #[test]
    fn only_the_installed_folder_counts_as_installed() {
        let pf = std::path::Path::new(r"C:\Program Files");
        assert!(is_installed_dir(std::path::Path::new(r"C:\Program Files\GroveShell"), pf));
        assert!(is_installed_dir(std::path::Path::new(r"c:\program files\groveshell\"), pf));
        assert!(!is_installed_dir(std::path::Path::new(r"D:\dev\GroveShell\target\debug"), pf));
    }
}
