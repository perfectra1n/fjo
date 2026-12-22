//! State filters and sort orders.

use std::fmt;

use clap::ValueEnum;
use forgejo_model::{NotificationThread, PullRequest, StateType};
use serde::Serialize;

/// Which items a list shows: `open` (the default), `closed`, or `all`.
///
/// The variants carry no doc comments on purpose: clap would print them as a "Possible values"
/// list in `--help`, where every list flag shows a one-line `[possible values: ..]` instead.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, ValueEnum)]
pub enum StateFilter {
    #[default]
    Open,
    Closed,
    All,
}

impl StateFilter {
    /// The `state` query value Forgejo's list endpoints take.
    pub fn as_query(self) -> &'static str {
        match self {
            Self::Open => "open",
            Self::Closed => "closed",
            Self::All => "all",
        }
    }
}

impl fmt::Display for StateFilter {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_query())
    }
}

/// Which of the issue routes' two kinds a list shows: `issues` (the default everywhere),
/// `pulls`, or `all`. `GET /issues` answers with pull requests too unless told otherwise.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, ValueEnum)]
pub enum IssueKind {
    #[default]
    Issues,
    Pulls,
    All,
}

impl IssueKind {
    /// The `type` query value, or `None` for both kinds (the parameter left out).
    pub fn as_query(self) -> Option<&'static str> {
        match self {
            Self::Issues => Some("issues"),
            Self::Pulls => Some("pulls"),
            Self::All => None,
        }
    }

    /// Whether the list may hold pull requests.
    pub fn includes_pulls(self) -> bool {
        match self {
            Self::Issues => false,
            Self::Pulls | Self::All => true,
        }
    }

    /// What one row of the list is called, singular and plural.
    pub fn noun(self) -> (&'static str, &'static str) {
        match self {
            Self::Issues => ("issue", "issues"),
            Self::Pulls => ("pull request", "pull requests"),
            Self::All => ("issue or pull request", "issues and pull requests"),
        }
    }
}

/// The state an issue, pull request or milestone can be set to.
#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum OpenClosed {
    Open,
    Closed,
}

impl OpenClosed {
    /// The wire value.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Open => "open",
            Self::Closed => "closed",
        }
    }
}

impl fmt::Display for OpenClosed {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// A filter that names one state converts to it; `all` does not, since nothing can be set to it.
impl TryFrom<StateFilter> for OpenClosed {
    type Error = StateFilter;

    fn try_from(filter: StateFilter) -> Result<Self, Self::Error> {
        match filter {
            StateFilter::Open => Ok(Self::Open),
            StateFilter::Closed => Ok(Self::Closed),
            StateFilter::All => Err(filter),
        }
    }
}

/// Which pull requests `pr list` shows: `open` (the default), `closed`, `merged`, or `all`.
///
/// `merged` is not a state Forgejo has: a merged pull request is a closed one with `merged: true`.
/// So `merged` asks the server for `closed` and keeps the merged ones, and `closed` asks for
/// `closed` and keeps the rest; see [`PrStateFilter::server_state`] and
/// [`PrStateFilter::admits`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, ValueEnum)]
pub enum PrStateFilter {
    #[default]
    Open,
    Closed,
    Merged,
    All,
}

impl PrStateFilter {
    /// The `state` the list endpoint understands: `merged` lives under `closed`.
    pub fn server_state(self) -> StateFilter {
        match self {
            Self::Open => StateFilter::Open,
            Self::Closed | Self::Merged => StateFilter::Closed,
            Self::All => StateFilter::All,
        }
    }

    /// Whether the server's answer needs filtering here, because [`Self::server_state`] is
    /// broader than the filter.
    pub fn filters_locally(self) -> bool {
        match self {
            Self::Closed | Self::Merged => true,
            Self::Open | Self::All => false,
        }
    }

    /// Whether a pull request in state `s` belongs in the list.
    ///
    /// `closed` means "closed *and not merged*": the only reading that makes `closed` and
    /// `merged` two useful, disjoint answers rather than one being a superset of the other.
    pub fn admits(self, s: PrState) -> bool {
        match self {
            Self::Open => matches!(s, PrState::Open | PrState::Draft),
            Self::Closed => s == PrState::Closed,
            Self::Merged => s == PrState::Merged,
            Self::All => true,
        }
    }

    /// The word, as typed.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Open => "open",
            Self::Closed => "closed",
            Self::Merged => "merged",
            Self::All => "all",
        }
    }
}

impl fmt::Display for PrStateFilter {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// Where a pull request is: `open`, `draft`, `merged` or `closed`.
///
/// **`merged` is not a state Forgejo has.** `PullRequest.state` is `open`/`closed`, and a merged
/// pull request is a closed one with `merged: true`. Collapsing that into one word here is what
/// lets the table column, `-s/--state merged`, and the detail view all agree.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PrState {
    Open,
    Draft,
    Merged,
    Closed,
}

impl PrState {
    /// The word the table and the detail view print.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Open => "open",
            Self::Draft => "draft",
            Self::Merged => "merged",
            Self::Closed => "closed",
        }
    }

    /// Whether it can still be merged: open, a draft included.
    pub fn is_open(self) -> bool {
        matches!(self, Self::Open | Self::Draft)
    }
}

impl From<&PullRequest> for PrState {
    fn from(pr: &PullRequest) -> Self {
        if pr.merged {
            Self::Merged
        } else if pr.state == StateType::Closed {
            Self::Closed
        } else if pr.draft {
            Self::Draft
        } else {
            Self::Open
        }
    }
}

impl fmt::Display for PrState {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// A notification thread's state: `unread`, `read` or `pinned` (a pinned thread is also unread).
///
/// These are the `status-types` and `to-status` values Forgejo's notification routes take; there is
/// no `unpinned`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum)]
pub enum ThreadState {
    Unread,
    Read,
    Pinned,
}

impl ThreadState {
    /// The wire value.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Unread => "unread",
            Self::Read => "read",
            Self::Pinned => "pinned",
        }
    }
}

impl fmt::Display for ThreadState {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// `NotificationThread` reports two booleans rather than a state, and `pinned` wins.
impl From<&NotificationThread> for ThreadState {
    fn from(n: &NotificationThread) -> Self {
        match (n.pinned, n.unread) {
            (true, _) => Self::Pinned,
            (false, true) => Self::Unread,
            (false, false) => Self::Read,
        }
    }
}

/// What a notification thread is about, as `--type` takes it: the API's `subject-type`.
///
/// No `commit`: Forgejo keeps threads about commits, but its filter drops a type it does not know,
/// and it knows only these three, so asking for commits would list everything.
#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum)]
pub enum SubjectKind {
    Issue,
    Pull,
    Repository,
}

impl SubjectKind {
    /// The `subject-type` query value. (A thread *reports* its type capitalised, `Issue`; the
    /// filter takes it lower-case.)
    pub fn as_query(self) -> &'static str {
        match self {
            Self::Issue => "issue",
            Self::Pull => "pull",
            Self::Repository => "repository",
        }
    }
}

/// Ascending or descending, as a search endpoint's `order` takes it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum)]
pub enum SortOrder {
    Asc,
    Desc,
}

impl SortOrder {
    /// The `order` query value.
    pub fn as_query(self) -> &'static str {
        match self {
            Self::Asc => "asc",
            Self::Desc => "desc",
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Bug this prevents: a variant whose clap name and wire value drift apart, so the flag
    /// accepts one word and the request sends another.
    #[test]
    fn clap_names_are_the_wire_values() {
        for v in StateFilter::value_variants() {
            let name = v.to_possible_value().map(|p| p.get_name().to_owned());
            assert_eq!(name.as_deref(), Some(v.as_query()));
        }
        for v in OpenClosed::value_variants() {
            let name = v.to_possible_value().map(|p| p.get_name().to_owned());
            assert_eq!(name.as_deref(), Some(v.as_str()));
            assert_eq!(serde_json::to_value(v).ok(), Some(serde_json::json!(v.as_str())));
        }
        for v in PrStateFilter::value_variants() {
            let name = v.to_possible_value().map(|p| p.get_name().to_owned());
            assert_eq!(name.as_deref(), Some(v.as_str()));
        }
        for v in ThreadState::value_variants() {
            let name = v.to_possible_value().map(|p| p.get_name().to_owned());
            assert_eq!(name.as_deref(), Some(v.as_str()));
        }
        for v in SubjectKind::value_variants() {
            let name = v.to_possible_value().map(|p| p.get_name().to_owned());
            assert_eq!(name.as_deref(), Some(v.as_query()));
        }
        for v in SortOrder::value_variants() {
            let name = v.to_possible_value().map(|p| p.get_name().to_owned());
            assert_eq!(name.as_deref(), Some(v.as_query()));
        }
    }

    #[test]
    fn only_a_single_state_converts_to_one_to_set() {
        assert_eq!(OpenClosed::try_from(StateFilter::Open), Ok(OpenClosed::Open));
        assert_eq!(OpenClosed::try_from(StateFilter::Closed), Ok(OpenClosed::Closed));
        assert_eq!(OpenClosed::try_from(StateFilter::All), Err(StateFilter::All));
    }

    /// The flag is as strict as the string list it replaced.
    #[test]
    fn an_unknown_state_is_still_rejected() {
        assert!(StateFilter::from_str("merged", false).is_err());
        assert!(SortOrder::from_str("up", false).is_err());
        assert!(PrStateFilter::from_str("draft", false).is_err());
        assert!(ThreadState::from_str("unpinned", false).is_err());
    }

    fn pr(state: StateType, merged: bool, draft: bool) -> PullRequest {
        PullRequest { state, merged, draft, ..PullRequest::default() }
    }

    #[test]
    fn a_pull_request_reads_as_one_of_four_states() {
        assert_eq!(PrState::from(&pr(StateType::Closed, true, false)), PrState::Merged);
        assert_eq!(PrState::from(&pr(StateType::Closed, false, false)), PrState::Closed);
        assert_eq!(PrState::from(&pr(StateType::Open, false, false)), PrState::Open);
        assert_eq!(PrState::from(&pr(StateType::Open, false, true)), PrState::Draft);
        assert_eq!(PrState::Draft.to_string(), "draft");
    }

    /// Bug this prevents: `-s merged` sent to the server, which answers an empty list.
    #[test]
    fn merged_is_asked_for_as_closed_and_filtered_here() {
        assert_eq!(PrStateFilter::Merged.server_state(), StateFilter::Closed);
        assert_eq!(PrStateFilter::Closed.server_state(), StateFilter::Closed);
        assert_eq!(PrStateFilter::Open.server_state(), StateFilter::Open);
        assert_eq!(PrStateFilter::All.server_state(), StateFilter::All);
        assert!(PrStateFilter::Merged.admits(PrState::Merged));
        assert!(!PrStateFilter::Merged.admits(PrState::Closed));
        assert!(PrStateFilter::Closed.admits(PrState::Closed));
        assert!(!PrStateFilter::Closed.admits(PrState::Merged));
        assert!(PrStateFilter::Open.admits(PrState::Draft));
        assert!(PrStateFilter::All.admits(PrState::Merged));
    }
}
