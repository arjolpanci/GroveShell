//! Answering the UI over the `groveshell-search` pipe.
//!
//! Each connection reads envelopes on its own thread into a queue; the
//! answering side always takes the newest query and drops older ones still
//! waiting, so a fast typist's stale keystrokes are never answered after
//! the query that replaced them.

use std::path::{Path, PathBuf};
use std::sync::mpsc;
use std::sync::{Arc, Mutex};

use groveshell_ipc::framing::{read_envelope, write_envelope};
use groveshell_ipc::{message_type, Envelope};
use groveshell_search_core::index::{search, Exclusions, VolumeIndex};
use groveshell_search_core::protocol::{FileRow, OpenedPayload, QueryPayload, ResultsPayload};
use groveshell_search_core::query::{fold, Query};
use groveshell_search_core::rank::UsageHistory;

use crate::sync::Shared;

const PIPE_NAME: &str = "groveshell-search";
const SENDER: &str = "groveshell-search";

pub fn now_secs() -> u64 {
    std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_secs()).unwrap_or(0)
}

/// Where opened files are remembered.
pub fn usage_path() -> Option<PathBuf> {
    groveshell_common::paths::data_dir().ok().map(|d| d.join("search-usage-files.json"))
}

/// The current user's exclusions: other profiles under the folder that
/// holds this user's profile.
fn exclusions() -> Exclusions {
    let profile = std::env::var("USERPROFILE").map(|p| fold(&p)).unwrap_or_default();
    let users_dir = Path::new(&profile).parent().map(|p| p.to_string_lossy().into_owned()).unwrap_or_default();
    Exclusions { current_user_profile: profile, users_dir }
}

/// Answers one envelope. `None` when nothing is sent back: the message
/// needs no reply, or it was malformed.
pub fn handle(shared: &Shared, usage: &Mutex<UsageHistory>, usage_file: Option<&Path>, env: Envelope) -> Option<Envelope> {
    match env.message_type.as_str() {
        message_type::SEARCH_QUERY => {
            let q: QueryPayload = serde_json::from_value(env.payload).ok()?;
            let volumes = shared.volumes.read().ok()?;
            let refs: Vec<&VolumeIndex> = volumes.iter().map(|v| &v.index).collect();
            let history = usage.lock().ok()?;
            let (hits, total) = search(&refs, &Query::parse(&q.text), &exclusions(), &history, now_secs(), q.limit.min(5_000));
            let rows = hits.into_iter().map(|h| FileRow { path: h.path, name: h.name, is_dir: h.is_dir, score: h.score }).collect();
            let payload = serde_json::to_value(ResultsPayload { id: q.id, total, rows }).ok()?;
            Some(Envelope::new(SENDER, message_type::SEARCH_RESULTS, payload))
        }
        message_type::SEARCH_STATUS => {
            let payload = serde_json::to_value(shared.status()).ok()?;
            Some(Envelope::new(SENDER, message_type::SEARCH_STATUS_REPLY, payload))
        }
        message_type::SEARCH_OPENED => {
            let opened: OpenedPayload = serde_json::from_value(env.payload).ok()?;
            let mut history = usage.lock().ok()?;
            history.record(&format!("file:{}", fold(&opened.path)), now_secs());
            if let Some(file) = usage_file {
                if let Err(e) = history.save(file) {
                    tracing::warn!(error = %e, "could not save file usage");
                }
            }
            None
        }
        message_type::SEARCH_SHUTDOWN => {
            tracing::info!("asked to shut down");
            crate::imp::save_snapshot(shared);
            std::process::exit(0);
        }
        message_type::SEARCH_CLEAR_HISTORY => {
            let mut history = usage.lock().ok()?;
            history.clear();
            if let Some(file) = usage_file {
                let _ = std::fs::remove_file(file);
            }
            None
        }
        _ => None,
    }
}

/// Serves the UI forever, one thread per connection.
pub fn serve(shared: Arc<Shared>) {
    let file = usage_path();
    let usage = Arc::new(Mutex::new(file.as_deref().map(UsageHistory::load).unwrap_or_default()));
    loop {
        let conn = match groveshell_ipc::pipe::bind_and_accept(PIPE_NAME) {
            Ok(c) => c,
            Err(e) => {
                tracing::warn!(error = ?e, "search pipe accept failed");
                std::thread::sleep(std::time::Duration::from_secs(1));
                continue;
            }
        };
        let (shared, usage, file) = (shared.clone(), usage.clone(), file.clone());
        std::thread::Builder::new()
            .name("search-client".into())
            .spawn(move || serve_client(conn, &shared, &usage, file.as_deref()))
            .ok();
    }
}

fn serve_client(conn: std::fs::File, shared: &Shared, usage: &Mutex<UsageHistory>, file: Option<&Path>) {
    let Ok(mut reader) = conn.try_clone() else { return };
    let mut writer = conn;
    let (tx, rx) = mpsc::channel::<Envelope>();
    std::thread::spawn(move || {
        while let Ok(env) = read_envelope(&mut reader) {
            if tx.send(env).is_err() {
                break;
            }
        }
    });
    while let Ok(first) = rx.recv() {
        // Take everything already waiting; of several queries, only the
        // newest is answered.
        let mut batch = vec![first];
        batch.extend(rx.try_iter());
        let newest_query = batch.iter().rposition(|e| e.message_type == message_type::SEARCH_QUERY);
        for (i, env) in batch.into_iter().enumerate() {
            if env.message_type == message_type::SEARCH_QUERY && Some(i) != newest_query {
                continue;
            }
            if let Some(reply) = handle(shared, usage, file, env) {
                if write_envelope(&mut writer, &reply).is_err() {
                    return;
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::sync::{Shared, Volume};
    use groveshell_ipc::{message_type, Envelope};
    use groveshell_search_core::index::{Entry, VolumeIndex};
    use groveshell_search_core::protocol::{OpenedPayload, QueryPayload, ResultsPayload, StatusPayload, VolumeStatus};
    use groveshell_search_core::rank::UsageHistory;
    use groveshell_search_core::snapshot::VolumeState;
    use std::sync::Mutex;

    fn shared() -> Shared {
        let mut index = VolumeIndex::new(5, r"D:\".into());
        index.upsert(Entry { frn: 10, parent: 5, name: "Work".into(), attributes: 0x10 });
        for (i, name) in ["q3 report.docx", "q3 notes.txt", "budget.xlsx"].iter().enumerate() {
            index.upsert(Entry { frn: 20 + i as u64, parent: 10, name: (*name).into(), attributes: 0 });
        }
        Shared::new(vec![Volume {
            state: VolumeState { volume_guid: "v".into(), journal_id: 1, next_usn: 1 },
            index,
            status: VolumeStatus::Ready { entries: 4 },
            fallback: false,
        }])
    }

    fn query(text: &str, limit: usize) -> Envelope {
        Envelope::new("test", message_type::SEARCH_QUERY, serde_json::to_value(QueryPayload { id: 7, text: text.into(), limit }).unwrap())
    }

    fn results(reply: Option<Envelope>) -> ResultsPayload {
        let reply = reply.expect("a reply");
        assert_eq!(reply.message_type, message_type::SEARCH_RESULTS);
        serde_json::from_value(reply.payload).unwrap()
    }

    #[test]
    fn a_query_returns_rows_and_the_total() {
        let usage = Mutex::new(UsageHistory::default());
        let r = results(handle(&shared(), &usage, None, query("q3", 10)));
        assert_eq!((r.id, r.total, r.rows.len()), (7, 2, 2));
        assert!(r.rows.iter().all(|row| row.path.starts_with(r"D:\Work\")));
    }

    #[test]
    fn the_limit_is_honoured() {
        let usage = Mutex::new(UsageHistory::default());
        let r = results(handle(&shared(), &usage, None, query("q3", 1)));
        assert_eq!((r.total, r.rows.len()), (2, 1));
    }

    #[test]
    fn status_mirrors_the_shared_state() {
        let usage = Mutex::new(UsageHistory::default());
        let reply = handle(&shared(), &usage, None, Envelope::new("test", message_type::SEARCH_STATUS, serde_json::Value::Null)).unwrap();
        assert_eq!(reply.message_type, message_type::SEARCH_STATUS_REPLY);
        let status: StatusPayload = serde_json::from_value(reply.payload).unwrap();
        assert_eq!(status, shared().status());
    }

    #[test]
    fn an_opened_file_ranks_higher_next_time() {
        let s = shared();
        let usage = Mutex::new(UsageHistory::default());
        let first = results(handle(&s, &usage, None, query("q3", 10)));
        let other = first.rows.iter().find(|r| r.path != first.rows[0].path).unwrap().path.clone();
        let opened = Envelope::new("test", message_type::SEARCH_OPENED, serde_json::to_value(OpenedPayload { path: other.clone() }).unwrap());
        assert!(handle(&s, &usage, None, opened).is_none());
        let again = results(handle(&s, &usage, None, query("q3", 10)));
        assert_eq!(again.rows[0].path, other);
    }

    #[test]
    fn clearing_history_forgets_opened_files() {
        let s = shared();
        let usage = Mutex::new(UsageHistory::default());
        let opened = Envelope::new("test", message_type::SEARCH_OPENED, serde_json::to_value(OpenedPayload { path: r"D:\Work\q3 notes.txt".into() }).unwrap());
        handle(&s, &usage, None, opened);
        handle(&s, &usage, None, Envelope::new("test", message_type::SEARCH_CLEAR_HISTORY, serde_json::Value::Null));
        assert_eq!(usage.lock().unwrap().boost(r"file:d:\work\q3 notes.txt", super::now_secs()), 0.0);
    }

    #[test]
    fn garbage_payloads_get_no_reply_and_no_panic() {
        let usage = Mutex::new(UsageHistory::default());
        assert!(handle(&shared(), &usage, None, Envelope::new("test", message_type::SEARCH_QUERY, serde_json::json!({"nope": 1}))).is_none());
        assert!(handle(&shared(), &usage, None, Envelope::new("test", "something.else", serde_json::Value::Null)).is_none());
    }
}
