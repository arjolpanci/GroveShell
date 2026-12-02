//! Decoding USN records, the shape both MFT enumeration and the change
//! journal hand back.
//!
//! Parsed by hand from bytes rather than by casting to the Win32 structs:
//! the buffer is only as trustworthy as the driver that filled it, and a
//! record whose lengths don't fit is skipped instead of read past.

use groveshell_search_core::index::Entry;
use groveshell_search_core::journal::JournalRecord;

#[cfg(test)]
pub const USN_REASON_CLOSE: u32 = 0x8000_0000;
#[cfg(test)]
pub const USN_REASON_DATA_EXTEND: u32 = 0x0000_0002;
#[cfg(test)]
pub const USN_REASON_FILE_CREATE: u32 = 0x0000_0100;
pub const USN_REASON_FILE_DELETE: u32 = 0x0000_0200;
pub const USN_REASON_RENAME_OLD_NAME: u32 = 0x0000_1000;
pub const USN_REASON_RENAME_NEW_NAME: u32 = 0x0000_2000;
#[cfg(test)]
pub const USN_REASON_BASIC_INFO_CHANGE: u32 = 0x0000_8000;

/// NTFS file reference numbers carry a 16-bit sequence number in their
/// top bits, which changes when a record is reused. Children store their
/// parent's reference with whatever sequence it had then, so both sides
/// are cut to the 48-bit record number to keep them matching.
const RECORD_NUMBER_MASK: u64 = 0x0000_FFFF_FFFF_FFFF;

fn u16_at(b: &[u8], at: usize) -> Option<u16> {
    Some(u16::from_le_bytes(b.get(at..at + 2)?.try_into().ok()?))
}
fn u32_at(b: &[u8], at: usize) -> Option<u32> {
    Some(u32::from_le_bytes(b.get(at..at + 4)?.try_into().ok()?))
}
fn u64_at(b: &[u8], at: usize) -> Option<u64> {
    Some(u64::from_le_bytes(b.get(at..at + 8)?.try_into().ok()?))
}

/// Every well-formed record in `buf` as (USN, reason, entry). `buf` holds
/// only records: the leading 8-byte cursor the FSCTLs return is the
/// caller's to strip. Decoding stops at the first record whose length is
/// zero or runs past the buffer.
pub fn parse_records(buf: &[u8]) -> Vec<(i64, u32, Entry)> {
    let mut out = Vec::new();
    let mut at = 0usize;
    while at + 8 <= buf.len() {
        let Some(len) = u32_at(buf, at).map(|l| l as usize) else { break };
        if len < 8 || at + len > buf.len() {
            break;
        }
        if let Some(record) = parse_one(&buf[at..at + len]) {
            out.push(record);
        }
        at += len;
    }
    out
}

fn parse_one(r: &[u8]) -> Option<(i64, u32, Entry)> {
    let (frn, parent, usn, reason, attributes, name_len, name_off) = match u16_at(r, 4)? {
        2 => (u64_at(r, 8)?, u64_at(r, 16)?, u64_at(r, 24)? as i64, u32_at(r, 40)?, u32_at(r, 52)?, u16_at(r, 56)?, u16_at(r, 58)?),
        // FILE_ID_128: the low 64 bits hold the NTFS reference.
        3 => (u64_at(r, 8)?, u64_at(r, 24)?, u64_at(r, 40)? as i64, u32_at(r, 56)?, u32_at(r, 68)?, u16_at(r, 72)?, u16_at(r, 74)?),
        _ => return None,
    };
    let name_bytes = r.get(name_off as usize..name_off as usize + name_len as usize)?;
    let units: Vec<u16> = name_bytes.chunks_exact(2).map(|c| u16::from_le_bytes([c[0], c[1]])).collect();
    let name = String::from_utf16_lossy(&units);
    Some((
        usn,
        reason,
        Entry { frn: frn & RECORD_NUMBER_MASK, parent: parent & RECORD_NUMBER_MASK, name, attributes },
    ))
}

/// The index change a journal record stands for, if any. A delete wins
/// over everything else in the same record, and a record that is only the
/// old name of a rename changes nothing (its new-name record follows).
///
/// Every other record upserts, data-only changes included. The MFT
/// enumeration cannot include a file changed while it runs, so such a file
/// first reaches the index through whatever record its change produced;
/// upserting an entry that is already there is harmless.
pub fn to_journal(reason: u32, e: Entry) -> Option<JournalRecord> {
    if reason & USN_REASON_FILE_DELETE != 0 {
        return Some(JournalRecord::Delete { frn: e.frn });
    }
    if reason & USN_REASON_RENAME_OLD_NAME != 0 && reason & USN_REASON_RENAME_NEW_NAME == 0 {
        return None;
    }
    Some(JournalRecord::Upsert(e))
}

#[cfg(test)]
mod tests {
    use super::*;
    use groveshell_search_core::journal::JournalRecord;

    /// A `USN_RECORD_V2` as NTFS lays it out.
    fn v2(frn: u64, parent: u64, usn: i64, reason: u32, attributes: u32, name: &str) -> Vec<u8> {
        let name: Vec<u8> = name.encode_utf16().flat_map(u16::to_le_bytes).collect();
        let len = (60 + name.len()).div_ceil(8) * 8;
        let mut b = vec![0u8; len];
        b[0..4].copy_from_slice(&(len as u32).to_le_bytes());
        b[4..6].copy_from_slice(&2u16.to_le_bytes());
        b[8..16].copy_from_slice(&frn.to_le_bytes());
        b[16..24].copy_from_slice(&parent.to_le_bytes());
        b[24..32].copy_from_slice(&usn.to_le_bytes());
        b[40..44].copy_from_slice(&reason.to_le_bytes());
        b[52..56].copy_from_slice(&attributes.to_le_bytes());
        b[56..58].copy_from_slice(&(name.len() as u16).to_le_bytes());
        b[58..60].copy_from_slice(&60u16.to_le_bytes());
        b[60..60 + name.len()].copy_from_slice(&name);
        b
    }

    /// A `USN_RECORD_V3` (128-bit file ids).
    fn v3(frn: u64, parent: u64, usn: i64, reason: u32, name: &str) -> Vec<u8> {
        let name: Vec<u8> = name.encode_utf16().flat_map(u16::to_le_bytes).collect();
        let len = (76 + name.len()).div_ceil(8) * 8;
        let mut b = vec![0u8; len];
        b[0..4].copy_from_slice(&(len as u32).to_le_bytes());
        b[4..6].copy_from_slice(&3u16.to_le_bytes());
        b[8..16].copy_from_slice(&frn.to_le_bytes());
        b[24..32].copy_from_slice(&parent.to_le_bytes());
        b[40..48].copy_from_slice(&usn.to_le_bytes());
        b[56..60].copy_from_slice(&reason.to_le_bytes());
        b[72..74].copy_from_slice(&(name.len() as u16).to_le_bytes());
        b[74..76].copy_from_slice(&76u16.to_le_bytes());
        b[76..76 + name.len()].copy_from_slice(&name);
        b
    }

    #[test]
    fn a_v2_record_decodes_with_sequence_numbers_masked() {
        let buf = v2(0x0001_0000_0000_0020, 0x0005_0000_0000_0005, 77, USN_REASON_FILE_CREATE, 0x20, "a.txt");
        let records = parse_records(&buf);
        assert_eq!(records.len(), 1);
        let (usn, reason, e) = &records[0];
        assert_eq!((*usn, *reason), (77, USN_REASON_FILE_CREATE));
        assert_eq!((e.frn, e.parent, e.name.as_str(), e.attributes), (0x20, 5, "a.txt", 0x20));
    }

    #[test]
    fn a_v3_record_decodes() {
        let records = parse_records(&v3(0x0002_0000_0000_0030, 5, 9, USN_REASON_FILE_DELETE, "été.md"));
        assert_eq!(records.len(), 1);
        assert_eq!((records[0].2.frn, records[0].2.name.as_str()), (0x30, "été.md"));
    }

    #[test]
    fn consecutive_records_all_decode() {
        let mut buf = v2(40, 5, 1, USN_REASON_FILE_CREATE, 0, "one");
        buf.extend(v2(41, 5, 2, USN_REASON_FILE_CREATE, 0, "two"));
        let names: Vec<String> = parse_records(&buf).into_iter().map(|r| r.2.name).collect();
        assert_eq!(names, vec!["one", "two"]);
    }

    #[test]
    fn a_record_longer_than_the_buffer_is_skipped() {
        let mut buf = v2(40, 5, 1, USN_REASON_FILE_CREATE, 0, "one");
        buf[0..4].copy_from_slice(&10_000u32.to_le_bytes());
        assert!(parse_records(&buf).is_empty());
        assert!(parse_records(&buf[..30]).is_empty());
        let mut zero = v2(40, 5, 1, 0, 0, "x");
        zero[0..4].copy_from_slice(&0u32.to_le_bytes());
        assert!(parse_records(&zero).is_empty());
    }

    #[test]
    fn a_name_pointing_outside_its_record_is_skipped() {
        let mut buf = v2(40, 5, 1, USN_REASON_FILE_CREATE, 0, "one");
        buf[58..60].copy_from_slice(&500u16.to_le_bytes());
        assert!(parse_records(&buf).is_empty());
    }

    #[test]
    fn reasons_map_to_index_changes() {
        let e = || groveshell_search_core::index::Entry { frn: 9, parent: 5, name: "x".into(), attributes: 0 };
        assert!(matches!(to_journal(USN_REASON_FILE_CREATE, e()), Some(JournalRecord::Upsert(_))));
        assert!(matches!(to_journal(USN_REASON_RENAME_NEW_NAME, e()), Some(JournalRecord::Upsert(_))));
        assert!(matches!(to_journal(USN_REASON_BASIC_INFO_CHANGE, e()), Some(JournalRecord::Upsert(_))));
        assert_eq!(to_journal(USN_REASON_FILE_DELETE, e()), Some(JournalRecord::Delete { frn: 9 }));
        assert_eq!(to_journal(USN_REASON_FILE_CREATE | USN_REASON_FILE_DELETE, e()), Some(JournalRecord::Delete { frn: 9 }));
        assert_eq!(to_journal(USN_REASON_RENAME_OLD_NAME, e()), None);
        // A file written while the MFT was being enumerated is left out of
        // the enumeration; its later data-only records must still add it.
        assert!(matches!(to_journal(USN_REASON_DATA_EXTEND, e()), Some(JournalRecord::Upsert(_))));
        assert!(matches!(to_journal(USN_REASON_DATA_EXTEND | USN_REASON_CLOSE, e()), Some(JournalRecord::Upsert(_))));
    }
}
