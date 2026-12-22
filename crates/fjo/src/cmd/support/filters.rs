//! The filters of an issue or pull request list that Forgejo leaves out without saying so.
//!
//! Both issue routes take labels and milestones by name and drop a name that does not exist, and
//! the query language of a search skips a login that does not. Each then answers with everything
//! the filter was meant to leave out. So:
//!
//! * in one repository, the names are looked up first ([`RepoFilters::resolve`]), and one that is
//!   not there is refused before anything is listed;
//! * across an instance there is nowhere to look a label up, so the answer is held against the
//!   filter ([`InstanceFilters::kept`]), as it always is against an author ([`by_author`]).
//!
//! What was filtered can still hold an item that does not match: the search index is written from
//! a queue, and an issue whose label was just taken off is found by it a moment longer. Such an
//! item is left out, with a note.

use forgejo_client::{Api, query};
use forgejo_core::error::{Error, ErrorKind, Resource, Result, usage};
use forgejo_core::http::{Paging, redact};
use forgejo_core::types::{RepoSlug, same_name_ci};
use forgejo_model::{Issue, Label, Milestone};

use super::page::Window;
use super::resolve::{self, LABEL, MILESTONE, Matching, Noun, pick};
use super::warn;

/// The names a `-l` or `-m` list holds, as Forgejo reads it: the routes take one comma-separated
/// value, so `-l a,b` is two names, as `-l a -l b` is. A space around a name is not part of it
/// (`-l "a, b"`): Forgejo trims the ends of the whole value only, and would look for ` b`.
///
/// A list without any (`-l ""`, from a variable that was not set) is refused: it would filter
/// nothing.
fn names(flag: &str, list: &[String]) -> Result<Vec<String>> {
    let names: Vec<String> = list.iter().flat_map(|l| split(l)).map(str::to_owned).collect();
    match names.is_empty() && !list.is_empty() {
        true => Err(usage(format!("{flag} was given no name"))),
        false => Ok(names),
    }
}

/// The names of one comma-separated value.
fn split(list: &str) -> impl Iterator<Item = &str> {
    list.split(',').map(str::trim).filter(|name| !name.is_empty())
}

/// The label and milestone filters of a list of one repository, looked up.
///
/// Forgejo compares the names here as they are written, case included, and an item has to carry
/// every label.
#[derive(Debug, Default)]
pub struct RepoFilters {
    labels: Vec<String>,
    /// What to send: titles, or ids where a title does not pick out what it names.
    milestones: Vec<String>,
    /// The milestones those are.
    milestone_ids: Vec<i64>,
    /// A label nobody could look up, and why.
    unread: Option<(String, String)>,
}

impl RepoFilters {
    /// Look up the names of `-l` and `-m` in `slug`: its labels and its organization's, and its
    /// milestones, by title or else by id. One that is not there is a usage error that says which
    /// name is close.
    pub async fn resolve(
        api: &Api,
        slug: &RepoSlug,
        labels: &[String],
        milestones: &[String],
    ) -> Result<Self> {
        let mut found = Self { labels: names("--label", labels)?, ..Self::default() };
        if !found.labels.is_empty() {
            let (repo, org, unread) =
                resolve::usable_labels(api, slug, &found.labels, Matching::Exact).await?;
            let known: Vec<&Label> = repo.iter().chain(&org).collect();
            for name in &found.labels {
                match (known.iter().filter(|l| l.name == *name).count(), &unread) {
                    (0, Some(why)) => found.unread = Some((name.clone(), why.clone())),
                    (0, None) => {
                        let names = known.iter().map(|l| l.name.as_str()).collect();
                        return Err(unknown_in(slug, LABEL, name, names));
                    }
                    (1, _) => {}
                    (n, _) => warn(&format!(
                        "{n} labels are called {name:?}, and Forgejo lists only what carries all \
                         of them"
                    )),
                }
            }
        }
        if !names("--milestone", milestones)?.is_empty() {
            let known = resolve::milestones(api, slug).await?;
            for typed in milestones {
                // A title may hold a comma, which Forgejo would split it at.
                if known.iter().any(|m| m.title == *typed) {
                    found.milestone(&known, typed);
                    continue;
                }
                for name in split(typed) {
                    if !found.milestone(&known, name) {
                        let names = known.iter().map(|m| m.title.as_str()).collect();
                        return Err(unknown_in(slug, MILESTONE, name, names));
                    }
                }
            }
        }
        Ok(found)
    }

    /// Take the milestones called `name`, or the one with that id, as Forgejo does; `false` when
    /// there is none.
    fn milestone(&mut self, known: &[Milestone], name: &str) -> bool {
        let titled: Vec<i64> =
            known.iter().filter(|m| m.title == name).map(|m| m.id.get()).collect();
        match titled.as_slice() {
            [one] if !name.contains(',') => {
                self.milestones.push(name.to_owned());
                self.milestone_ids.push(*one);
            }
            [] => {
                let Some(m) = known.iter().find(|m| m.id.to_string() == name) else { return false };
                self.milestones.push(name.to_owned());
                self.milestone_ids.push(m.id.get());
            }
            // Forgejo would take the first of several with one title.
            several => {
                self.milestones.extend(several.iter().map(i64::to_string));
                self.milestone_ids.extend(several);
            }
        }
        true
    }

    /// The route's `labels`.
    pub fn labels(&self) -> Option<String> {
        joined(&self.labels)
    }

    /// The route's `milestones`.
    pub fn milestones(&self) -> Option<String> {
        joined(&self.milestones)
    }

    /// The items of `found` that match, saying how many did not.
    pub fn kept(&self, found: Vec<Issue>) -> Result<Vec<Issue>> {
        let labelled =
            |i: &Issue| self.labels.iter().all(|name| i.labels.iter().any(|l| l.name == *name));
        if let Some((name, why)) = &self.unread
            && !found.iter().all(labelled)
        {
            return Err(unknown("label", std::slice::from_ref(name), &found).with_hint(why));
        }
        let in_one = |i: &Issue| {
            self.milestone_ids.is_empty()
                || i.milestone.as_ref().is_some_and(|m| self.milestone_ids.contains(&m.id.get()))
        };
        Ok(without_stale(found, |i| labelled(i) && in_one(i)))
    }
}

/// The label and milestone filters of a search across an instance.
///
/// Any of the labels will do there, written exactly, and any of the milestones, whatever the case.
#[derive(Debug)]
pub struct InstanceFilters {
    labels: Vec<String>,
    milestones: Vec<String>,
}

impl InstanceFilters {
    pub fn new(labels: &[String], milestones: &[String]) -> Result<Self> {
        let (labels, milestones) = (names("--label", labels)?, names("--milestone", milestones)?);
        Ok(Self { labels, milestones })
    }

    /// The route's `labels`.
    pub fn labels(&self) -> Option<String> {
        joined(&self.labels)
    }

    /// The route's `milestones`.
    pub fn milestones(&self) -> Option<String> {
        joined(&self.milestones)
    }

    /// Whether an item needs only one of several labels.
    pub fn any_of_several_labels(&self) -> bool {
        self.labels.len() > 1
    }

    /// The items of `found`, `window` of what `asked` answered, that match the filters.
    ///
    /// When one does not, the same search is counted without that filter: the same number of
    /// results says that Forgejo left it out, which is an error naming what does not exist. It
    /// costs nothing while every item matches.
    pub async fn kept(
        &self,
        api: &Api,
        asked: &query::IssueSearchIssuesQuery,
        window: Window,
        found: Vec<Issue>,
    ) -> Result<Vec<Issue>> {
        let whole = !window.skips() && found.len() < window.cap();
        let known = whole.then_some(found.len() as u64);
        let exact =
            |i: &Issue| self.labels.iter().any(|name| i.labels.iter().any(|l| l.name == *name));
        if !self.labels.is_empty() && !found.iter().all(exact) {
            let without = query::IssueSearchIssuesQuery { labels: None, ..asked.clone() };
            if ignored(api, asked, &without, known).await? {
                return Err(unknown("label", &self.labels, &found));
            }
        }
        let in_one = |i: &Issue| {
            self.milestones.is_empty()
                || i.milestone
                    .as_ref()
                    .is_some_and(|m| self.milestones.iter().any(|n| same_name_ci(&m.title, n)))
        };
        if !found.iter().all(in_one) {
            let without = query::IssueSearchIssuesQuery { milestones: None, ..asked.clone() };
            if ignored(api, asked, &without, known).await? {
                return Err(unknown("milestone", &self.milestones, &found));
            }
        }
        // A database that ignores case found `bug` for `Bug`: filtered all the same.
        let labelled = |i: &Issue| {
            self.labels.is_empty()
                || i.labels.iter().any(|l| self.labels.iter().any(|n| same_name_ci(&l.name, n)))
        };
        Ok(without_stale(found, |i| labelled(i) && in_one(i)))
    }
}

/// Whether `asked` finds as much as it does `without` one of its filters. `known` is how much it
/// finds, when that has been counted.
///
/// A count the server does not give is taken as the same: a filter nobody can see working is not
/// passed off as one that did.
async fn ignored(
    api: &Api,
    asked: &query::IssueSearchIssuesQuery,
    without: &query::IssueSearchIssuesQuery,
    known: Option<u64>,
) -> Result<bool> {
    let count = async |q| {
        let (_, info) = api.issue().search_issues_page(q, Paging::limit(1)).await?;
        Ok::<_, Error>(info.total_count)
    };
    let with = match known {
        Some(n) => Some(n),
        None => count(asked).await?,
    };
    let all = count(without).await?;
    Ok(with.zip(all).is_none_or(|(with, all)| with >= all))
}

/// Refuse `found` unless every item is by `login`: nothing is found late under another author, so
/// one item by somebody else says that Forgejo did not search by this one.
pub async fn by_author(api: &Api, login: &str, found: &[Issue]) -> Result<()> {
    let theirs = |i: &Issue| i.user.as_ref().is_some_and(|u| same_name_ci(&u.login, login));
    if found.iter().all(theirs) {
        return Ok(());
    }
    Err(match who_is_missing(api, login).await {
        Some(e) => e,
        None => usage(format!(
            "the server did not search by the author {}: another name in the query may not exist, \
             or the server is too old to know author:",
            redact::name(login)
        )),
    })
}

/// A 404 of a repository's list, which is also Forgejo's answer to an author nobody has: `e`, or
/// that there is no such user when that is what it was about.
pub async fn blame_the_author(api: &Api, e: Error, login: &str) -> Error {
    if !e.answered_not_found() {
        return e;
    }
    who_is_missing(api, login).await.unwrap_or(e)
}

/// Refuse the names a search's own words filter by (`assignee:ada`, `review:ada`) when one does
/// not exist, which Forgejo would skip. One lookup for each, and none for a query without any.
pub async fn users_in_query(api: &Api, words: &[String]) -> Result<()> {
    let mut asked: Vec<String> = Vec::new();
    for name in user_filters(words) {
        if asked.iter().any(|a| same_name_ci(a, &name)) {
            continue;
        }
        if let Some(e) = who_is_missing(api, &name).await {
            return Err(e);
        }
        asked.push(name);
    }
    Ok(())
}

/// The users the words of a query filter by, whatever the filter.
fn user_filters(words: &[String]) -> Vec<String> {
    const BY: &[&str] = &["author:", "assignee:", "review:", "mentions:"];
    terms(&words.join(" "))
        .iter()
        .filter_map(|t| BY.iter().find_map(|by| t.strip_prefix(by)))
        .filter(|name| !name.is_empty())
        .map(str::to_owned)
        .collect()
}

/// Whether the query itself filters by author (`author:ada`), as Forgejo would read it.
pub fn names_an_author(words: &[String]) -> bool {
    let named = |t: &String| t.strip_prefix("author:").is_some_and(|name| !name.is_empty());
    terms(&words.join(" ")).iter().any(named)
}

/// The terms of `query` that Forgejo reads as a filter if they look like one: not those in
/// quotes, and not those `-` leaves out (`modules/indexer/issues/internal/qstring.go`).
fn terms(query: &str) -> Vec<String> {
    let mut found = Vec::new();
    let mut chars = query.chars().peekable();
    loop {
        while chars.next_if_eq(&' ').is_some() {}
        let negated = chars.next_if_eq(&'-').is_some();
        if !negated {
            chars.next_if_eq(&'+');
        }
        if chars.peek().is_none() {
            return found;
        }
        let (mut term, mut quoted, mut escaped) = (String::new(), false, false);
        for c in chars.by_ref() {
            match c {
                _ if escaped => {
                    if !matches!(c, '+' | '-' | '\\' | '"') {
                        term.push('\\');
                    }
                    term.push(c);
                    escaped = false;
                }
                '\\' => escaped = true,
                '"' if quoted => break,
                '"' => quoted = true,
                ' ' | '\t' if !quoted => break,
                _ => term.push(c),
            }
        }
        if !negated && !quoted {
            found.push(term);
        }
    }
}

/// Why nothing can be found by `login`, when the server says that there is no such user. `None`
/// when there is one, or nobody can tell.
async fn who_is_missing(api: &Api, login: &str) -> Option<Error> {
    // Not in the database, so no search can name them (`models/user/user_system.go`).
    const SYSTEM: &[&str] = &["Ghost", "forgejo-actions"];
    match api.user().get(login).await {
        Err(e) if e.answered_not_found() => match SYSTEM.iter().find(|s| same_name_ci(s, login)) {
            Some(system) => Some(usage(format!(
                "Forgejo cannot search by {system}: it is no account, only what stands in for one"
            ))),
            None => Some(no_user(login)),
        },
        _ => None,
    }
}

/// There is no user called `login`: exit 5.
pub fn no_user(login: &str) -> Error {
    Error::new(ErrorKind::ResourceNotFound {
        kind: Resource::User,
        id: redact::name(login).into_owned(),
        slug: None,
        org: None,
        server_message: None,
    })
}

/// `found` without the items the search index has not caught up with, saying how many those are.
fn without_stale(mut found: Vec<Issue>, matches: impl Fn(&Issue) -> bool) -> Vec<Issue> {
    let before = found.len();
    found.retain(matches);
    let gone = before - found.len();
    if gone > 0 {
        warn(&format!(
            "left out {gone} that no longer match{}: the server's search index is behind",
            if gone == 1 { "es" } else { "" }
        ));
    }
    found
}

fn joined(names: &[String]) -> Option<String> {
    (!names.is_empty()).then(|| names.join(","))
}

/// The refusal of a name `slug` does not have, among the `known` ones: the ones close to it, or
/// else all of them.
fn unknown_in(slug: &RepoSlug, noun: Noun, name: &str, known: Vec<&str>) -> Error {
    match close(name, &known) {
        Some(near) => usage(format!(
            "{slug} has no {} {} {:?}; did you mean {near}? Upper and lower case differ in this \
             filter",
            noun.one,
            noun.called,
            redact::name(name)
        )),
        None => pick(&known, name, |k| k, Matching::Exact).map_or_else(
            |miss| miss.into_error(noun, name, slug, "", |_| String::new()),
            // Not reached: `name` is not among them.
            |_| unknown(noun.one, &[name.to_owned()], &[]),
        ),
    }
}

/// The names of `known` that differ from `name` only in case, quoted.
fn close(name: &str, known: &[&str]) -> Option<String> {
    let mut near: Vec<String> =
        known.iter().filter(|k| same_name_ci(k, name)).map(|k| format!("{k:?}")).collect();
    near.sort_unstable();
    near.dedup();
    (!near.is_empty()).then(|| near.join(" or "))
}

/// No label or milestone has any of `names`, so the server searched without that filter. `found`,
/// what it answered, may hold one that is close.
fn unknown(noun: &str, names: &[String], found: &[Issue]) -> Error {
    let quoted: Vec<String> = names.iter().map(|n| format!("{:?}", redact::name(n))).collect();
    let there: Vec<&str> = found.iter().flat_map(|i| &i.labels).map(|l| l.name.as_str()).collect();
    let near = match noun {
        "label" => names.iter().find_map(|n| close(n, &there)),
        _ => None,
    };
    usage(format!(
        "there is no {noun} called {}{}; the server ignores a name it does not know, so these \
         results would not be filtered by it",
        quoted.join(" or "),
        near.map(|near| format!(" (did you mean {near}?)")).unwrap_or_default(),
    ))
}
