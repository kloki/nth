//! The session picker: which saved session to pick back up. Opened over the
//! prompt by `/resume`, it waits for the list if it isn't in yet.

mod view;

use std::path::{Path, PathBuf};

use nth_session::{Summary, store::age};
use uuid::Uuid;
pub use view::draw;

use crate::{fuzzy::Filter, status};

#[derive(Debug)]
pub struct SessionPicker {
    /// The session in use, marked in the list.
    current: Uuid,
    /// The main checkout of the repository in use, or the directory outside
    /// one: the sessions with this `state_root` are this repository's.
    root: PathBuf,
    /// Whether only this repository's sessions are listed. Kept outside
    /// `State`, so it can be set while the list is still loading.
    repo_only: bool,
    state: State,
}

#[derive(Debug)]
enum State {
    Loading,
    Failed(String),
    Ready {
        sessions: Vec<Summary>,
        filter: Filter,
        /// The sessions in scope matching the filter, best first, as
        /// indices into `sessions`.
        shown: Vec<usize>,
        /// Whether the query named `shown` by id, so no character of a
        /// title or a place is marked as matched.
        by_id: bool,
        /// The highlighted session, an index into `shown`.
        selected: usize,
    },
}

impl SessionPicker {
    pub fn new(current: Uuid, root: PathBuf) -> Self {
        Self {
            current,
            root,
            repo_only: false,
            state: State::Loading,
        }
    }

    /// Fills in the list, newest first, highlighting the newest.
    pub fn load(&mut self, sessions: Result<Vec<Summary>, String>) {
        self.state = match sessions {
            Ok(sessions) => State::Ready {
                sessions,
                shown: Vec::new(),
                filter: Filter::default(),
                by_id: false,
                selected: 0,
            },
            Err(error) => State::Failed(error),
        };
        self.refilter(|_| {});
    }

    /// Switches between every session and this repository's. The query
    /// stays, and so does the highlight while its session is still listed.
    pub fn toggle_repo(&mut self) {
        let chosen = self.chosen();
        self.repo_only = !self.repo_only;
        self.refilter(|_| {});
        if let State::Ready {
            sessions,
            shown,
            selected,
            ..
        } = &mut self.state
        {
            *selected = shown
                .iter()
                .position(|&i| Some(sessions[i].id) == chosen)
                .unwrap_or(0);
        }
    }

    pub fn next(&mut self) {
        if let State::Ready {
            shown, selected, ..
        } = &mut self.state
            && !shown.is_empty()
        {
            *selected = (*selected + 1) % shown.len();
        }
    }

    pub fn prev(&mut self) {
        if let State::Ready {
            shown, selected, ..
        } = &mut self.state
            && !shown.is_empty()
        {
            *selected = (*selected + shown.len() - 1) % shown.len();
        }
    }

    /// Narrows the list by one more character of the query.
    pub fn insert(&mut self, c: char) {
        self.refilter(|filter| filter.push(c));
    }

    /// Pasted text, as if typed; line breaks and other control characters
    /// are dropped, so a copied id with its newline still finds it.
    pub fn insert_str(&mut self, text: &str) {
        self.refilter(|filter| {
            for c in text.chars().filter(|c| !c.is_control()) {
                filter.push(c);
            }
        });
    }

    pub fn backspace(&mut self) {
        self.refilter(Filter::pop);
    }

    /// Empties the query; false when it already was.
    pub fn clear_query(&mut self) -> bool {
        let State::Ready { filter, .. } = &self.state else {
            return false;
        };
        if filter.is_empty() {
            return false;
        }
        self.refilter(Filter::clear);
        true
    }

    /// Changes the query and matches the sessions again, highlighting the
    /// best match. A query that names sessions by id shows those; anything
    /// else, an id that names none too, is matched fuzzily. Sessions out of
    /// scope are left out of either.
    fn refilter(&mut self, change: impl FnOnce(&mut Filter)) {
        if let State::Ready {
            sessions,
            filter,
            shown,
            by_id,
            selected,
        } = &mut self.state
        {
            change(filter);
            let in_scope = |&i: &usize| in_scope(&sessions[i], &self.root, self.repo_only);
            let mut named = named_by_id(sessions, filter.query());
            named.retain(in_scope);
            *by_id = !named.is_empty();
            *shown = if *by_id {
                named
            } else {
                let home = std::env::var("HOME").ok();
                let haystacks: Vec<String> = sessions
                    .iter()
                    .map(|s| haystack(s, home.as_deref()))
                    .collect();
                let mut ranked = filter.rank(haystacks.iter().map(String::as_str));
                ranked.retain(in_scope);
                ranked
            };
            *selected = 0;
        }
    }

    /// The highlighted session.
    pub fn chosen(&self) -> Option<Uuid> {
        match &self.state {
            State::Ready {
                sessions,
                shown,
                selected,
                ..
            } => shown
                .get(*selected)
                .and_then(|&i| sessions.get(i))
                .map(|s| s.id),
            _ => None,
        }
    }
}

/// Whether `session` is listed at all, whatever the query.
fn in_scope(session: &Summary, root: &Path, repo_only: bool) -> bool {
    !repo_only || session.state_root == root
}

/// The fewest hex digits a query needs to be read as the start of an id:
/// the first group of a hyphenated one. Fewer would catch words and
/// numbers typed to find a title.
const ID_PREFIX: usize = 8;

/// The sessions `query` names by id, as indices into `sessions` in their
/// order: the one whose whole id it is, or else those whose id starts with
/// it. Empty when it is neither a whole id nor `ID_PREFIX` hex digits or
/// more (hyphens ignored).
fn named_by_id(sessions: &[Summary], query: &str) -> Vec<usize> {
    let query = query.trim();
    if let Ok(id) = Uuid::try_parse(query) {
        return positions(sessions, |s| s.id == id);
    }
    if !query.chars().all(|c| c.is_ascii_hexdigit() || c == '-') {
        return Vec::new();
    }
    let digits: String = query
        .chars()
        .filter(char::is_ascii_hexdigit)
        .map(|c| c.to_ascii_lowercase())
        .collect();
    if digits.len() < ID_PREFIX {
        return Vec::new();
    }
    positions(sessions, |s| s.id.simple().to_string().starts_with(&digits))
}

fn positions(sessions: &[Summary], wanted: impl Fn(&Summary) -> bool) -> Vec<usize> {
    (0..sessions.len())
        .filter(|&i| wanted(&sessions[i]))
        .collect()
}

/// What the filter matches a session by: its title, then where it runs.
fn haystack(session: &Summary, home: Option<&str>) -> String {
    format!("{} {}", session.title, status::place(&session.cwd, home))
}

#[cfg(test)]
pub(crate) mod tests {
    use std::time::{Duration, SystemTime};

    use super::*;

    pub(crate) fn summary(title: &str, secs_ago: u64) -> Summary {
        Summary {
            id: Uuid::new_v4(),
            title: title.into(),
            renamed: false,
            cwd: "/repo".into(),
            origin: None,
            state_root: "/repo".into(),
            model: "glm".into(),
            updated_at: SystemTime::now() - Duration::from_secs(secs_ago),
        }
    }

    #[test]
    fn opens_on_the_newest_and_wraps_around() {
        let sessions = vec![summary("new", 1), summary("old", 100)];
        let ids: Vec<_> = sessions.iter().map(|s| s.id).collect();
        let mut picker = SessionPicker::new(Uuid::new_v4(), "/repo".into());
        assert_eq!(picker.chosen(), None);

        picker.load(Ok(sessions));
        assert_eq!(picker.chosen(), Some(ids[0]));
        picker.prev();
        assert_eq!(picker.chosen(), Some(ids[1]));
        picker.next();
        assert_eq!(picker.chosen(), Some(ids[0]));
    }

    #[test]
    fn typing_narrows_to_the_best_match() {
        let sessions = vec![summary("fix the parser", 1), summary("fuzzy pickers", 100)];
        let ids: Vec<_> = sessions.iter().map(|s| s.id).collect();
        let mut picker = SessionPicker::new(Uuid::new_v4(), "/repo".into());
        picker.load(Ok(sessions));

        for c in "pick".chars() {
            picker.insert(c);
        }
        assert_eq!(picker.chosen(), Some(ids[1]));
        picker.insert('z');
        assert_eq!(picker.chosen(), None);
        assert!(picker.clear_query());
        assert!(!picker.clear_query());
        assert_eq!(picker.chosen(), Some(ids[0]));
    }

    fn with_id(title: &str, id: &str) -> Summary {
        Summary {
            id: Uuid::parse_str(id).expect("an id"),
            ..summary(title, 1)
        }
    }

    fn typed(sessions: Vec<Summary>, query: &str) -> SessionPicker {
        let mut picker = SessionPicker::new(Uuid::new_v4(), "/repo".into());
        picker.load(Ok(sessions));
        for c in query.chars() {
            picker.insert(c);
        }
        picker
    }

    fn shown(picker: &SessionPicker) -> Vec<String> {
        let State::Ready {
            sessions, shown, ..
        } = &picker.state
        else {
            panic!("not ready");
        };
        shown.iter().map(|&i| sessions[i].title.clone()).collect()
    }

    const A: &str = "3f2a1b4c-0000-4000-8000-000000000001";
    const B: &str = "3f2a1b4c-0000-4000-8000-000000000002";
    const C: &str = "3f2a1b49-0000-4000-8000-000000000003";

    fn listed() -> Vec<Summary> {
        vec![
            with_id("alpha", A),
            with_id("bravo", B),
            with_id("charlie", C),
            summary("build 3f2a1b4", 1),
        ]
    }

    #[test]
    fn a_whole_id_finds_its_session_whatever_its_title() {
        for query in [B.to_string(), B.to_uppercase(), format!("  {B} ")] {
            let picker = typed(listed(), &query);
            assert_eq!(shown(&picker), ["bravo"], "{query:?}");
            assert_eq!(picker.chosen(), Some(Uuid::parse_str(B).unwrap()));
        }
    }

    #[test]
    fn a_pasted_id_with_its_newline_finds_its_session() {
        let mut picker = typed(listed(), "");
        picker.insert_str(&format!("{C}\n"));
        assert_eq!(shown(&picker), ["charlie"]);
    }

    #[test]
    fn eight_hex_digits_match_the_start_of_ids_in_listing_order() {
        for query in ["3f2a1b4c", "3F2A1B4C", "3f2a1b4c-00", "3f2a1b4c00"] {
            assert_eq!(
                shown(&typed(listed(), query)),
                ["alpha", "bravo"],
                "{query}"
            );
        }
        assert_eq!(shown(&typed(listed(), "3f2a1b49")), ["charlie"]);
    }

    #[test]
    fn seven_hex_digits_are_matched_fuzzily() {
        let picker = typed(listed(), "3f2a1b4");
        assert_eq!(shown(&picker), ["build 3f2a1b4"]);
        let State::Ready { by_id, .. } = picker.state else {
            panic!("not ready");
        };
        assert!(!by_id);
    }

    #[test]
    fn hex_that_names_no_session_still_finds_titles() {
        let mut sessions = listed();
        sessions.push(summary("issue 20261205", 1));
        assert_eq!(shown(&typed(sessions, "20261205")), ["issue 20261205"]);
        // A well-formed id that no listed session has is just text.
        let mut sessions = listed();
        let unlisted = "00000000-0000-4000-8000-000000000009";
        sessions.push(summary(&format!("about {unlisted}"), 1));
        assert_eq!(
            shown(&typed(sessions, unlisted)),
            [format!("about {unlisted}")]
        );
        assert_eq!(shown(&typed(listed(), "alpha")), ["alpha"]);
    }

    /// `session` as another repository's.
    pub(crate) fn elsewhere(session: Summary) -> Summary {
        Summary {
            state_root: "/other".into(),
            ..session
        }
    }

    #[test]
    fn the_repo_scope_keeps_the_query_and_the_order() {
        let sessions = vec![
            summary("parser one", 1),
            elsewhere(summary("parser two", 2)),
            summary("docs", 3),
            summary("parser three", 4),
        ];
        let mut picker = typed(sessions, "");
        picker.toggle_repo();
        assert_eq!(shown(&picker), ["parser one", "docs", "parser three"]);
        picker.toggle_repo();
        assert_eq!(shown(&picker).len(), 4);

        picker.insert_str("parser");
        let all = shown(&picker);
        assert_eq!(all.len(), 3);
        picker.toggle_repo();
        let own: Vec<_> = all.iter().filter(|t| *t != "parser two").collect();
        assert_eq!(shown(&picker).iter().collect::<Vec<_>>(), own);
        // Typing on stays in scope.
        picker.insert_str(" two");
        assert_eq!(picker.chosen(), None);
        picker.toggle_repo();
        assert_eq!(shown(&picker), ["parser two"]);
    }

    #[test]
    fn an_id_from_another_repo_is_not_shown_while_scoped() {
        let sessions = vec![with_id("alpha", A), elsewhere(with_id("bravo", B))];
        let mut picker = typed(sessions.clone(), "3f2a1b4c");
        assert_eq!(shown(&picker), ["alpha", "bravo"]);
        picker.toggle_repo();
        assert_eq!(shown(&picker), ["alpha"]);

        let mut picker = typed(sessions, B);
        picker.toggle_repo();
        assert_eq!(picker.chosen(), None);
        picker.toggle_repo();
        assert_eq!(shown(&picker), ["bravo"]);
    }

    #[test]
    fn toggling_keeps_the_highlighted_session_while_it_is_listed() {
        let sessions = vec![
            elsewhere(summary("theirs", 1)),
            summary("first", 2),
            summary("second", 3),
        ];
        let ids: Vec<_> = sessions.iter().map(|s| s.id).collect();
        let mut picker = typed(sessions, "");
        picker.prev();
        assert_eq!(picker.chosen(), Some(ids[2]));
        picker.toggle_repo();
        assert_eq!(picker.chosen(), Some(ids[2]));
        picker.toggle_repo();
        assert_eq!(picker.chosen(), Some(ids[2]));

        picker.next();
        assert_eq!(picker.chosen(), Some(ids[0]));
        picker.toggle_repo();
        assert_eq!(picker.chosen(), Some(ids[1]), "gone, so the first row");
    }

    #[test]
    fn toggling_while_loading_scopes_the_list_that_comes() {
        let mut picker = SessionPicker::new(Uuid::new_v4(), "/repo".into());
        picker.toggle_repo();
        picker.load(Ok(vec![
            elsewhere(summary("theirs", 1)),
            summary("ours", 2),
        ]));
        assert_eq!(shown(&picker), ["ours"]);
    }

    #[test]
    fn an_empty_list_chooses_nothing() {
        let mut picker = SessionPicker::new(Uuid::new_v4(), "/repo".into());
        picker.load(Ok(Vec::new()));
        picker.next();

        assert_eq!(picker.chosen(), None);
    }
}
