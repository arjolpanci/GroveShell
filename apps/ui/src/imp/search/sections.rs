//! Grouping results into layout A: one best match, then a few of each kind.

use groveshell_search_core::rank::Kind;

use super::Hit;

/// Whether file results can come, and if not, why.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) enum FilesState {
    /// File search is not set up (no service); offer to turn it on.
    #[default]
    Off,
    /// Asked, not answered yet.
    Pending,
    Ready,
    /// Running from a build folder; the service only answers the installed copy.
    NeedsInstalledCopy,
    /// The installed service is from another version.
    NeedsUpdate,
}

impl FilesState {
    /// States shown as a single status row in place of file results.
    pub(crate) fn has_status_row(self) -> bool {
        matches!(self, Self::Off | Self::NeedsInstalledCopy | Self::NeedsUpdate)
    }
}

/// The section order of layout A, each with its row cap. Files and
/// folders share the Files section.
const SECTIONS: &[(Kind, usize)] = &[(Kind::App, 4), (Kind::Setting, 3), (Kind::File, 5), (Kind::Window, 3), (Kind::Command, 2)];

#[derive(Clone, Debug, Default)]
pub(crate) struct Sections {
    pub(crate) best: Option<Hit>,
    pub(crate) groups: Vec<(Kind, Vec<Hit>)>,
    pub(crate) files_total: usize,
    pub(crate) files_state: FilesState,
}

fn section_of(kind: Kind) -> Kind {
    if kind == Kind::Folder {
        Kind::File
    } else {
        kind
    }
}

/// Arranges `hits` (apps, settings, windows, commands) and `files` into
/// layout A. The best match is the highest score of all, except that
/// files still `Pending` belong to the previous query and never take it.
pub(crate) fn build_sections(hits: Vec<Hit>, files: Vec<Hit>, files_total: usize, files_state: FilesState) -> Sections {
    let mut all: Vec<(bool, Hit)> = hits.into_iter().map(|h| (false, h)).chain(files.into_iter().map(|h| (true, h))).collect();
    all.sort_by(|a, b| b.1.score.total_cmp(&a.1.score));
    let best_at = all.iter().position(|(is_file, _)| !(*is_file && files_state == FilesState::Pending));
    let best = best_at.map(|i| all.remove(i).1);
    let best_was_file = best.as_ref().is_some_and(|b| section_of(b.kind) == Kind::File);

    let groups = SECTIONS
        .iter()
        .filter_map(|&(section, cap)| {
            let rows: Vec<Hit> = all.iter().filter(|(_, h)| section_of(h.kind) == section).take(cap).map(|(_, h)| h.clone()).collect();
            let status_row = section == Kind::File && files_state.has_status_row() && rows.is_empty() && !best_was_file;
            (!rows.is_empty() || status_row).then_some((section, rows))
        })
        .collect();
    Sections { best, groups, files_total, files_state }
}

/// One row of the panel, as a position in [`SearchState`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum RowRef {
    Best,
    /// Row `.1` of group `.0`.
    Group(usize, usize),
    /// "Show all N files ›".
    ShowAll,
    /// "Turn on file search" and the other file-search states.
    FilesStatus,
    /// Row of the full file list.
    AllFile(usize),
}

/// Everything the search panel shows, and where the selection is.
#[derive(Clone, Debug, Default)]
pub(crate) struct SearchState {
    pub(crate) query: String,
    pub(crate) editor: super::editor::Editor,
    /// Index into [`SearchState::rows`].
    pub(crate) selected: usize,
    /// File setup is an action, never an implicit best match.
    pub(crate) status_selected: bool,
    /// The full file list instead of the grouped view.
    pub(crate) show_all: bool,
    /// Partial wheel deltas from precision scrolling.
    pub(crate) wheel_remainder: i32,
    /// First visible result in the current view.
    pub(crate) scroll: usize,
    pub(crate) sections: Sections,
    /// This query's apps, settings, windows and commands.
    pub(crate) others: Vec<Hit>,
    /// The best few files for the grouped view.
    pub(crate) files: Vec<Hit>,
    /// Rows of the full file list loaded so far.
    pub(crate) all_files: Vec<Hit>,
    /// The id of the latest file query; older answers are ignored.
    pub(crate) file_query_id: u64,
}

impl SearchState {
    pub(crate) fn is_active(&self) -> bool {
        !self.query.is_empty() || self.editor.focused
    }

    pub(super) fn suggest(&mut self, docs: Vec<Hit>) {
        self.sections = Sections::default();
        if !self.others.is_empty() {
            self.sections.groups.push((Kind::App, self.others.clone()));
        }
        if !docs.is_empty() {
            self.sections.files_total = docs.len();
            self.sections.groups.push((Kind::File, docs));
        }
    }

    /// Never leave an old file selectable while a new query is pending.
    pub(crate) fn begin_query(&mut self, others: Vec<Hit>, files_state: FilesState) {
        self.wheel_remainder = 0;
        self.status_selected = false;
        self.others = others;
        self.selected = 0;
        self.scroll = 0;
        self.show_all = false;
        self.files.clear();
        self.all_files.clear();
        self.file_query_id = super::files::next_query_id();
        self.rebuild(0, files_state);
    }

    pub(crate) fn replace_apps(&mut self, mut apps: Vec<Hit>) {
        self.others.retain(|h| h.kind != Kind::App);
        apps.append(&mut self.others);
        self.others = apps;
        self.rebuild(self.sections.files_total, self.sections.files_state);
    }

    /// Regroups the current results, keeping the file count and state.
    pub(crate) fn rebuild(&mut self, files_total: usize, files_state: FilesState) {
        // Row zero follows Best match. Once the user navigates away
        // from it, keep their chosen target as providers finish.
        let selected = if self.selected > 0 && !self.show_all {
            self.selected_row().and_then(|row| self.hit(row)).map(|hit| hit.target.clone())
        } else {
            None
        };
        self.sections = build_sections(self.others.clone(), self.files.clone(), files_total, files_state);
        if let Some(target) = selected {
            if let Some(index) = self.rows().iter().position(|row| self.hit(*row).is_some_and(|h| h.target == target)) {
                self.selected = index;
            }
        }
    }

    pub(crate) fn rows(&self) -> Vec<RowRef> {
        if !self.is_active() {
            return Vec::new();
        }
        if self.show_all {
            return (0..self.all_files.len()).map(RowRef::AllFile).collect();
        }
        let mut rows = Vec::new();
        if self.sections.best.is_some() {
            rows.push(RowRef::Best);
        }
        for (g, (kind, hits)) in self.sections.groups.iter().enumerate() {
            if *kind == Kind::File && hits.is_empty() {
                rows.push(RowRef::FilesStatus);
                continue;
            }
            rows.extend((0..hits.len()).map(|i| RowRef::Group(g, i)));
            if *kind == Kind::File {
                let best_is_file = self.sections.best.as_ref().is_some_and(|b| section_of(b.kind) == Kind::File);
                if self.sections.files_total > hits.len() + usize::from(best_is_file) {
                    rows.push(RowRef::ShowAll);
                }
            }
        }
        rows
    }

    pub(crate) fn hit(&self, row: RowRef) -> Option<&Hit> {
        match row {
            RowRef::Best => self.sections.best.as_ref(),
            RowRef::Group(g, i) => self.sections.groups.get(g)?.1.get(i),
            RowRef::AllFile(i) => self.all_files.get(i),
            RowRef::ShowAll | RowRef::FilesStatus => None,
        }
    }

    pub(crate) fn selected_row(&self) -> Option<RowRef> {
        let row = *self.rows().get(self.selected)?;
        if row == RowRef::FilesStatus && !self.status_selected {
            return None;
        }
        Some(row)
    }

    pub(crate) fn wheel(&mut self, delta: i32) -> bool {
        // Three rows per 120-unit notch, including smaller touchpad events.
        self.wheel_remainder += delta;
        let rows = self.wheel_remainder / 40;
        self.wheel_remainder %= 40;
        let before = self.selected_row();
        self.move_selection(-rows);
        self.selected_row() != before
    }

    /// Moves the selection by `delta` rows, stopping at either end.
    pub(crate) fn move_selection(&mut self, delta: i32) {
        let rows = self.rows();
        let last = rows.len().saturating_sub(1) as i64;
        self.selected = (self.selected as i64 + delta as i64).clamp(0, last) as usize;
        if delta != 0 {
            self.status_selected = rows.get(self.selected) == Some(&RowRef::FilesStatus)
                && (self.selected != 0 || delta > 0);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::imp::search::{Hit, Target};
    use groveshell_search_core::rank::Kind;
    use std::path::PathBuf;

    fn hit(kind: Kind, title: &str, score: f32) -> Hit {
        let target = match kind {
            Kind::File | Kind::Folder => Target::File(PathBuf::from(title)),
            _ => Target::Uri(title.into()),
        };
        Hit { kind, title: title.into(), subtitle: String::new(), target, score, icon_key: None }
    }

    #[test]
    fn first_app_snapshot_updates_the_current_query_without_restarting_files() {
        let mut state = SearchState {
            query: "desktop".into(),
            file_query_id: 7,
            others: vec![hit(Kind::Setting, "Remote Desktop", 20.5)],
            files: vec![hit(Kind::Folder, "Desktop", 40.2)],
            ..Default::default()
        };
        state.rebuild(1, FilesState::Ready);
        state.replace_apps(vec![hit(Kind::App, "Docker Desktop", 40.38)]);
        assert_eq!(state.sections.best.as_ref().unwrap().title, "Docker Desktop");
        assert_eq!(state.file_query_id, 7);
        assert_eq!(state.sections.files_state, FilesState::Ready);
        assert_eq!(state.files.len(), 1);
        state.move_selection(1);
        let selection = state.hit(state.selected_row().unwrap()).unwrap().target.clone();
        state.replace_apps(vec![hit(Kind::App, "Docker Desktop", 40.38), hit(Kind::App, "Desktop Tools", 30.6)]);
        assert_eq!(state.hit(state.selected_row().unwrap()).unwrap().target, selection);
        assert_eq!(state.others.len(), 3);
    }

    #[test]
    fn small_wheel_deltas_accumulate_in_both_directions() {
        let mut state = SearchState { query: "q".into(), show_all: true, ..Default::default() };
        state.all_files = vec![hit(Kind::File, "file", 1.0); 8];
        assert!(!state.wheel(-15));
        assert!(state.wheel(-25));
        assert_eq!(state.selected, 1);
        assert!(state.wheel(-120));
        assert_eq!(state.selected, 4);
        assert!(state.wheel(40));
        assert_eq!(state.selected, 3);
    }

    #[test]
    fn best_match_is_lifted_out_of_its_group() {
        let s = build_sections(vec![hit(Kind::App, "a", 9.0), hit(Kind::Setting, "s", 5.0)], vec![], 0, FilesState::Ready);
        assert_eq!(s.best.as_ref().unwrap().title, "a");
        let kinds: Vec<Kind> = s.groups.iter().map(|(k, _)| *k).collect();
        assert_eq!(kinds, vec![Kind::Setting]);
    }

    #[test]
    fn groups_follow_the_fixed_order_and_caps() {
        let mut hits: Vec<Hit> = (0..6).map(|i| hit(Kind::App, &format!("app{i}"), 30.0 - i as f32)).collect();
        hits.push(hit(Kind::Window, "w", 1.0));
        hits.push(hit(Kind::Command, "c", 1.5));
        let files: Vec<Hit> = (0..10).map(|i| hit(Kind::File, &format!("f{i}"), 20.0 - i as f32)).collect();
        let s = build_sections(hits, files, 10, FilesState::Ready);
        let shape: Vec<(Kind, usize)> = s.groups.iter().map(|(k, v)| (*k, v.len())).collect();
        assert_eq!(shape, vec![(Kind::App, 4), (Kind::File, 5), (Kind::Window, 1), (Kind::Command, 1)]);
        assert_eq!(s.best.as_ref().unwrap().title, "app0");
        assert_eq!(s.groups[0].1[0].title, "app1");
    }

    #[test]
    fn folders_join_the_files_group() {
        let s = build_sections(vec![], vec![hit(Kind::Folder, "d", 9.0), hit(Kind::File, "f", 8.0), hit(Kind::File, "g", 7.0)], 3, FilesState::Ready);
        assert_eq!(s.best.as_ref().unwrap().title, "d");
        assert_eq!(s.groups.len(), 1);
        assert_eq!(s.groups[0].0, Kind::File);
    }

    #[test]
    fn an_unmatched_query_never_opens_settings_by_default() {
        let mut state = SearchState { query: "unmatched".into(), ..Default::default() };
        for status in [FilesState::Off, FilesState::NeedsInstalledCopy, FilesState::NeedsUpdate] {
            state.begin_query(Vec::new(), status);
            state.move_selection(0);
            assert_eq!(state.selected_row(), None);
            state.move_selection(1);
            assert_eq!(state.selected_row(), Some(RowRef::FilesStatus));
            state.move_selection(-1);
            assert_eq!(state.selected_row(), None);
        }
    }

    #[test]
    fn files_off_shows_a_single_status_row() {
        let s = build_sections(vec![], vec![], 0, FilesState::Off);
        let state = SearchState { query: "x".into(), sections: s, ..SearchState::default() };
        assert_eq!(state.rows(), vec![RowRef::FilesStatus]);
    }

    #[test]
    fn pending_files_never_supply_the_best_match() {
        let s = build_sections(vec![hit(Kind::App, "a", 5.0)], vec![hit(Kind::File, "stale", 50.0)], 1, FilesState::Pending);
        assert_eq!(s.best.as_ref().unwrap().title, "a");
        assert_eq!(s.groups[0].0, Kind::File);
    }

    #[test]
    fn show_all_appears_when_more_files_match_than_fit() {
        let files: Vec<Hit> = (0..5).map(|i| hit(Kind::File, &format!("f{i}"), 10.0 - i as f32)).collect();
        let s = build_sections(vec![hit(Kind::App, "a", 50.0)], files, 2_418, FilesState::Ready);
        let state = SearchState { query: "x".into(), sections: s, ..SearchState::default() };
        let rows = state.rows();
        assert_eq!(rows[0], RowRef::Best);
        assert!(rows.contains(&RowRef::ShowAll));
        assert_eq!(rows.iter().filter(|r| matches!(r, RowRef::Group(0, _))).count(), 5);
    }

    #[test]
    fn selection_starts_at_best_and_stays_in_bounds() {
        let s = build_sections(vec![hit(Kind::App, "a", 9.0), hit(Kind::App, "b", 8.0), hit(Kind::Setting, "s", 5.0)], vec![], 0, FilesState::Ready);
        let mut state = SearchState { query: "x".into(), sections: s, ..SearchState::default() };
        assert_eq!(state.selected_row(), Some(RowRef::Best));
        state.move_selection(-1);
        assert_eq!(state.selected, 0);
        state.move_selection(10);
        assert_eq!(state.selected_row(), Some(RowRef::Group(1, 0)));
        state.move_selection(-1);
        assert_eq!(state.selected_row(), Some(RowRef::Group(0, 0)));
    }

    #[test]
    fn show_all_lists_every_loaded_file() {
        let mut state = SearchState { query: "x".into(), show_all: true, ..SearchState::default() };
        state.all_files = (0..3).map(|i| hit(Kind::File, &format!("f{i}"), 1.0)).collect();
        assert_eq!(state.rows(), vec![RowRef::AllFile(0), RowRef::AllFile(1), RowRef::AllFile(2)]);
        state.move_selection(2);
        assert_eq!(state.hit(RowRef::AllFile(2)).unwrap().title, "f2");
        assert_eq!(state.hit(state.selected_row().unwrap()).unwrap().title, "f2");
    }

    #[test]
    fn focused_empty_field_shows_suggestions_without_file_setup() {
        let mut state = SearchState::default();
        state.editor.focused = true;
        state.suggest(vec![hit(Kind::File, "note.txt", 1.)]);
        assert_eq!(state.rows(), vec![RowRef::Group(0, 0)]);
        assert!(state.sections.best.is_none());
    }

    #[test]
    fn an_empty_query_has_no_rows() {
        assert!(SearchState::default().rows().is_empty());
    }
}
