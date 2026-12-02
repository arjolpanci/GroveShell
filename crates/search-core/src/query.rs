//! Parsing what the user typed, and matching it against names.

/// A parsed query. Every field is case-folded with [`fold`].
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Query {
    /// Words matched against a name. All must match.
    pub words: Vec<String>,
    /// Words containing `\`, matched against a full path instead.
    pub path_words: Vec<String>,
    /// Extensions from `ext:a;b`, without the dot.
    pub extensions: Vec<String>,
}

impl Query {
    pub fn parse(text: &str) -> Query {
        let mut q = Query::default();
        for raw in text.split_whitespace() {
            let word = fold(raw);
            if let Some(list) = word.strip_prefix("ext:") {
                q.extensions.extend(
                    list.split(';')
                        .map(|e| e.trim_start_matches('.'))
                        .filter(|e| !e.is_empty())
                        .map(str::to_string),
                );
            } else if word.contains('\\') {
                q.path_words.push(word);
            } else {
                q.words.push(word);
            }
        }
        q
    }

    /// Nothing to search for.
    pub fn is_empty(&self) -> bool {
        self.words.is_empty() && self.path_words.is_empty() && self.extensions.is_empty()
    }
}

/// How well a word matched, weakest first.
#[derive(Copy, Clone, PartialEq, Eq, PartialOrd, Ord, Debug)]
pub enum MatchKind {
    Substring,
    WordStart,
    Prefix,
    Whole,
}

/// Case folding for queries and haystacks alike: full Unicode lowercase.
pub fn fold(s: &str) -> String {
    s.to_lowercase()
}

/// Characters after which a match counts as the start of a word.
fn is_separator(c: char) -> bool {
    matches!(c, ' ' | '-' | '_' | '.' | '(' | ')' | '[' | ']')
}

/// Matches `word` against already-folded text, knowing word starts only
/// from separators.
pub fn match_word(haystack_lower: &str, word: &str) -> Option<MatchKind> {
    match_at(haystack_lower, word, |_| false)
}

/// Like [`match_word`], but also treats a lower-to-upper case change in
/// `original` (`MyReport`) as a word start. `folded` must be
/// `fold(original)`.
pub fn match_word_bounded(original: &str, folded: &str, word: &str) -> Option<MatchKind> {
    // Byte offsets in `folded` where `original` switches from lower to
    // upper case. Folding is done char by char to keep the offsets in
    // step; if that disagrees with `folded` (context-dependent folds),
    // camel boundaries are simply not used.
    let mut camel = Vec::new();
    let mut offset = 0;
    let mut previous_lower = false;
    for c in original.chars() {
        if previous_lower && c.is_uppercase() {
            camel.push(offset);
        }
        previous_lower = c.is_lowercase();
        offset += c.to_lowercase().map(char::len_utf8).sum::<usize>();
    }
    if offset != folded.len() {
        camel.clear();
    }
    match_at(folded, word, |i| camel.binary_search(&i).is_ok())
}

fn match_at(haystack: &str, word: &str, is_camel_start: impl Fn(usize) -> bool) -> Option<MatchKind> {
    if word.is_empty() {
        return None;
    }
    if haystack == word {
        return Some(MatchKind::Whole);
    }
    if haystack.starts_with(word) {
        return Some(MatchKind::Prefix);
    }
    let mut best = None;
    for (i, _) in haystack.match_indices(word) {
        let after_separator = haystack[..i].chars().next_back().is_some_and(is_separator);
        if after_separator || is_camel_start(i) {
            return Some(MatchKind::WordStart);
        }
        best = Some(MatchKind::Substring);
    }
    best
}

/// Matches every name word of `query` against a folded name. The result
/// is the weakest word's match, or `None` if any word misses or the query
/// has no name words.
pub fn match_name(name_lower: &str, query: &Query) -> Option<MatchKind> {
    if query.words.is_empty() {
        return None;
    }
    query.words.iter().map(|w| match_word(name_lower, w)).try_fold(MatchKind::Whole, |acc, m| m.map(|m| acc.min(m)))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_splits_words_and_lowercases() {
        let q = Query::parse("Q3  Report");
        assert_eq!(q.words, vec!["q3", "report"]);
    }

    #[test]
    fn parse_routes_backslash_words_to_path_words() {
        let q = Query::parse(r"work\fin rep");
        assert_eq!(q.path_words, vec![r"work\fin"]);
        assert_eq!(q.words, vec!["rep"]);
    }

    #[test]
    fn parse_reads_ext_filters() {
        let q = Query::parse("rep ext:PDF;docx");
        assert_eq!(q.extensions, vec!["pdf", "docx"]);
        assert_eq!(q.words, vec!["rep"]);
    }

    #[test]
    fn parse_tolerates_odd_input() {
        assert!(Query::parse("   ").is_empty());
        assert!(Query::parse("ext:").extensions.is_empty());
        assert!(Query::parse("ext:").is_empty());
        assert_eq!(Query::parse(r"\").path_words, vec![r"\"]);
    }

    #[test]
    fn fold_handles_unicode() {
        assert_eq!(fold("ÉTÉ Straße"), "été straße");
    }

    #[test]
    fn match_kinds_are_ordered() {
        assert_eq!(match_word("report", "report"), Some(MatchKind::Whole));
        assert_eq!(match_word("report.docx", "rep"), Some(MatchKind::Prefix));
        assert_eq!(match_word("q3 report", "rep"), Some(MatchKind::WordStart));
        assert_eq!(match_word("prepare", "rep"), Some(MatchKind::Substring));
        assert_eq!(match_word("abc", "rep"), None);
        assert!(MatchKind::Whole > MatchKind::Prefix);
        assert!(MatchKind::WordStart > MatchKind::Substring);
    }

    #[test]
    fn camel_case_is_a_word_start() {
        assert_eq!(match_word_bounded("MyReport", "myreport", "rep"), Some(MatchKind::WordStart));
        assert_eq!(match_word_bounded("Myreport", "myreport", "rep"), Some(MatchKind::Substring));
    }

    #[test]
    fn every_word_must_match_and_weakest_wins() {
        let q = Query::parse("rep q3");
        assert_eq!(match_name("q3 report", &q), Some(MatchKind::WordStart));
        assert_eq!(match_name("report", &q), None);
    }

    #[test]
    fn a_query_without_name_words_matches_nothing_by_name() {
        assert_eq!(match_name("anything", &Query::parse("")), None);
    }

    #[test]
    fn long_and_accented_queries_do_not_panic() {
        let long = "é".repeat(64);
        let q = Query::parse(&long);
        assert_eq!(match_name(&fold(&long), &q), Some(MatchKind::Whole));
        assert_eq!(match_word_bounded("ÉtéReport", &fold("ÉtéReport"), "rep"), Some(MatchKind::WordStart));
    }
}
