//! The filters of an issue or pull request list that Forgejo leaves out without saying so.
//!
//! Both issue routes take labels and milestones by name and drop a name that does not exist, and
//! the query language of a search skips a login that does not. Each then answers with everything
//! the filter was meant to leave out. So:
//!
//! * in one repository, the names are looked up first ([`RepoFilters::resolve`]), and one that is
//!   not there is refused before anything is listed;
//! * across an instance there is nowhere to look a label up, so the answer is held against the
//!   filter ([`InstanceFilters::kept`]), as it always is against an author ([`by_author`]). What
//!   the items carry decides: one that carries a name shows that the name exists. How many there
//!   are shows nothing, since every hit may well carry the label, and one may be opened between
//!   two counts.
//!
//! What was filtered can still hold an item that does not match. A search for text is answered by
//! an index written from a queue, and an issue whose label was just taken off is found by it a
//! moment longer. Such an item is left out, with a note. A search without text is answered by the
//! database (`modules/indexer/issues/indexer.go`, `SearchIssues`), which is never behind.

use forgejo_client::{Api, query};
use forgejo_core::error::{Error, ErrorKind, Resource, Result, usage};
use forgejo_core::http::{Paging, redact};
use forgejo_core::types::{RepoSlug, same_name_ci};
use forgejo_model::{Issue, Label, Milestone, User};

use super::resolve::{self, LABEL, MILESTONE, Matching, Noun, pick};
use super::warn;
use crate::args::StateFilter;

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
    /// The repository, when it has every label itself, so that nobody looked at its
    /// organization's ([`RepoFilters::kept`] may have to).
    org_unread: Option<RepoSlug>,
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
            let has = |labels: &[Label], name: &String| labels.iter().any(|l| l.name == *name);
            if let Some(name) = found.labels.iter().find(|n| has(&repo, n) && has(&org, n)) {
                return Err(in_both(slug, name));
            }
            if found.labels.iter().all(|name| has(&repo, name)) {
                found.org_unread = Some(slug.clone());
            }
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

    /// The items of `found`, what the search `q` answered, that match, saying how many did not.
    ///
    /// Where the repository and its organization both have a label by one name, Forgejo lists only
    /// what carries the two of them. An answer that could be is refused if it is: an empty one, or
    /// one whose every item carries the name twice. That takes one request, and no other does.
    pub async fn kept(&self, api: &Api, q: Option<&str>, found: Vec<Issue>) -> Result<Vec<Issue>> {
        let twice = |name: &String| {
            found.iter().all(|i| i.labels.iter().filter(|l| l.name == *name).count() > 1)
        };
        if let Some(slug) = self.org_unread.as_ref().filter(|_| self.labels.iter().any(twice)) {
            let (org, unread) = resolve::org_labels(api, &slug.owner).await?;
            let shared = self.labels.iter().find(|name| org.iter().any(|l| l.name == **name));
            if let Some(name) = shared {
                return Err(in_both(slug, name));
            }
            if let Some(why) = unread {
                warn(&format!(
                    "{why}. The server lists only what carries both if one has the same name"
                ));
            }
        }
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
        without_stale(q, found, |i| labelled(i) && in_one(i))
    }
}

/// `slug` and its organization both have a label called `name`.
fn in_both(slug: &RepoSlug, name: &str) -> Error {
    usage(format!(
        "both {slug} and its organization {} have a label called {:?}, and the server lists only \
         what carries the two of them",
        slug.owner,
        redact::name(name)
    ))
    .with_hint(
        "rename one of them, or search the instance (`--owner`, without `-R`), which lists what \
         carries either",
    )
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

    /// The items of `found`, which `asked` answered, that match the filters.
    ///
    /// An error names what does not exist, which Forgejo left out of the filter. It costs nothing
    /// while every name is seen on an item; one that is not may take one more request.
    pub async fn kept(
        &self,
        api: &Api,
        asked: &query::IssueSearchIssuesQuery,
        found: Vec<Issue>,
    ) -> Result<Vec<Issue>> {
        let label = Wanted {
            noun: "label",
            names: &self.labels,
            carried: |i, name| i.labels.iter().any(|l| l.name == name),
            alike: |i, name| i.labels.iter().any(|l| same_name_ci(&l.name, name)),
            only: |name| query::IssueSearchIssuesQuery { labels: Some(name), ..Default::default() },
        };
        let in_milestone = |i: &Issue, name: &str| {
            i.milestone.as_ref().is_some_and(|m| same_name_ci(&m.title, name))
        };
        let milestone = Wanted {
            noun: "milestone",
            names: &self.milestones,
            carried: in_milestone,
            alike: in_milestone,
            only: |name| query::IssueSearchIssuesQuery {
                milestones: Some(name),
                ..Default::default()
            },
        };
        label.exist(api, asked, &found).await?;
        milestone.exist(api, asked, &found).await?;
        without_stale(asked.q.as_deref(), found, |i| label.matches(i) && milestone.matches(i))
    }
}

/// One filter of a search across an instance: any of `names` will do.
struct Wanted<'a> {
    noun: &'static str,
    names: &'a [String],
    /// Whether an item carries a name as Forgejo compares it: it exists, then.
    carried: fn(&Issue, &str) -> bool,
    /// Whether it does ignoring case, as a database set up that way compares every name: `bug`
    /// was found for `Bug`.
    alike: fn(&Issue, &str) -> bool,
    /// The search by one name alone.
    only: fn(String) -> query::IssueSearchIssuesQuery,
}

impl Wanted<'_> {
    fn matches(&self, i: &Issue) -> bool {
        self.names.is_empty() || self.names.iter().any(|name| (self.alike)(i, name))
    }

    /// Refuse the names nothing is called, going by `found`, which `asked` answered.
    ///
    /// A name one item carries exists, so the filter was applied. When no item carries any, and
    /// the database answered, it was not. Otherwise the index may be behind, or only that name
    /// may have no match here, and [`Wanted::exists`] asks.
    async fn exist(
        &self,
        api: &Api,
        asked: &query::IssueSearchIssuesQuery,
        found: &[Issue],
    ) -> Result<()> {
        let unseen: Vec<&String> = self
            .names
            .iter()
            .filter(|name| !found.iter().any(|i| (self.carried)(i, name)))
            .collect();
        // Nothing found is right with the filter and without it.
        if found.is_empty() || unseen.is_empty() {
            return Ok(());
        }
        if unseen.len() == self.names.len() {
            if found.iter().all(|i| self.matches(i)) {
                return Ok(());
            }
            if !asked.q.as_deref().is_some_and(searches_text) {
                return Err(unknown(self.noun, self.names, found));
            }
        }
        let mut missing = Vec::new();
        for name in unseen {
            if !self.exists(api, asked, name).await? {
                missing.push(name.clone());
            }
        }
        match missing.is_empty() {
            true => Ok(()),
            false => Err(unknown(self.noun, &missing, found)),
        }
    }

    /// Whether something is called `name`: one item of the repositories `asked` searched, by that
    /// name alone. Without text the database answers, so the item carries the name, or the name
    /// was ignored. None at all means that it was not: `asked` found something to list.
    async fn exists(
        &self,
        api: &Api,
        asked: &query::IssueSearchIssuesQuery,
        name: &str,
    ) -> Result<bool> {
        let q = query::IssueSearchIssuesQuery {
            state: Some(StateFilter::All.as_query().to_owned()),
            owner: asked.owner.clone(),
            team: asked.team.clone(),
            ..(self.only)(name.to_owned())
        };
        let (one, _) = api.issue().search_issues_page(&q, Paging::limit(1)).await?;
        Ok(one.iter().all(|i| (self.carried)(i, name)))
    }
}

/// Refuse `found` unless every item is by `login`: nothing is found late under another author, so
/// one item by somebody else says that Forgejo did not search by this one. The user is looked up
/// only then, to say why.
pub async fn by_author(api: &Api, login: &str, found: &[Issue]) -> Result<()> {
    match found.iter().all(|i| Role::Author.is(i, login)) {
        true => Ok(()),
        false => Err(not_searched_by(api, Role::Author, login).await),
    }
}

/// A 404 of a repository's issue list, or a 400 of its pull request list, which is also Forgejo's
/// answer to an author nobody has: `e`, or that there is no such user when that is what it was
/// about.
pub async fn blame_the_author(api: &Api, e: Error, login: &str) -> Error {
    if !e.answered_not_found() && e.ctx.status != Some(400) {
        return e;
    }
    match look_up(api, login).await {
        Account::Missing => no_user(login),
        Account::Refused(why) => why,
        Account::Exists | Account::Unknown(_) => e,
    }
}

/// Refuse a list filtered here by `login` that kept nothing, when nobody a search could find has that
/// name: "nothing matched" would hide a typo. A lookup that fails says nothing either way.
pub async fn someone_is(api: &Api, login: &str) -> Result<()> {
    match look_up(api, login).await {
        Account::Missing => Err(no_user(login)),
        Account::Refused(why) => Err(why),
        Account::Exists | Account::Unknown(_) => Ok(()),
    }
}

/// What a user is to an item in Forgejo's query language.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Role {
    Author,
    Assignee,
    Review,
    Mentions,
}

impl Role {
    const ALL: [Self; 4] = [Self::Author, Self::Assignee, Self::Review, Self::Mentions];

    /// The word before the colon.
    fn word(self) -> &'static str {
        match self {
            Self::Author => "author",
            Self::Assignee => "assignee",
            Self::Review => "review",
            Self::Mentions => "mentions",
        }
    }

    /// Whether `i` shows `login` in this role. It never shows who reviewed it or whom it mentions.
    fn is(self, i: &Issue, login: &str) -> bool {
        let named = |u: &User| same_name_ci(&u.login, login);
        match self {
            Self::Author => i.user.as_ref().is_some_and(named),
            Self::Assignee => i.assignees.iter().chain(&i.assignee).any(named),
            Self::Review | Self::Mentions => false,
        }
    }
}

/// The users a search's own words filter by (`assignee:ada`, `review:ada`). Forgejo skips one that
/// does not exist, and reads the next login in its place.
#[derive(Debug)]
pub struct UsersInQuery(Vec<(Role, String)>);

impl UsersInQuery {
    pub fn of(words: &[String]) -> Self {
        let mut users: Vec<(Role, String)> = Vec::new();
        for term in terms(&words.join(" ")) {
            let Some((word, login)) = term.split_once(':') else { continue };
            let role = Role::ALL.into_iter().find(|r| r.word() == word);
            if let Some(role) = role.filter(|_| !login.is_empty())
                && !users.iter().any(|(r, l)| *r == role && same_name_ci(l, login))
            {
                users.push((role, login.to_owned()));
            }
        }
        Self(users)
    }

    /// Before the search: refuse a `review:` or `mentions:` of a user that is not there, or that
    /// nobody could look up, because no result shows whether it was filtered by one. One request
    /// for each.
    pub async fn look_up(&self, api: &Api) -> Result<()> {
        for (role, login) in &self.0 {
            if !matches!(role, Role::Review | Role::Mentions) {
                continue;
            }
            let (word, name) = (role.word(), redact::name(login));
            match look_up(api, login).await {
                Account::Exists => {}
                // A user with a limited or private profile is found by a search all the same.
                Account::Missing => {
                    return Err(no_user(login).with_hint(format!(
                        "user {name} does not exist, or you cannot see it, so nothing would show \
                         whether the server searched by {word}:{name}"
                    )));
                }
                Account::Refused(e) => return Err(e),
                Account::Unknown(e) => {
                    return Err(e.with_hint(format!(
                        "{word}:{name} could not be checked; the server leaves out a user it does \
                         not know, and nothing in its results would show that"
                    )));
                }
            }
        }
        Ok(())
    }

    /// After it: the items of `found`, what the search `q` answered, that match `author:` and
    /// `assignee:`. They show by themselves whether it was filtered, so a user is looked up only
    /// to say why it was not.
    pub async fn kept(
        &self,
        api: &Api,
        q: Option<&str>,
        mut found: Vec<Issue>,
    ) -> Result<Vec<Issue>> {
        for (role, login) in &self.0 {
            match role {
                Role::Author => by_author(api, login, &found).await?,
                Role::Assignee => {
                    let theirs = found.iter().filter(|i| role.is(i, login)).count();
                    let stale = theirs > 0 && q.is_some_and(searches_text);
                    if theirs < found.len() && !stale {
                        return Err(not_searched_by(api, *role, login).await);
                    }
                    found = without_stale(q, found, |i| role.is(i, login))?;
                }
                Role::Review | Role::Mentions => {}
            }
        }
        Ok(found)
    }
}

/// Whether the query itself filters by author (`author:ada`), as Forgejo would read it.
pub fn names_an_author(words: &[String]) -> bool {
    let named = |t: &String| t.strip_prefix("author:").is_some_and(|name| !name.is_empty());
    terms(&words.join(" ")).iter().any(named)
}

/// The terms of `query` that Forgejo reads as a filter if they look like one: not those in
/// quotes, and not those `-` leaves out.
fn terms(query: &str) -> Vec<String> {
    tokens(query).into_iter().filter(|t| !t.quoted && !t.negated).map(|t| t.term).collect()
}

/// Whether `query` holds text to look for, and not only filters: what the search index answers,
/// and the database does not.
fn searches_text(query: &str) -> bool {
    const FILTERS: &[&str] =
        &["sort:", "modified:", "author:", "assignee:", "review:", "mentions:"];
    tokens(query).iter().any(|t| {
        let filter = match t.term.as_str() {
            _ if t.quoted => false,
            "is:open" | "is:closed" => true,
            _ if t.negated => false,
            "is:all" => true,
            term => FILTERS.iter().any(|f| term.strip_prefix(f).is_some_and(|v| !v.is_empty())),
        };
        !filter
    })
}

/// One term of a query.
struct Token {
    term: String,
    quoted: bool,
    /// Left out with `-`.
    negated: bool,
}

/// The terms of `query` as Forgejo splits it (`modules/indexer/issues/internal/qstring.go`),
/// without the empty ones, which it skips.
fn tokens(query: &str) -> Vec<Token> {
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
        if !term.is_empty() {
            found.push(Token { term, quoted, negated });
        }
    }
}

/// What the server says of a login.
enum Account {
    Exists,
    /// Nobody has this name, or the user who has it may not be seen: the server answers the same.
    Missing,
    /// There is something by this name that no search finds, and why.
    Refused(Error),
    /// Nobody can tell: the lookup itself failed.
    Unknown(Error),
}

async fn look_up(api: &Api, login: &str) -> Account {
    // Not in the database, so no search can name them (`models/user/user_system.go`).
    const SYSTEM: &[&str] = &["Ghost", "forgejo-actions"];
    match api.user().get(login).await {
        Ok(user) if same_name_ci(&user.login, login) => Account::Exists,
        // The server sends an earlier name on to the user it was; a search does not.
        Ok(user) => Account::Refused(usage(format!(
            "{} is now called {}, and the server searches only by the name a user has now",
            redact::name(login),
            redact::name(&user.login)
        ))),
        Err(e) if e.answered_not_found() => match SYSTEM.iter().find(|s| same_name_ci(s, login)) {
            Some(system) => Account::Refused(usage(format!(
                "Forgejo cannot search by {system}: it is no account, only what stands in for one"
            ))),
            None => Account::Missing,
        },
        Err(e) => Account::Unknown(e),
    }
}

/// Why a search did not keep to the items `login` is the `role` of, as its results show.
async fn not_searched_by(api: &Api, role: Role, login: &str) -> Error {
    let (word, name) = (role.word(), redact::name(login));
    match look_up(api, login).await {
        Account::Missing => no_user(login),
        Account::Refused(e) => e,
        Account::Exists => usage(format!(
            "the server did not search by the {word} {name}: another name in the query may not \
             exist, or the server is too old to know {word}:"
        )),
        Account::Unknown(e) => e.with_hint(format!(
            "the server did not search by the {word} {name}, and whether there is such a user \
             could not be checked"
        )),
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

/// `found`, what the search `q` answered, without the items that do not match, saying how many
/// those are.
///
/// An error when none does: an empty list would say that there is nothing to find.
fn without_stale(
    q: Option<&str>,
    mut found: Vec<Issue>,
    matches: impl Fn(&Issue) -> bool,
) -> Result<Vec<Issue>> {
    let before = found.len();
    found.retain(matches);
    let gone = before - found.len();
    let (behind, again) = match q.is_some_and(searches_text) {
        true => (": the server's search index is behind", ". Try again in a moment"),
        false => ("", ""),
    };
    if gone > 0 && found.is_empty() {
        return Err(usage(format!(
            "none of the {before} results matches the filters any more{behind}{again}"
        )));
    }
    if gone > 0 {
        let es = if gone == 1 { "es" } else { "" };
        warn(&format!("left out {gone} that no longer match{es}{behind}"));
    }
    Ok(found)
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
