//! Applying change-journal records to an index.

use crate::index::{Entry, VolumeIndex};

/// One change to a volume, already reduced from the journal's reasons.
///
/// The indexer service maps USN reasons onto these: a create, the new
/// name of a rename, or an attribute change become `Upsert` (carrying the
/// entry as it now is); a delete becomes `Delete`; the old name of a
/// rename is dropped, since the new-name record replaces it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum JournalRecord {
    Upsert(Entry),
    Delete { frn: u64 },
}

pub fn apply(index: &mut VolumeIndex, record: JournalRecord) {
    match record {
        JournalRecord::Upsert(entry) => index.upsert(entry),
        JournalRecord::Delete { frn } => index.remove(frn),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::index::{Entry, VolumeIndex};

    fn upsert(frn: u64, parent: u64, name: &str, attributes: u32) -> JournalRecord {
        JournalRecord::Upsert(Entry { frn, parent, name: name.into(), attributes })
    }

    #[test]
    fn create_then_rename_then_delete() {
        let mut v = VolumeIndex::new(5, r"C:\".into());
        apply(&mut v, upsert(9, 5, "a.txt", 0));
        apply(&mut v, upsert(9, 5, "b.txt", 0));
        assert_eq!(v.path_of(9).unwrap(), r"C:\b.txt");
        apply(&mut v, JournalRecord::Delete { frn: 9 });
        assert_eq!(v.path_of(9), None);
        assert_eq!(v.len(), 0);
    }

    #[test]
    fn delete_of_unknown_is_harmless() {
        let mut v = VolumeIndex::new(5, r"C:\".into());
        apply(&mut v, JournalRecord::Delete { frn: 77 });
        assert_eq!(v.len(), 0);
    }

    #[test]
    fn child_before_parent_resolves_once_parent_arrives() {
        let mut v = VolumeIndex::new(5, r"C:\".into());
        apply(&mut v, upsert(11, 10, "x", 0));
        assert_eq!(v.path_of(11), None);
        apply(&mut v, upsert(10, 5, "d", 0x10));
        assert_eq!(v.path_of(11).unwrap(), r"C:\d\x");
    }

    #[test]
    fn a_move_between_folders_follows_the_new_parent() {
        let mut v = VolumeIndex::new(5, r"C:\".into());
        apply(&mut v, upsert(10, 5, "a", 0x10));
        apply(&mut v, upsert(20, 5, "b", 0x10));
        apply(&mut v, upsert(11, 10, "f.txt", 0));
        apply(&mut v, upsert(11, 20, "f.txt", 0));
        assert_eq!(v.path_of(11).unwrap(), r"C:\b\f.txt");
    }
}
