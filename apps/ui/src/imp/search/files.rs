//! File results from `groveshell-search`, fetched off the UI thread.
//!
//! One worker thread owns the pipe connection. Each keystroke hands it the
//! newest query (older ones still waiting are dropped); it asks for the
//! file-search status and the results, and posts both back to the
//! overview window as `WM_SEARCH_FILES`. Nothing here ever blocks the UI
//! thread: a missing or slow search process only means the Files section
//! fills in later, or says why it can't.

use std::cell::Cell;
use std::path::{Path, PathBuf};
use std::sync::mpsc::{self, Receiver, Sender};
use std::sync::{Mutex, OnceLock};

use groveshell_ipc::framing::{read_envelope, write_envelope};
use groveshell_ipc::{message_type, Envelope};
use groveshell_search_core::protocol::{
    FileRow, OpenedPayload, QueryPayload, ResultsPayload, SearchState as Service, StatusPayload,
};
use groveshell_search_core::rank::Kind;
use windows::Win32::Foundation::{HWND, LPARAM, WPARAM};
use windows::Win32::UI::WindowsAndMessaging::{PostMessageW, WM_APP};

use super::sections::{FilesState, SearchState};
use super::{Hit, Target};

/// Posted to an overview window with a boxed [`Reply`] in `lparam`.
pub(crate) const WM_SEARCH_FILES: u32 = WM_APP + 0x2A;
/// Files asked for in the grouped view: five rows, plus one in case the
/// best match overall is a file.
pub(crate) const GROUPED_LIMIT: usize = 6;
/// Files loaded at a time in the full list.
pub(crate) const PAGE: usize = 500;
/// The most rows the full list loads. Each page asks for every row so
/// far, and the answer must fit one IPC frame (1 MiB) with long paths.
pub(crate) const MAX_LISTED: usize = 2_000;

/// How many rows to ask for next in the full list, holding `loaded` of
/// `total`; `None` when there is nothing more to load.
pub(crate) fn next_page_limit(loaded: usize, total: usize) -> Option<usize> {
    (loaded < total.min(MAX_LISTED)).then(|| (loaded + PAGE).min(MAX_LISTED))
}
const SENDER_NAME: &str = "groveshell-ui";

enum Request {
    Query { hwnd: isize, monitor: String, id: u64, text: String, limit: usize },
    Opened(String),
    ClearHistory,
}

pub(crate) struct Reply {
    monitor: String,
    id: u64,
    total: usize,
    rows: Vec<FileRow>,
    state: FilesState,
}

/// Overview state is discarded after activation or close. Never reuse
/// its request numbers while an earlier reply can still be in flight.
pub(crate) fn next_query_id() -> u64 {
    use std::sync::atomic::{AtomicU64, Ordering};
    static NEXT: AtomicU64 = AtomicU64::new(1);
    NEXT.fetch_add(1, Ordering::Relaxed)
}

static WORKER: OnceLock<Mutex<Sender<Request>>> = OnceLock::new();

thread_local! {
    /// The last file-search state the worker reported, so a new query can
    /// show a status row at once instead of waiting.
    static LAST_STATUS: Cell<Option<FilesState>> = const { Cell::new(None) };
}

fn send(request: Request) {
    let worker = WORKER.get_or_init(|| {
        let (tx, rx) = mpsc::channel();
        let spawned = std::thread::Builder::new().name("search-files".into()).spawn(move || worker(rx));
        if let Err(e) = spawned {
            tracing::warn!(error = ?e, "could not start the file search thread");
        }
        Mutex::new(tx)
    });
    if let Ok(tx) = worker.lock() {
        let _ = tx.send(request);
    }
}

/// Asks for files matching `text`; the answer arrives as `WM_SEARCH_FILES`.
pub(crate) fn request(overview_hwnd: HWND, monitor: &str, id: u64, text: String, limit: usize) {
    send(Request::Query { hwnd: overview_hwnd.0 as isize, monitor: monitor.to_string(), id, text, limit });
}

/// Tells `groveshell-search` a file was opened, so it ranks higher.
pub(crate) fn opened(path: &Path) {
    send(Request::Opened(path.to_string_lossy().into_owned()));
}

/// Tells `groveshell-search` to forget which files were opened.
pub(crate) fn clear_history() {
    send(Request::ClearHistory);
}

/// The last reported file-search state, if any yet.
pub(crate) fn last_status() -> Option<FilesState> {
    LAST_STATUS.with(Cell::get)
}

pub(crate) fn map_state(state: Service) -> FilesState {
    match state {
        Service::Ready | Service::Indexing => FilesState::Ready,
        Service::ServiceMissing => FilesState::Off,
        Service::NeedsInstalledCopy => FilesState::NeedsInstalledCopy,
        Service::NeedsUpdate => FilesState::NeedsUpdate,
    }
}

pub(crate) fn rows_to_hits(rows: Vec<FileRow>) -> Vec<Hit> {
    rows.into_iter()
        .map(|row| {
            let path = PathBuf::from(&row.path);
            let folder = path.parent().map(|p| p.to_string_lossy().into_owned()).unwrap_or_default();
            Hit {
                kind: if row.is_dir { Kind::Folder } else { Kind::File },
                title: row.name,
                subtitle: folder,
                target: Target::File(path),
                score: row.score,
                icon_key: None,
            }
        })
        .collect()
}

/// Puts the answer to query `id` into `state`. `false` (and no change) if
/// a newer query has been asked since. `files_state` is the file-search
/// state reported alongside the answer; a state with a status row keeps
/// its row when no files came back.
pub(crate) fn apply_results(state: &mut SearchState, id: u64, total: usize, rows: Vec<FileRow>, files_state: FilesState) -> bool {
    if id != state.file_query_id {
        return false;
    }
    let hits = rows_to_hits(rows);
    if state.show_all {
        state.all_files = hits.clone();
        if files_state.has_status_row() && hits.is_empty() {
            state.show_all = false;
            state.selected = 0;
            state.scroll = 0;
        }
    }
    state.files = hits.into_iter().take(GROUPED_LIMIT).collect();
    state.rebuild(total, files_state);
    true
}

fn post(hwnd: isize, reply: Reply) {
    let boxed = Box::into_raw(Box::new(reply));
    // SAFETY: ownership of `boxed` passes to the window, which frees it in
    // `on_message`; if posting fails it is reclaimed here.
    unsafe {
        if PostMessageW(HWND(hwnd as *mut _), WM_SEARCH_FILES, WPARAM(0), LPARAM(boxed as isize)).is_err() {
            drop(Box::from_raw(boxed));
        }
    }
}

fn worker(rx: Receiver<Request>) {
    let mut conn: Option<std::fs::File> = None;
    while let Ok(first) = rx.recv() {
        let mut batch = vec![first];
        batch.extend(rx.try_iter());
        let newest = batch.iter().rposition(|r| matches!(r, Request::Query { .. }));
        for (i, request) in batch.into_iter().enumerate() {
            match request {
                Request::Query { hwnd, monitor, id, text, limit } if Some(i) == newest => {
                    // A dropped connection (search restarted) gets one fresh
                    // try before file search is reported as off.
                    let answer = ask(&mut conn, &text, id, limit).or_else(|_| {
                        conn = None;
                        ask(&mut conn, &text, id, limit)
                    });
                    match answer {
                        Ok((status, results)) => post(
                            hwnd,
                            Reply {
                                monitor,
                                id, total: results.total, rows: results.rows, state: map_state(status.state),
                            },
                        ),
                        Err(e) => {
                            tracing::debug!(error = %e, "file search unavailable");
                            conn = None;
                            post(hwnd, Reply { monitor, id, total: 0, rows: Vec::new(), state: FilesState::Off });
                        }
                    }
                }
                Request::Query { .. } => {}
                Request::Opened(path) => {
                    let payload = serde_json::to_value(OpenedPayload { path }).unwrap_or_default();
                    if tell(&mut conn, message_type::SEARCH_OPENED, payload).is_err() {
                        conn = None;
                    }
                }
                Request::ClearHistory => {
                    if tell(&mut conn, message_type::SEARCH_CLEAR_HISTORY, serde_json::Value::Null).is_err() {
                        conn = None;
                    }
                }
            }
        }
    }
}

fn connection(conn: &mut Option<std::fs::File>) -> std::io::Result<&mut std::fs::File> {
    if conn.is_none() {
        *conn = Some(groveshell_ipc::pipe::connect("groveshell-search").map_err(std::io::Error::other)?);
    }
    conn.as_mut().ok_or_else(|| std::io::Error::other("no connection"))
}

fn tell(conn: &mut Option<std::fs::File>, kind: &str, payload: serde_json::Value) -> std::io::Result<()> {
    let c = connection(conn)?;
    write_envelope(c, &Envelope::new(SENDER_NAME, kind, payload)).map_err(std::io::Error::other)
}

fn ask(conn: &mut Option<std::fs::File>, text: &str, id: u64, limit: usize) -> std::io::Result<(StatusPayload, ResultsPayload)> {
    let c = connection(conn)?;
    let io = |e| std::io::Error::other(format!("{e:?}"));
    write_envelope(c, &Envelope::new(SENDER_NAME, message_type::SEARCH_STATUS, serde_json::Value::Null)).map_err(io)?;
    let status: StatusPayload = serde_json::from_value(read_envelope(c).map_err(io)?.payload).map_err(std::io::Error::other)?;
    let query = serde_json::to_value(QueryPayload { id, text: text.to_string(), limit }).map_err(std::io::Error::other)?;
    write_envelope(c, &Envelope::new(SENDER_NAME, message_type::SEARCH_QUERY, query)).map_err(io)?;
    let results: ResultsPayload = serde_json::from_value(read_envelope(c).map_err(io)?.payload).map_err(std::io::Error::other)?;
    Ok((status, results))
}

/// Handles a `WM_SEARCH_FILES` on the overview window.
pub(crate) fn on_message(lparam: LPARAM) {
    // SAFETY: `lparam` carries a `Box<Reply>` posted by `post`, received
    // exactly once.
    let reply = unsafe { Box::from_raw(lparam.0 as *mut Reply) };
    let Reply { monitor, id, total, rows, state: status } = *reply;
    let changed = super::super::state::STATE.with(|s| {
        let mut state = s.borrow_mut();
        let ov = state.as_mut()?.overviews.get_mut(&monitor)?;
        let search = &mut ov.search;
        if !search.is_active() {
            return None;
        }
        if !apply_results(search, id, total, rows, status) {
            return None;
        }
        LAST_STATUS.with(|l| l.set(Some(status)));
        Some(())
    });
    if changed.is_some() {
        super::keep_selection_visible(&monitor);
        super::super::overview::repaint_chrome(&monitor);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::imp::search::sections::{FilesState, SearchState};
    use groveshell_search_core::protocol::{FileRow, SearchState as Service};
    use groveshell_search_core::rank::Kind;

    fn row(path: &str, is_dir: bool, score: f32) -> FileRow {
        FileRow { path: path.into(), name: path.rsplit('\\').next().unwrap().into(), is_dir, score }
    }

    #[test]
    fn rows_become_file_hits_with_their_folder_as_subtitle() {
        let hits = rows_to_hits(vec![row(r"D:\Work\Q3 report.docx", false, 30.0), row(r"D:\Work\reports", true, 20.0)]);
        assert_eq!(hits[0].title, "Q3 report.docx");
        assert_eq!(hits[0].subtitle, r"D:\Work");
        assert_eq!(hits[0].kind, Kind::File);
        assert_eq!(hits[1].kind, Kind::Folder);
        assert!(matches!(&hits[0].target, crate::imp::search::Target::File(p) if p.to_string_lossy() == r"D:\Work\Q3 report.docx"));
    }

    #[test]
    fn editing_or_reopening_search_cannot_activate_a_previous_file() {
        let mut state = SearchState { query: "old".into(), ..SearchState::default() };
        state.begin_query(Vec::new(), FilesState::Pending);
        let id = state.file_query_id;
        assert!(apply_results(&mut state, id, 1, vec![row(r"C:\old.txt", false, 40.1)], FilesState::Ready));
        assert!(state.selected_row().is_some());
        state.query = "docker".into();
        state.begin_query(Vec::new(), FilesState::Pending);
        assert!(state.selected_row().is_none());
        let mut reopened = SearchState { query: "desktop".into(), ..SearchState::default() };
        reopened.begin_query(Vec::new(), FilesState::Pending);
        assert!(!apply_results(&mut reopened, id, 0, vec![], FilesState::Off));
        assert!(!apply_results(&mut reopened, id, 1, vec![row(r"C:\old.txt", false, 40.1)], FilesState::Ready));
        assert_eq!(reopened.sections.files_state, FilesState::Pending);
        assert!(reopened.selected_row().is_none());
    }

    #[test]
    fn a_stale_reply_is_ignored() {
        let mut state = SearchState { query: "q".into(), file_query_id: 5, ..SearchState::default() };
        assert!(!apply_results(&mut state, 4, 10, vec![row(r"C:\old.txt", false, 9.0)], FilesState::Ready));
        assert!(state.files.is_empty());
        assert!(apply_results(&mut state, 5, 1, vec![row(r"C:\new.txt", false, 9.0)], FilesState::Ready));
        assert_eq!(state.files[0].title, "new.txt");
        assert_eq!(state.sections.files_state, FilesState::Ready);
        assert_eq!(state.sections.files_total, 1);
    }

    #[test]
    fn a_status_answer_keeps_its_row_when_no_files_come_back() {
        // The worker sends the status and the (empty) results together;
        // the results must not erase "Turn on file search".
        let mut state = SearchState { query: "q".into(), file_query_id: 3, ..SearchState::default() };
        assert!(apply_results(&mut state, 3, 0, vec![], FilesState::Off));
        assert_eq!(state.rows(), vec![crate::imp::search::sections::RowRef::FilesStatus]);
        assert!(apply_results(&mut state, 3, 0, vec![], FilesState::NeedsInstalledCopy));
        assert_eq!(state.sections.files_state, FilesState::NeedsInstalledCopy);
    }

    #[test]
    fn in_show_all_the_whole_list_is_kept() {
        let mut state = SearchState { query: "q".into(), file_query_id: 1, show_all: true, ..SearchState::default() };
        let rows: Vec<FileRow> = (0..40).map(|i| row(&format!(r"C:\f{i}.txt"), false, 40.0 - i as f32)).collect();
        assert!(apply_results(&mut state, 1, 900, rows, FilesState::Ready));
        assert_eq!(state.all_files.len(), 40);
        assert!(state.files.len() <= GROUPED_LIMIT);
        assert!(apply_results(&mut state, 1, 0, vec![], FilesState::Off));
        assert!(!state.show_all);
        assert_eq!(state.rows(), vec![crate::imp::search::sections::RowRef::FilesStatus]);
    }

    #[test]
    fn the_full_list_pages_up_to_a_cap() {
        // Each page re-asks for every row so far; past a couple of thousand
        // the answer would outgrow an IPC frame and the list would break.
        assert_eq!(next_page_limit(6, 2_418), Some(PAGE + 6));
        assert_eq!(next_page_limit(MAX_LISTED - 100, 1_000_000), Some(MAX_LISTED));
        assert_eq!(next_page_limit(MAX_LISTED, 1_000_000), None);
        assert_eq!(next_page_limit(40, 40), None);
        assert!(MAX_LISTED * 400 < 1024 * 1024, "a full list must fit a frame at 400 bytes a row");
    }

    #[test]
    fn service_states_map_to_what_the_panel_shows() {
        assert_eq!(map_state(Service::Ready), FilesState::Ready);
        assert_eq!(map_state(Service::Indexing), FilesState::Ready);
        assert_eq!(map_state(Service::ServiceMissing), FilesState::Off);
        assert_eq!(map_state(Service::NeedsInstalledCopy), FilesState::NeedsInstalledCopy);
        assert_eq!(map_state(Service::NeedsUpdate), FilesState::NeedsUpdate);
    }

    #[test]
    fn the_update_state_has_its_own_row_text() {
        assert_eq!(crate::imp::search::panel::status_text(FilesState::NeedsUpdate), "File search needs updating — open Settings");
    }
}
