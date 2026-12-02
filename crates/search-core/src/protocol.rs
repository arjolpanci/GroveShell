//! What crosses process boundaries: the indexer service's protocol, and
//! the payloads the UI and `groveshell-search` exchange in `crates/ipc`
//! envelopes.
//!
//! The service speaks length-prefixed frames (`u32` little-endian length,
//! then the payload). Requests and the small responses are JSON; bulk
//! journal records are a compact binary layout, since a full volume is
//! millions of them. Every frame is bounded, and every name is checked
//! against NTFS's own limit, so a misbehaving peer cannot make the other
//! side allocate without bound.

use std::io::{self, Read, Write};

use serde::{Deserialize, Serialize};

use crate::index::Entry;
use crate::journal::JournalRecord;

/// Bumped whenever the service protocol changes; carried by every
/// response so the search process can tell an out-of-date service.
pub const INDEXER_PROTOCOL_VERSION: u32 = 1;

/// Largest frame either side accepts.
pub const MAX_FRAME: usize = 64 * 1024 * 1024;
/// NTFS's limit on a file name, in UTF-16 units.
const MAX_NAME_UNITS: usize = 32_767;

const TAG_JSON: u8 = 0;
const TAG_RECORDS: u8 = 1;
const RECORD_UPSERT: u8 = 0;
const RECORD_DELETE: u8 = 1;

/// One NTFS volume the service can read.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct VolumeInfo {
    pub volume_guid: String,
    pub mounts: Vec<String>,
    pub root_frn: u64,
    pub journal_id: u64,
    pub next_usn: i64,
}

/// Everything a client may ask the service.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum IndexerRequest {
    Volumes,
    Enumerate { volume_guid: String },
    Tail { volume_guid: String, journal_id: u64, from_usn: i64 },
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum IndexerResponse {
    Volumes { version: u32, volumes: Vec<VolumeInfo> },
    Records { version: u32, volume_guid: String, records: Vec<JournalRecord>, next_usn: i64 },
    EnumerateDone { version: u32, volume_guid: String, journal_id: u64, next_usn: i64 },
    JournalReset { version: u32, volume_guid: String },
    Error { version: u32, message: String },
}

impl IndexerResponse {
    pub fn version(&self) -> u32 {
        match self {
            Self::Volumes { version, .. }
            | Self::Records { version, .. }
            | Self::EnumerateDone { version, .. }
            | Self::JournalReset { version, .. }
            | Self::Error { version, .. } => *version,
        }
    }
}

/// The JSON-encoded responses (everything but `Records`).
#[derive(Serialize, Deserialize)]
enum JsonResponse {
    Volumes { version: u32, volumes: Vec<VolumeInfo> },
    EnumerateDone { version: u32, volume_guid: String, journal_id: u64, next_usn: i64 },
    JournalReset { version: u32, volume_guid: String },
    Error { version: u32, message: String },
}

pub fn write_frame(w: &mut impl Write, msg: &IndexerResponse) -> io::Result<()> {
    let mut payload = Vec::new();
    let json = match msg.clone() {
        IndexerResponse::Records { version, volume_guid, records, next_usn } => {
            payload.push(TAG_RECORDS);
            payload.extend_from_slice(&version.to_le_bytes());
            put_str(&mut payload, &volume_guid)?;
            payload.extend_from_slice(&next_usn.to_le_bytes());
            payload.extend_from_slice(&(records.len() as u32).to_le_bytes());
            for record in &records {
                match record {
                    JournalRecord::Upsert(e) => {
                        if e.name.encode_utf16().count() > MAX_NAME_UNITS {
                            return Err(invalid("name longer than NTFS allows"));
                        }
                        payload.push(RECORD_UPSERT);
                        payload.extend_from_slice(&e.frn.to_le_bytes());
                        payload.extend_from_slice(&e.parent.to_le_bytes());
                        payload.extend_from_slice(&e.attributes.to_le_bytes());
                        payload.extend_from_slice(&(e.name.len() as u32).to_le_bytes());
                        payload.extend_from_slice(e.name.as_bytes());
                    }
                    JournalRecord::Delete { frn } => {
                        payload.push(RECORD_DELETE);
                        payload.extend_from_slice(&frn.to_le_bytes());
                    }
                }
            }
            None
        }
        IndexerResponse::Volumes { version, volumes } => Some(JsonResponse::Volumes { version, volumes }),
        IndexerResponse::EnumerateDone { version, volume_guid, journal_id, next_usn } => {
            Some(JsonResponse::EnumerateDone { version, volume_guid, journal_id, next_usn })
        }
        IndexerResponse::JournalReset { version, volume_guid } => Some(JsonResponse::JournalReset { version, volume_guid }),
        IndexerResponse::Error { version, message } => Some(JsonResponse::Error { version, message }),
    };
    if let Some(json) = json {
        payload.push(TAG_JSON);
        serde_json::to_writer(&mut payload, &json).map_err(io::Error::other)?;
    }
    write_payload(w, &payload)
}

pub fn read_frame(r: &mut impl Read) -> io::Result<IndexerResponse> {
    let payload = read_payload(r)?;
    let (&tag, body) = payload.split_first().ok_or_else(|| invalid("empty frame"))?;
    match tag {
        TAG_JSON => Ok(match serde_json::from_slice::<JsonResponse>(body).map_err(|e| invalid(&e.to_string()))? {
            JsonResponse::Volumes { version, volumes } => IndexerResponse::Volumes { version, volumes },
            JsonResponse::EnumerateDone { version, volume_guid, journal_id, next_usn } => {
                IndexerResponse::EnumerateDone { version, volume_guid, journal_id, next_usn }
            }
            JsonResponse::JournalReset { version, volume_guid } => IndexerResponse::JournalReset { version, volume_guid },
            JsonResponse::Error { version, message } => IndexerResponse::Error { version, message },
        }),
        TAG_RECORDS => {
            let mut c = Cursor(body);
            let version = c.u32()?;
            let volume_guid = c.str()?;
            let next_usn = c.u64()? as i64;
            let count = c.u32()? as usize;
            // Each record is at least nine bytes, which bounds a lying count.
            if count > body.len() / 9 {
                return Err(invalid("record count larger than the frame"));
            }
            let mut records = Vec::with_capacity(count);
            for _ in 0..count {
                records.push(match c.u8()? {
                    RECORD_UPSERT => {
                        let frn = c.u64()?;
                        let parent = c.u64()?;
                        let attributes = c.u32()?;
                        let name = c.str()?;
                        if name.encode_utf16().count() > MAX_NAME_UNITS {
                            return Err(invalid("name longer than NTFS allows"));
                        }
                        JournalRecord::Upsert(Entry { frn, parent, name, attributes })
                    }
                    RECORD_DELETE => JournalRecord::Delete { frn: c.u64()? },
                    _ => return Err(invalid("unknown record kind")),
                });
            }
            Ok(IndexerResponse::Records { version, volume_guid, records, next_usn })
        }
        _ => Err(invalid("unknown frame kind")),
    }
}

pub fn write_request(w: &mut impl Write, req: &IndexerRequest) -> io::Result<()> {
    write_payload(w, &serde_json::to_vec(req).map_err(io::Error::other)?)
}

pub fn read_request(r: &mut impl Read) -> io::Result<IndexerRequest> {
    let payload = read_payload(r)?;
    serde_json::from_slice(&payload).map_err(|e| invalid(&e.to_string()))
}

fn write_payload(w: &mut impl Write, payload: &[u8]) -> io::Result<()> {
    if payload.len() > MAX_FRAME {
        return Err(invalid("frame too large"));
    }
    w.write_all(&(payload.len() as u32).to_le_bytes())?;
    w.write_all(payload)?;
    w.flush()
}

fn read_payload(r: &mut impl Read) -> io::Result<Vec<u8>> {
    let mut len = [0u8; 4];
    r.read_exact(&mut len)?;
    let len = u32::from_le_bytes(len) as usize;
    if len > MAX_FRAME {
        return Err(invalid("frame too large"));
    }
    let mut payload = vec![0u8; len];
    r.read_exact(&mut payload)?;
    Ok(payload)
}

fn put_str(out: &mut Vec<u8>, s: &str) -> io::Result<()> {
    out.extend_from_slice(&(s.len() as u32).to_le_bytes());
    out.extend_from_slice(s.as_bytes());
    Ok(())
}

fn invalid(message: &str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, message.to_string())
}

/// Reads fixed-size fields off a byte slice, failing on a short read.
struct Cursor<'a>(&'a [u8]);

impl Cursor<'_> {
    fn take(&mut self, n: usize) -> io::Result<&[u8]> {
        if self.0.len() < n {
            return Err(invalid("frame ends early"));
        }
        let (head, rest) = self.0.split_at(n);
        self.0 = rest;
        Ok(head)
    }
    fn u8(&mut self) -> io::Result<u8> {
        Ok(self.take(1)?[0])
    }
    fn u32(&mut self) -> io::Result<u32> {
        Ok(u32::from_le_bytes(self.take(4)?.try_into().unwrap_or_default()))
    }
    fn u64(&mut self) -> io::Result<u64> {
        Ok(u64::from_le_bytes(self.take(8)?.try_into().unwrap_or_default()))
    }
    fn str(&mut self) -> io::Result<String> {
        let len = self.u32()? as usize;
        String::from_utf8(self.take(len)?.to_vec()).map_err(|_| invalid("string is not UTF-8"))
    }
}

/// `search.query`: find files for `text`, at most `limit` rows. A newer
/// `id` supersedes older ones.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct QueryPayload {
    pub id: u64,
    pub text: String,
    pub limit: usize,
}

/// `search.results`: the best rows for query `id`, and how many matched.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct ResultsPayload {
    pub id: u64,
    pub total: usize,
    pub rows: Vec<FileRow>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct FileRow {
    pub path: String,
    pub name: String,
    pub is_dir: bool,
    /// The row's score on the same scale the UI ranks apps and settings
    /// by, so the best match can be chosen across all of them.
    pub score: f32,
}

/// `search.status_reply`: whether file search works, and per volume.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct StatusPayload {
    pub state: SearchState,
    pub volumes: Vec<(String, VolumeStatus)>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum SearchState {
    Ready,
    Indexing,
    /// The indexer service is not installed or not running.
    ServiceMissing,
    /// The service only answers the installed copy of `groveshell-search`.
    NeedsInstalledCopy,
    /// The service speaks another protocol version.
    NeedsUpdate,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum VolumeStatus {
    Indexing { done: usize },
    Ready { entries: usize },
    /// A non-NTFS drive, crawled and watched without the service.
    Fallback,
}

/// `search.opened`: the user opened this file; rank it higher next time.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct OpenedPayload {
    pub path: String,
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::index::Entry;
    use crate::journal::JournalRecord;

    fn round_trip(msg: &IndexerResponse) -> IndexerResponse {
        let mut bytes = Vec::new();
        write_frame(&mut bytes, msg).unwrap();
        read_frame(&mut bytes.as_slice()).unwrap()
    }

    fn volume() -> VolumeInfo {
        VolumeInfo {
            volume_guid: r"\\?\Volume{1234}\".into(),
            mounts: vec![r"C:\".into()],
            root_frn: 5,
            journal_id: 77,
            next_usn: 123_456,
        }
    }

    #[test]
    fn every_response_round_trips() {
        let msgs = vec![
            IndexerResponse::Volumes { version: INDEXER_PROTOCOL_VERSION, volumes: vec![volume()] },
            IndexerResponse::Records {
                version: INDEXER_PROTOCOL_VERSION,
                volume_guid: "v".into(),
                records: vec![
                    JournalRecord::Upsert(Entry { frn: 9, parent: 5, name: "été.txt".into(), attributes: 0x20 }),
                    JournalRecord::Delete { frn: 8 },
                ],
                next_usn: 99,
            },
            IndexerResponse::EnumerateDone { version: INDEXER_PROTOCOL_VERSION, volume_guid: "v".into(), journal_id: 7, next_usn: 99 },
            IndexerResponse::JournalReset { version: INDEXER_PROTOCOL_VERSION, volume_guid: "v".into() },
            IndexerResponse::Error { version: INDEXER_PROTOCOL_VERSION, message: "nope".into() },
        ];
        for m in &msgs {
            assert_eq!(&round_trip(m), m);
        }
    }

    #[test]
    fn a_large_records_frame_round_trips() {
        let records: Vec<JournalRecord> = (0..10_000u64)
            .map(|i| JournalRecord::Upsert(Entry { frn: 100 + i, parent: 5, name: format!("file {i}.txt"), attributes: 0 }))
            .collect();
        let msg = IndexerResponse::Records { version: INDEXER_PROTOCOL_VERSION, volume_guid: "v".into(), records, next_usn: 1 };
        assert_eq!(round_trip(&msg), msg);
    }

    #[test]
    fn version_is_readable_from_every_response() {
        let m = IndexerResponse::JournalReset { version: 3, volume_guid: "v".into() };
        assert_eq!(m.version(), 3);
    }

    #[test]
    fn oversized_frames_are_rejected() {
        let mut bytes = (100u32 * 1024 * 1024).to_le_bytes().to_vec();
        bytes.extend_from_slice(&[0; 16]);
        assert!(read_frame(&mut bytes.as_slice()).is_err());
    }

    #[test]
    fn overlong_names_are_rejected() {
        let name = "a".repeat(40_000);
        let msg = IndexerResponse::Records {
            version: INDEXER_PROTOCOL_VERSION,
            volume_guid: "v".into(),
            records: vec![JournalRecord::Upsert(Entry { frn: 9, parent: 5, name, attributes: 0 })],
            next_usn: 1,
        };
        let mut bytes = Vec::new();
        assert!(write_frame(&mut bytes, &msg).is_err() || read_frame(&mut bytes.as_slice()).is_err());
    }

    #[test]
    fn truncated_frames_are_errors() {
        let mut bytes = Vec::new();
        write_frame(&mut bytes, &IndexerResponse::Volumes { version: 1, volumes: vec![volume()] }).unwrap();
        assert!(read_frame(&mut &bytes[..bytes.len() - 3]).is_err());
    }

    #[test]
    fn requests_round_trip() {
        for req in [
            IndexerRequest::Volumes,
            IndexerRequest::Enumerate { volume_guid: "v".into() },
            IndexerRequest::Tail { volume_guid: "v".into(), journal_id: 7, from_usn: -5 },
        ] {
            let mut bytes = Vec::new();
            write_request(&mut bytes, &req).unwrap();
            assert_eq!(read_request(&mut bytes.as_slice()).unwrap(), req);
        }
    }

    #[test]
    fn ui_payloads_round_trip_as_json() {
        let q = QueryPayload { id: 4, text: "rep".into(), limit: 5 };
        assert_eq!(serde_json::from_value::<QueryPayload>(serde_json::to_value(&q).unwrap()).unwrap(), q);
        let r = ResultsPayload { id: 4, total: 9, rows: vec![FileRow { path: r"C:\a.txt".into(), name: "a.txt".into(), is_dir: false, score: 31.5 }] };
        assert_eq!(serde_json::from_value::<ResultsPayload>(serde_json::to_value(&r).unwrap()).unwrap(), r);
        let s = StatusPayload {
            state: SearchState::Indexing,
            volumes: vec![("C:".into(), VolumeStatus::Indexing { done: 10 }), ("E:".into(), VolumeStatus::Fallback)],
        };
        assert_eq!(serde_json::from_value::<StatusPayload>(serde_json::to_value(&s).unwrap()).unwrap(), s);
        let o = OpenedPayload { path: r"C:\a.txt".into() };
        assert_eq!(serde_json::from_value::<OpenedPayload>(serde_json::to_value(&o).unwrap()).unwrap(), o);
    }
}
