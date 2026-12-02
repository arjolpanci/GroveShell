//! Saving the index to disk and loading it back, so a restart does not
//! mean a full re-enumeration.
//!
//! Layout, little-endian: magic `GSIX`, `u32` version, `u32` volume
//! count, then per volume its [`VolumeState`], root FRN, mount, entry
//! count and entries. Strings are a `u32` (or, for names, `u16`) byte
//! length and UTF-8. The file is ours alone and trusted only as far as
//! not crashing on it: every length is bounded, and a truncated or
//! foreign file is an error the caller recovers from by re-indexing.

use std::io::{self, Read, Write};

use crate::index::{Entry, VolumeIndex};

/// Where a volume's index was up to: which journal, and the next USN to
/// read from it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct VolumeState {
    pub volume_guid: String,
    pub journal_id: u64,
    pub next_usn: i64,
}

pub const SNAPSHOT_VERSION: u32 = 1;
const MAGIC: &[u8; 4] = b"GSIX";
const MAX_VOLUMES: u32 = 64;
const MAX_STRING: u32 = 4096;
/// Entries are read one at a time, so this only stops a corrupt count
/// from looping for hours; it is far beyond any real volume.
const MAX_ENTRIES: u64 = 1 << 32;

pub fn write_snapshot(w: &mut impl Write, volumes: &[(VolumeState, &VolumeIndex)]) -> io::Result<()> {
    w.write_all(MAGIC)?;
    w.write_all(&SNAPSHOT_VERSION.to_le_bytes())?;
    w.write_all(&(volumes.len() as u32).to_le_bytes())?;
    for (state, index) in volumes {
        write_str(w, &state.volume_guid)?;
        w.write_all(&state.journal_id.to_le_bytes())?;
        w.write_all(&state.next_usn.to_le_bytes())?;
        w.write_all(&index.root_frn().to_le_bytes())?;
        write_str(w, index.mount())?;
        w.write_all(&(index.len() as u64).to_le_bytes())?;
        for e in index.entries() {
            w.write_all(&e.frn.to_le_bytes())?;
            w.write_all(&e.parent.to_le_bytes())?;
            w.write_all(&e.attributes.to_le_bytes())?;
            let name = e.name.as_bytes();
            w.write_all(&(name.len() as u16).to_le_bytes())?;
            w.write_all(name)?;
        }
    }
    Ok(())
}

pub fn read_snapshot(r: &mut impl Read) -> io::Result<Vec<(VolumeState, VolumeIndex)>> {
    let mut magic = [0u8; 4];
    r.read_exact(&mut magic)?;
    if &magic != MAGIC {
        return Err(invalid("not a GroveShell index snapshot"));
    }
    if read_u32(r)? != SNAPSHOT_VERSION {
        return Err(invalid("snapshot from another version"));
    }
    let count = read_u32(r)?;
    if count > MAX_VOLUMES {
        return Err(invalid("implausible volume count"));
    }
    let mut volumes = Vec::with_capacity(count as usize);
    for _ in 0..count {
        let state = VolumeState { volume_guid: read_str(r)?, journal_id: read_u64(r)?, next_usn: read_u64(r)? as i64 };
        let root = read_u64(r)?;
        let mut index = VolumeIndex::new(root, read_str(r)?);
        let entries = read_u64(r)?;
        if entries > MAX_ENTRIES {
            return Err(invalid("implausible entry count"));
        }
        for _ in 0..entries {
            let frn = read_u64(r)?;
            let parent = read_u64(r)?;
            let attributes = read_u32(r)?;
            let mut len = [0u8; 2];
            r.read_exact(&mut len)?;
            let mut name = vec![0u8; u16::from_le_bytes(len) as usize];
            r.read_exact(&mut name)?;
            let name = String::from_utf8(name).map_err(|_| invalid("name is not UTF-8"))?;
            index.upsert(Entry { frn, parent, name, attributes });
        }
        index.shrink();
        volumes.push((state, index));
    }
    Ok(volumes)
}

fn invalid(message: &str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, message)
}

fn write_str(w: &mut impl Write, s: &str) -> io::Result<()> {
    w.write_all(&(s.len() as u32).to_le_bytes())?;
    w.write_all(s.as_bytes())
}

fn read_str(r: &mut impl Read) -> io::Result<String> {
    let len = read_u32(r)?;
    if len > MAX_STRING {
        return Err(invalid("implausible string length"));
    }
    let mut bytes = vec![0u8; len as usize];
    r.read_exact(&mut bytes)?;
    String::from_utf8(bytes).map_err(|_| invalid("string is not UTF-8"))
}

fn read_u32(r: &mut impl Read) -> io::Result<u32> {
    let mut b = [0u8; 4];
    r.read_exact(&mut b)?;
    Ok(u32::from_le_bytes(b))
}

fn read_u64(r: &mut impl Read) -> io::Result<u64> {
    let mut b = [0u8; 8];
    r.read_exact(&mut b)?;
    Ok(u64::from_le_bytes(b))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::index::{Entry, VolumeIndex};

    fn sample() -> Vec<(VolumeState, VolumeIndex)> {
        let mut c = VolumeIndex::new(5, r"C:\".into());
        c.upsert(Entry { frn: 10, parent: 5, name: "Work".into(), attributes: 0x10 });
        c.upsert(Entry { frn: 11, parent: 10, name: "Q3 Report.docx".into(), attributes: 0x20 });
        c.upsert(Entry { frn: 12, parent: 10, name: "été straße.txt".into(), attributes: 0 });
        let mut d = VolumeIndex::new(7, r"D:\".into());
        d.upsert(Entry { frn: 30, parent: 7, name: "music".into(), attributes: 0x10 });
        vec![
            (VolumeState { volume_guid: r"\\?\Volume{c}\".into(), journal_id: 42, next_usn: 1_000 }, c),
            (VolumeState { volume_guid: r"\\?\Volume{d}\".into(), journal_id: 43, next_usn: -1 }, d),
        ]
    }

    fn write(vols: &[(VolumeState, VolumeIndex)]) -> Vec<u8> {
        let refs: Vec<(VolumeState, &VolumeIndex)> = vols.iter().map(|(s, v)| (s.clone(), v)).collect();
        let mut bytes = Vec::new();
        write_snapshot(&mut bytes, &refs).unwrap();
        bytes
    }

    #[test]
    fn snapshot_round_trips() {
        let vols = sample();
        let back = read_snapshot(&mut write(&vols).as_slice()).unwrap();
        assert_eq!(back.len(), 2);
        for ((s1, v1), (s2, v2)) in vols.iter().zip(&back) {
            assert_eq!(s1, s2);
            assert_eq!(v1.len(), v2.len());
            assert_eq!(v1.mount(), v2.mount());
            assert_eq!(v1.root_frn(), v2.root_frn());
            for e in v1.entries() {
                assert_eq!(v1.path_of(e.frn), v2.path_of(e.frn));
            }
        }
        assert_eq!(back[0].1.path_of(12).unwrap(), r"C:\Work\été straße.txt");
    }

    #[test]
    fn snapshot_rejects_other_versions() {
        let mut bytes = write(&[]);
        bytes[4] = 99;
        assert!(read_snapshot(&mut bytes.as_slice()).is_err());
    }

    #[test]
    fn snapshot_rejects_other_files() {
        assert!(read_snapshot(&mut b"not a snapshot at all".as_slice()).is_err());
        assert!(read_snapshot(&mut b"".as_slice()).is_err());
    }

    #[test]
    fn truncated_snapshot_is_an_error_not_a_panic() {
        let bytes = write(&sample());
        for cut in [5, 12, bytes.len() / 2, bytes.len() - 1] {
            assert!(read_snapshot(&mut &bytes[..cut]).is_err(), "cut at {cut}");
        }
    }

    #[test]
    fn absurd_counts_are_rejected_without_allocating() {
        let mut bytes = write(&[]);
        // Volume count claims four billion volumes.
        let n = bytes.len();
        bytes[n - 4..].copy_from_slice(&u32::MAX.to_le_bytes());
        assert!(read_snapshot(&mut bytes.as_slice()).is_err());
    }
}
