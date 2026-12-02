//! The in-memory file index: one table per volume, searched in parallel.
//!
//! Each entry stores only its own name and its parent's file reference
//! number, never a path, so renaming or moving a folder touches one entry
//! however many files sit under it. Paths are rebuilt by walking parents,
//! and only for the rows a search actually returns.
//!
//! Memory is what bounds this design (millions of entries), so entries
//! are fixed 32-byte slots, names live in two string arenas (case-folded
//! for matching, original case only where it differs), and the
//! FRN-to-slot map is a dense array for the small record numbers NTFS
//! hands out.

use std::cmp::Ordering;
use std::collections::{BinaryHeap, HashMap};

use memchr::memmem::Finder;

use crate::query::{fold, match_word_bounded, MatchKind, Query};
use crate::rank::{location_penalty, score, Kind, UsageHistory};

pub const FILE_ATTRIBUTE_HIDDEN: u32 = 0x2;
pub const FILE_ATTRIBUTE_SYSTEM: u32 = 0x4;
pub const FILE_ATTRIBUTE_DIRECTORY: u32 = 0x10;

/// One file or folder as the indexer reports it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Entry {
    pub frn: u64,
    pub parent: u64,
    pub name: String,
    pub attributes: u32,
}

/// Marks a slot as free; no real file attribute uses the top bit.
const DEAD: u32 = 0x8000_0000;
/// No separate original-case name: it equals the folded one.
const SAME: u32 = u32::MAX;
/// FRNs below this index the dense map; larger ones go in a hash map.
const DENSE_LIMIT: u64 = 1 << 25;
/// The longest parent chain followed before giving up (cycles, corruption).
const MAX_DEPTH: usize = 512;
/// NTFS keeps its metafiles in the first records.
const FIRST_USER_RECORD: u64 = 24;

/// Record numbers are stored in 32 bits: NTFS cannot hold more than
/// 2^32 - 1 files on a volume, and the fallback indexer numbers its own.
#[derive(Clone, Copy)]
struct Slot {
    frn: u32,
    parent: u32,
    attributes: u32,
    folded_off: u32,
    original_off: u32,
    folded_len: u16,
    original_len: u16,
}

/// Every file and folder on one volume.
pub struct VolumeIndex {
    root: u64,
    mount: String,
    slots: Vec<Slot>,
    free: Vec<u32>,
    dense: Vec<u32>,
    sparse: HashMap<u64, u32>,
    folded: String,
    original: String,
    live: usize,
    waste: usize,
}

impl VolumeIndex {
    /// An empty index for a volume whose root directory has `root_frn`,
    /// mounted at `mount` (`C:\`).
    pub fn new(root_frn: u64, mount: String) -> Self {
        Self {
            root: root_frn,
            mount,
            slots: Vec::new(),
            free: Vec::new(),
            dense: Vec::new(),
            sparse: HashMap::new(),
            folded: String::new(),
            original: String::new(),
            live: 0,
            waste: 0,
        }
    }

    pub fn root_frn(&self) -> u64 {
        self.root
    }

    pub fn mount(&self) -> &str {
        &self.mount
    }

    pub fn set_mount(&mut self, mount: String) {
        self.mount = mount;
    }

    pub fn len(&self) -> usize {
        self.live
    }

    pub fn is_empty(&self) -> bool {
        self.live == 0
    }

    /// Gives back the spare capacity left by growing; call after a bulk
    /// load such as a full volume enumeration.
    pub fn shrink(&mut self) {
        self.slots.shrink_to_fit();
        self.free.shrink_to_fit();
        self.dense.shrink_to_fit();
        self.sparse.shrink_to_fit();
        self.folded.shrink_to_fit();
        self.original.shrink_to_fit();
    }

    /// Approximate heap use, for the memory budget.
    pub fn heap_bytes(&self) -> usize {
        self.slots.capacity() * std::mem::size_of::<Slot>()
            + self.free.capacity() * 4
            + self.dense.capacity() * 4
            + self.sparse.capacity() * 16
            + self.folded.capacity()
            + self.original.capacity()
    }

    /// Adds an entry, or replaces the one with the same FRN (a rename,
    /// move or attribute change).
    pub fn upsert(&mut self, e: Entry) {
        if e.frn == self.root || e.frn > u32::MAX as u64 || e.parent > u32::MAX as u64 {
            return;
        }
        let folded = fold(&e.name);
        // Names longer than a slot can describe are cut at a char
        // boundary; NTFS names are at most 255 UTF-16 units, so this only
        // guards against corrupt input.
        let folded = truncate(&folded, u16::MAX as usize - 1);
        let original = truncate(&e.name, u16::MAX as usize - 1);
        if let Some(i) = self.slot_of(e.frn) {
            let slot = self.slots[i as usize];
            if self.folded_name(&slot) == folded && self.original_name(&slot) == original {
                let s = &mut self.slots[i as usize];
                s.parent = e.parent as u32;
                s.attributes = e.attributes & !DEAD;
                return;
            }
            self.waste += slot.folded_len as usize + slot.original_len as usize;
            let new = self.make_slot(e.frn, e.parent, e.attributes, folded, original);
            self.slots[i as usize] = new;
        } else {
            let new = self.make_slot(e.frn, e.parent, e.attributes, folded, original);
            let i = match self.free.pop() {
                Some(i) => {
                    self.slots[i as usize] = new;
                    i
                }
                None => {
                    self.slots.push(new);
                    (self.slots.len() - 1) as u32
                }
            };
            self.set_slot(e.frn, Some(i));
            self.live += 1;
        }
        self.compact_if_wasteful();
    }

    pub fn remove(&mut self, frn: u64) {
        let Some(i) = self.slot_of(frn) else { return };
        let slot = &mut self.slots[i as usize];
        self.waste += slot.folded_len as usize + slot.original_len as usize;
        slot.attributes = DEAD;
        self.free.push(i);
        self.set_slot(frn, None);
        self.live -= 1;
        self.compact_if_wasteful();
    }

    /// Every live entry, for snapshots.
    pub fn entries(&self) -> impl Iterator<Item = Entry> + '_ {
        self.slots.iter().filter(|s| s.attributes & DEAD == 0).map(|s| Entry {
            frn: s.frn as u64,
            parent: s.parent as u64,
            name: self.original_name(s).to_string(),
            attributes: s.attributes,
        })
    }

    /// The full path of `frn`, or `None` if it, or any folder above it,
    /// is unknown (or the chain loops).
    pub fn path_of(&self, frn: u64) -> Option<String> {
        if frn == self.root {
            return Some(self.mount.trim_end_matches('\\').to_string());
        }
        let mut names: Vec<&str> = Vec::new();
        let mut current = frn;
        for _ in 0..MAX_DEPTH {
            if current == self.root {
                let mut path = self.mount.trim_end_matches('\\').to_string();
                for name in names.iter().rev() {
                    path.push('\\');
                    path.push_str(name);
                }
                return Some(path);
            }
            let slot = self.slots[self.slot_of(current)? as usize];
            names.push(self.original_name(&slot));
            current = slot.parent as u64;
        }
        None
    }

    fn make_slot(&mut self, frn: u64, parent: u64, attributes: u32, folded: &str, original: &str) -> Slot {
        let folded_off = self.folded.len() as u32;
        self.folded.push_str(folded);
        let (original_off, original_len) = if original == folded {
            (SAME, 0)
        } else {
            let off = self.original.len() as u32;
            self.original.push_str(original);
            (off, original.len() as u16)
        };
        Slot {
            frn: frn as u32,
            parent: parent as u32,
            attributes: attributes & !DEAD,
            folded_off,
            original_off,
            folded_len: folded.len() as u16,
            original_len,
        }
    }

    fn folded_name(&self, s: &Slot) -> &str {
        &self.folded[s.folded_off as usize..s.folded_off as usize + s.folded_len as usize]
    }

    fn original_name(&self, s: &Slot) -> &str {
        if s.original_off == SAME {
            self.folded_name(s)
        } else {
            &self.original[s.original_off as usize..s.original_off as usize + s.original_len as usize]
        }
    }

    fn slot_of(&self, frn: u64) -> Option<u32> {
        if frn < DENSE_LIMIT {
            self.dense.get(frn as usize).copied().filter(|&i| i != u32::MAX)
        } else {
            self.sparse.get(&frn).copied()
        }
    }

    fn set_slot(&mut self, frn: u64, slot: Option<u32>) {
        if frn < DENSE_LIMIT {
            let i = frn as usize;
            if self.dense.len() <= i {
                if slot.is_none() {
                    return;
                }
                self.dense.resize(i + 1, u32::MAX);
            }
            self.dense[i] = slot.unwrap_or(u32::MAX);
        } else {
            match slot {
                Some(s) => {
                    self.sparse.insert(frn, s);
                }
                None => {
                    self.sparse.remove(&frn);
                }
            }
        }
    }

    /// Rebuilds the name arenas once more than half of them is garbage
    /// left behind by renames and deletions.
    fn compact_if_wasteful(&mut self) {
        let used = self.folded.len() + self.original.len();
        if self.waste < 4096 || self.waste * 2 < used {
            return;
        }
        let mut folded = String::with_capacity(used - self.waste);
        let mut original = String::new();
        for i in 0..self.slots.len() {
            let s = self.slots[i];
            if s.attributes & DEAD != 0 {
                continue;
            }
            let f_off = folded.len() as u32;
            folded.push_str(self.folded_name(&s));
            let o_off = if s.original_off == SAME {
                SAME
            } else {
                let off = original.len() as u32;
                original.push_str(self.original_name(&s));
                off
            };
            let slot = &mut self.slots[i];
            slot.folded_off = f_off;
            slot.original_off = o_off;
        }
        self.folded = folded;
        self.original = original;
        self.waste = 0;
    }
}

/// The separators `query::match_word` treats as word starts, as bytes
/// (all ASCII, so a byte test is exact even inside UTF-8).
fn is_separator_byte(b: u8) -> bool {
    matches!(b, b' ' | b'-' | b'_' | b'.' | b'(' | b')' | b'[' | b']')
}

fn truncate(s: &str, max: usize) -> &str {
    if s.len() <= max {
        return s;
    }
    let mut end = max;
    while !s.is_char_boundary(end) {
        end -= 1;
    }
    &s[..end]
}

/// What is left out of results: other accounts' profile folders, the
/// Recycle Bin, System Volume Information, and NTFS metafiles.
#[derive(Clone, Debug)]
pub struct Exclusions {
    /// The current user's profile folder, folded (`c:\users\arpa2`).
    pub current_user_profile: String,
    /// The folder holding every profile, folded (`c:\users`).
    pub users_dir: String,
}

/// [`Exclusions`] worked out for one volume.
struct VolumeRules {
    /// The users folder's name on this volume, if profiles live here.
    users: Option<String>,
    profile: String,
}

enum Walk {
    Ok,
    Excluded,
    Unreachable,
}

impl Exclusions {
    /// Whether `frn` on `index` is left out of results. Orphans and
    /// entries in parent loops count as excluded too: they have no path
    /// to show.
    pub fn excludes(&self, index: &VolumeIndex, frn: u64) -> bool {
        !matches!(self.rules(index).walk(index, frn), Walk::Ok)
    }

    fn rules(&self, index: &VolumeIndex) -> VolumeRules {
        let mount = fold(index.mount.trim_end_matches('\\'));
        let users_dir = self.users_dir.trim_end_matches('\\');
        let users = users_dir
            .strip_prefix(&mount)
            .and_then(|rest| rest.strip_prefix('\\'))
            .filter(|rest| !rest.is_empty() && !rest.contains('\\'))
            .map(str::to_string);
        let profile = self.current_user_profile.rsplit('\\').next().unwrap_or_default().to_string();
        VolumeRules { users, profile }
    }
}

impl VolumeRules {
    fn walk(&self, index: &VolumeIndex, frn: u64) -> Walk {
        let mut current = frn;
        // The folder below the current one on the way up, to recognise
        // `Users\<profile>` when `Users` is reached.
        let mut child_name: Option<&str> = None;
        for _ in 0..MAX_DEPTH {
            if current == index.root {
                return Walk::Ok;
            }
            let Some(i) = index.slot_of(current) else { return Walk::Unreachable };
            let slot = index.slots[i as usize];
            let name = index.folded_name(&slot);
            if slot.parent as u64 == index.root {
                if name == "$recycle.bin" || name == "system volume information" {
                    return Walk::Excluded;
                }
                if (slot.frn as u64) < FIRST_USER_RECORD && name.starts_with('$') {
                    return Walk::Excluded;
                }
                if let (Some(users), Some(child)) = (&self.users, child_name) {
                    if name == users && child != self.profile && child != "public" {
                        return Walk::Excluded;
                    }
                }
            }
            child_name = Some(name);
            current = slot.parent as u64;
        }
        Walk::Unreachable
    }
}

/// One file or folder in a search's results.
#[derive(Clone, Debug, PartialEq)]
pub struct FileHit {
    pub path: String,
    pub name: String,
    pub is_dir: bool,
    pub score: f32,
}

#[derive(Clone, Copy)]
struct Candidate {
    score: f32,
    volume: usize,
    slot: u32,
    quality: MatchKind,
}

impl PartialEq for Candidate {
    fn eq(&self, other: &Self) -> bool {
        self.cmp(other) == Ordering::Equal
    }
}
impl Eq for Candidate {}
impl PartialOrd for Candidate {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}
impl Ord for Candidate {
    /// Reversed, so a `BinaryHeap` keeps the *lowest* score on top and the
    /// pool can drop it when a better candidate arrives.
    fn cmp(&self, other: &Self) -> Ordering {
        other.score.total_cmp(&self.score).then(other.slot.cmp(&self.slot))
    }
}

/// Searches every volume and returns the best `limit` hits plus the total
/// number of matches.
///
/// A first, parallel pass matches names, extensions, path words and
/// exclusions over every entry and keeps a pool of the best candidates by
/// match quality alone. Location and usage need the full path, so only
/// that pool is rescored with them. A file opened often but matching too
/// weakly to reach the pool is not lifted; the pool is wide enough that
/// this only affects queries with thousands of equally good matches.
pub fn search(
    volumes: &[&VolumeIndex],
    query: &Query,
    exclusions: &Exclusions,
    usage: &UsageHistory,
    now_secs: u64,
    limit: usize,
) -> (Vec<FileHit>, usize) {
    if query.is_empty() || volumes.is_empty() {
        return (Vec::new(), 0);
    }
    let pool_size = (limit * 8).max(256);
    let rules: Vec<VolumeRules> = volumes.iter().map(|v| exclusions.rules(v)).collect();
    let threads = std::thread::available_parallelism().map(|n| n.get()).unwrap_or(4).clamp(1, 16);

    // Work units: (volume, slot range), so small volumes don't each take a
    // thread and a big one is still split.
    let total_slots: usize = volumes.iter().map(|v| v.slots.len()).sum();
    let chunk = (total_slots / threads).max(4096);
    let mut units = Vec::new();
    for (vi, v) in volumes.iter().enumerate() {
        let mut start = 0;
        while start < v.slots.len() {
            let end = (start + chunk).min(v.slots.len());
            units.push((vi, start, end));
            start = end;
        }
    }

    let finders: Vec<Finder<'static>> = query.words.iter().map(|w| Finder::new(w.as_bytes()).into_owned()).collect();
    let results: Vec<(BinaryHeap<Candidate>, usize)> = std::thread::scope(|scope| {
        let finders = &finders;
        let units = &units;
        let rules = &rules;
        let handles: Vec<_> = (0..threads.min(units.len().max(1)))
            .map(|t| {
                scope.spawn(move || {
                    let mut pool = BinaryHeap::with_capacity(pool_size + 1);
                    let mut count = 0usize;
                    for &(vi, start, end) in units.iter().skip(t).step_by(threads) {
                        scan(volumes[vi], vi, &rules[vi], query, finders, start, end, pool_size, &mut pool, &mut count);
                    }
                    (pool, count)
                })
            })
            .collect();
        handles.into_iter().map(|h| h.join().unwrap_or_default()).collect()
    });

    let total = results.iter().map(|(_, c)| c).sum();
    let mut hits: Vec<FileHit> = results
        .into_iter()
        .flat_map(|(pool, _)| pool.into_vec())
        .filter_map(|c| {
            let v = volumes[c.volume];
            let slot = v.slots[c.slot as usize];
            let path = v.path_of(slot.frn as u64)?;
            let lower = fold(&path);
            let is_dir = slot.attributes & FILE_ATTRIBUTE_DIRECTORY != 0;
            let hidden = slot.attributes & (FILE_ATTRIBUTE_HIDDEN | FILE_ATTRIBUTE_SYSTEM) != 0;
            let kind = if is_dir { Kind::Folder } else { Kind::File };
            let boost = usage.boost(&format!("file:{lower}"), now_secs);
            Some(FileHit {
                name: v.original_name(&slot).to_string(),
                path,
                is_dir,
                score: score(kind, c.quality, boost, location_penalty(&lower, hidden)),
            })
        })
        .collect();
    hits.sort_by(|a, b| b.score.total_cmp(&a.score).then_with(|| a.path.cmp(&b.path)));
    hits.truncate(limit);
    (hits, total)
}

#[allow(clippy::too_many_arguments)]
fn scan(
    v: &VolumeIndex,
    vi: usize,
    rules: &VolumeRules,
    query: &Query,
    finders: &[Finder<'static>],
    start: usize,
    end: usize,
    pool_size: usize,
    pool: &mut BinaryHeap<Candidate>,
    count: &mut usize,
) {
    let mut verdicts: HashMap<u32, bool> = HashMap::new();
    let mut dir_paths: HashMap<u32, Option<String>> = HashMap::new();
    let mut path_buf = String::new();
    for i in start..end {
        let slot = v.slots[i];
        if slot.attributes & DEAD != 0 {
            continue;
        }
        let name = v.folded_name(&slot);
        let Some(quality) = name_quality(v, &slot, name, query, finders) else { continue };
        if !query.extensions.is_empty()
            && !query.extensions.iter().any(|e| {
                name.len() > e.len() && name.ends_with(e.as_str()) && name.as_bytes()[name.len() - e.len() - 1] == b'.'
            })
        {
            continue;
        }
        // Whether an entry is excluded, and its folder's path, are the same
        // for every file in a folder, so both are worked out once per
        // folder. A folder's own verdict is keyed by itself, since its own
        // name decides it (`Users\<other>`, `$Recycle.Bin`). Files at the
        // volume root are walked directly (metafiles live there).
        let verdict_key = if slot.attributes & FILE_ATTRIBUTE_DIRECTORY != 0 || slot.parent as u64 == v.root {
            slot.frn
        } else {
            slot.parent
        };
        let ok = *verdicts.entry(verdict_key).or_insert_with(|| matches!(rules.walk(v, verdict_key as u64), Walk::Ok));
        if !ok {
            continue;
        }
        if !query.path_words.is_empty() {
            let dir = dir_paths.entry(slot.parent).or_insert_with(|| v.path_of(slot.parent as u64).map(|p| fold(&p)));
            let Some(dir) = dir.as_deref() else { continue };
            path_buf.clear();
            path_buf.push_str(dir);
            path_buf.push('\\');
            path_buf.push_str(name);
            if !query.path_words.iter().all(|w| path_buf.contains(w.as_str())) {
                continue;
            }
        }
        *count += 1;
        let is_dir = slot.attributes & FILE_ATTRIBUTE_DIRECTORY != 0;
        let kind = if is_dir { Kind::Folder } else { Kind::File };
        let candidate = Candidate { score: score(kind, quality, 0.0, 0.0), volume: vi, slot: i as u32, quality };
        if pool.len() < pool_size {
            pool.push(candidate);
        } else if pool.peek().is_some_and(|worst| candidate.score > worst.score) {
            pool.pop();
            pool.push(candidate);
        }
    }
}

/// How well a name matches the query's name words. A query with only
/// path words or extensions matches every name, as a prefix-quality hit.
///
/// Each word is searched with a finder compiled once per query: setting
/// up a fresh substring search for each of millions of names is what
/// dominated the scan.
fn name_quality(v: &VolumeIndex, slot: &Slot, name: &str, query: &Query, finders: &[Finder<'static>]) -> Option<MatchKind> {
    if query.words.is_empty() {
        return Some(MatchKind::Prefix);
    }
    let mut weakest = MatchKind::Whole;
    for (word, finder) in query.words.iter().zip(finders) {
        let hay = name.as_bytes();
        let first = finder.find(hay)?;
        let mut m = if first == 0 && hay.len() == word.len() {
            MatchKind::Whole
        } else if first == 0 {
            MatchKind::Prefix
        } else if finder.find_iter(hay).any(|i| is_separator_byte(hay[i - 1])) {
            MatchKind::WordStart
        } else {
            MatchKind::Substring
        };
        // Camel-case word starts need the original case; only worth
        // checking when the cheap match found a plain substring.
        if m == MatchKind::Substring && slot.original_off != SAME {
            m = match_word_bounded(v.original_name(slot), name, word).unwrap_or(m);
        }
        weakest = weakest.min(m);
    }
    Some(weakest)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::query::Query;
    use crate::rank::UsageHistory;

    fn vol() -> VolumeIndex {
        let mut v = VolumeIndex::new(5, r"C:\".into());
        v.upsert(Entry { frn: 10, parent: 5, name: "Work".into(), attributes: 0x10 });
        v.upsert(Entry { frn: 11, parent: 10, name: "Q3 report.docx".into(), attributes: 0 });
        v.upsert(Entry { frn: 12, parent: 5, name: "Users".into(), attributes: 0x10 });
        v.upsert(Entry { frn: 13, parent: 12, name: "other".into(), attributes: 0x10 });
        v.upsert(Entry { frn: 14, parent: 13, name: "report secret.txt".into(), attributes: 0 });
        v
    }

    fn ex() -> Exclusions {
        Exclusions { current_user_profile: r"c:\users\arpa2".into(), users_dir: r"c:\users".into() }
    }

    fn find(v: &VolumeIndex, q: &str) -> (Vec<FileHit>, usize) {
        search(&[v], &Query::parse(q), &ex(), &UsageHistory::default(), 0, 10)
    }

    #[test]
    fn path_is_rebuilt_from_parents() {
        assert_eq!(vol().path_of(11).unwrap(), r"C:\Work\Q3 report.docx");
        assert_eq!(vol().path_of(10).unwrap(), r"C:\Work");
    }

    #[test]
    fn renaming_a_folder_moves_its_children() {
        let mut v = vol();
        v.upsert(Entry { frn: 10, parent: 5, name: "Archive".into(), attributes: 0x10 });
        assert_eq!(v.path_of(11).unwrap(), r"C:\Archive\Q3 report.docx");
        assert_eq!(find(&v, "work").1, 0);
        assert_eq!(find(&v, "archive").1, 1);
    }

    #[test]
    fn other_profiles_are_excluded() {
        let (hits, total) = find(&vol(), "report");
        assert_eq!(total, 1);
        assert_eq!(hits[0].name, "Q3 report.docx");
        assert_eq!(hits[0].path, r"C:\Work\Q3 report.docx");
        assert!(!hits[0].is_dir);
    }

    #[test]
    fn the_current_profile_and_public_are_kept() {
        let mut v = vol();
        v.upsert(Entry { frn: 20, parent: 12, name: "arpa2".into(), attributes: 0x10 });
        v.upsert(Entry { frn: 21, parent: 20, name: "mine report.txt".into(), attributes: 0 });
        v.upsert(Entry { frn: 22, parent: 12, name: "Public".into(), attributes: 0x10 });
        v.upsert(Entry { frn: 23, parent: 22, name: "shared report.txt".into(), attributes: 0 });
        assert_eq!(find(&v, "report").1, 3);
    }

    #[test]
    fn recycle_bin_and_metafiles_are_excluded() {
        let mut v = vol();
        v.upsert(Entry { frn: 30, parent: 5, name: "$Recycle.Bin".into(), attributes: 0x16 });
        v.upsert(Entry { frn: 31, parent: 30, name: "report old.txt".into(), attributes: 0 });
        v.upsert(Entry { frn: 2, parent: 5, name: "$LogFile report".into(), attributes: 0x6 });
        assert_eq!(find(&v, "report").1, 1);
    }

    #[test]
    fn exclusions_only_apply_on_the_profile_drive() {
        let mut v = VolumeIndex::new(5, r"D:\".into());
        v.upsert(Entry { frn: 12, parent: 5, name: "Users".into(), attributes: 0x10 });
        v.upsert(Entry { frn: 13, parent: 12, name: "other".into(), attributes: 0x10 });
        v.upsert(Entry { frn: 14, parent: 13, name: "report.txt".into(), attributes: 0 });
        assert_eq!(find(&v, "report").1, 1);
    }

    #[test]
    fn path_words_and_extensions_filter() {
        let v = vol();
        assert_eq!(find(&v, r"work\ rep").1, 1);
        assert_eq!(find(&v, r"elsewhere\ rep").1, 0);
        assert_eq!(find(&v, "rep ext:pdf").1, 0);
        assert_eq!(find(&v, "rep ext:docx").1, 1);
        assert_eq!(find(&v, "ext:docx").1, 1);
    }

    #[test]
    fn folders_are_found_and_marked() {
        let (hits, _) = find(&vol(), "work");
        assert!(hits[0].is_dir);
    }

    #[test]
    fn better_matches_rank_first() {
        let mut v = vol();
        v.upsert(Entry { frn: 40, parent: 10, name: "prepare.txt".into(), attributes: 0 });
        v.upsert(Entry { frn: 41, parent: 10, name: "report".into(), attributes: 0 });
        let (hits, total) = find(&v, "rep");
        assert_eq!(total, 3);
        let names: Vec<_> = hits.iter().map(|h| h.name.as_str()).collect();
        assert_eq!(names, vec!["report", "Q3 report.docx", "prepare.txt"]);
    }

    #[test]
    fn limit_caps_rows_but_not_the_total() {
        let mut v = VolumeIndex::new(5, r"C:\".into());
        for i in 0..50 {
            v.upsert(Entry { frn: 100 + i, parent: 5, name: format!("note {i}.txt"), attributes: 0 });
        }
        let (hits, total) = search(&[&v], &Query::parse("note"), &ex(), &UsageHistory::default(), 0, 5);
        assert_eq!((hits.len(), total), (5, 50));
    }

    #[test]
    fn opened_files_rank_higher() {
        let mut v = vol();
        v.upsert(Entry { frn: 42, parent: 10, name: "q3 notes.txt".into(), attributes: 0 });
        let mut usage = UsageHistory::default();
        usage.record(r"file:c:\work\q3 report.docx", 0);
        usage.record(r"file:c:\work\q3 report.docx", 0);
        let (hits, _) = search(&[&v], &Query::parse("q3"), &ex(), &usage, 0, 10);
        assert_eq!(hits[0].name, "Q3 report.docx");
    }

    #[test]
    fn several_volumes_are_searched_together() {
        let mut d = VolumeIndex::new(5, r"D:\".into());
        d.upsert(Entry { frn: 9, parent: 5, name: "report.pdf".into(), attributes: 0 });
        let c = vol();
        let (hits, total) = search(&[&c, &d], &Query::parse("report"), &ex(), &UsageHistory::default(), 0, 10);
        assert_eq!(total, 2);
        assert!(hits.iter().any(|h| h.path == r"D:\report.pdf"));
    }

    #[test]
    fn parent_cycles_do_not_hang() {
        let mut v = vol();
        v.upsert(Entry { frn: 20, parent: 21, name: "a report".into(), attributes: 0 });
        v.upsert(Entry { frn: 21, parent: 20, name: "b".into(), attributes: 0x10 });
        assert_eq!(v.path_of(20), None);
        assert_eq!(find(&v, "report").1, 1);
    }

    #[test]
    fn orphans_are_not_returned() {
        let mut v = vol();
        v.upsert(Entry { frn: 50, parent: 999, name: "report lost.txt".into(), attributes: 0 });
        assert_eq!(find(&v, "report").1, 1);
    }

    #[test]
    fn removal_drops_the_entry() {
        let mut v = vol();
        v.remove(11);
        assert_eq!(find(&v, "q3").1, 0);
        assert_eq!(v.len(), 4);
    }

    #[test]
    fn heavy_churn_keeps_results_right() {
        let mut v = VolumeIndex::new(5, r"C:\".into());
        for round in 0..20u64 {
            for i in 0..500u64 {
                v.upsert(Entry { frn: 100 + i, parent: 5, name: format!("r{round} file {i}"), attributes: 0 });
            }
        }
        assert_eq!(v.len(), 500);
        assert_eq!(find(&v, "r19").1, 500);
        assert_eq!(find(&v, "r3 ").1, 0);
    }

    #[test]
    fn mount_changes_move_every_path() {
        let mut v = vol();
        v.set_mount(r"E:\".into());
        assert_eq!(v.path_of(11).unwrap(), r"E:\Work\Q3 report.docx");
    }

    #[test]
    #[ignore]
    fn two_million_entries_answer_within_30ms() {
        let mut v = VolumeIndex::new(5, r"C:\".into());
        let words = ["report", "invoice", "photo", "notes", "backup", "draft", "final", "summary"];
        let exts = ["pdf", "docx", "txt", "jpg", "rs", "xlsx"];
        for d in 0..2_000u64 {
            v.upsert(Entry { frn: 10 + d, parent: 5, name: format!("folder f{d}"), attributes: 0x10 });
        }
        for i in 0..2_000_000u64 {
            let name = format!("{} {} {i}.{}", words[(i % 8) as usize], words[(i / 8 % 8) as usize], exts[(i % 6) as usize]);
            v.upsert(Entry { frn: 10_000 + i, parent: 10 + i % 2_000, name, attributes: 0 });
        }
        v.shrink();
        let queries = ["rep", "photo fin", r"f17\ draft", "ext:pdf invoice", "summary 1999"];
        let usage = UsageHistory::default();
        let mut times = Vec::new();
        for _ in 0..4 {
            for q in queries {
                let started = std::time::Instant::now();
                let (_, total) = search(&[&v], &Query::parse(q), &ex(), &usage, 0, 5);
                times.push(started.elapsed());
                println!("{q:>20}: {:?} ({total} matches)", started.elapsed());
            }
        }
        times.sort();
        let median = times[times.len() / 2];
        println!("median {median:?}, approx heap {} MB", v.heap_bytes() / 1_000_000);
        assert!(median < std::time::Duration::from_millis(30), "median {median:?}");
        assert!(v.heap_bytes() < 150_000_000);
    }
}
