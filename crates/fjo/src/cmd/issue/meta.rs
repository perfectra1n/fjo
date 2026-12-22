//! What an issue or pull request carries beside its text, for `create` and `edit` of both: a due
//! date, the branch an issue refers to, and what it waits for.
//!
//! The due date and the branch travel in the request that writes the text. A dependency is a
//! request of its own ([`Links`]), sent once the issue exists, so it is one of several steps that
//! do not need one another: [`Rest`] takes them all and reports the ones that failed together,
//! with one command that makes exactly those.

use std::fmt;
use std::str::FromStr;

use clap::Args as ClapArgs;
use forgejo_client::Api;
use forgejo_client::query::{IssueListIssuesQuery, RepoGetSingleCommitQuery};
use forgejo_core::error::render::{Carried, Command};
use forgejo_core::error::{Error, ErrorKind, Result, TargetsPhase};
use forgejo_core::http::Paging;
use forgejo_core::types::ids::{IssueIndex, LabelId};
use forgejo_core::types::{RepoSlug, Timestamp, same_name_ci};
use forgejo_model::{Issue, IssueMeta, PullRequest};
use futures::TryStreamExt;
use jiff::tz::Offset;
use serde::ser::SerializeMap;
use serde::{Serialize, Serializer};

use crate::args::{DueDay, Refusal};
use crate::cmd::support::steps::{self, Steps};
use crate::cmd::support::{self, Compare, SetEdit};
use crate::output::Term;

// ------------------------------------------------------------------------------- due date

/// `--deadline` on `edit`, or its removal.
#[derive(Debug, Default, ClapArgs)]
pub struct DueEdit {
    /// Set the due date: YYYY-MM-DD, or an RFC 3339 timestamp, of which the date is kept
    #[arg(long, value_name = "DATE")]
    pub deadline: Option<DueDay>,

    /// Clear the due date
    #[arg(long, conflicts_with = "deadline")]
    pub remove_deadline: bool,
}

impl DueEdit {
    pub fn change(&self) -> Option<Due> {
        match (self.deadline, self.remove_deadline) {
            (Some(day), _) => Some(Due::On(day)),
            (None, true) => Some(Due::Never),
            (None, false) => None,
        }
    }
}

/// A change of due date.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Due {
    On(DueDay),
    Never,
}

impl Due {
    /// The same on a server at `offset`: see [`DueDay::on_server`].
    pub fn on_server(self, offset: Option<Offset>) -> Self {
        match self {
            Self::On(day) => Self::On(day.on_server(offset)),
            Self::Never => self,
        }
    }

    /// The property of a `PATCH` body that makes it. Only one is ever sent: Forgejo reads
    /// `unset_due_date` first, and would clear a date sent beside it.
    pub fn property(self) -> (&'static str, serde_json::Value) {
        match self {
            Self::On(day) => ("due_date", day.edit_form().into()),
            Self::Never => ("unset_due_date", true.into()),
        }
    }

    /// `cmd` with the flag that asks for it.
    pub fn flag(self, cmd: Command) -> Command {
        match self {
            Self::On(day) => cmd.flag_value("--deadline", &day.to_string()),
            Self::Never => cmd.flag("--remove-deadline"),
        }
    }
}

impl Serialize for Due {
    /// [`Due::property`], to be flattened into a body.
    fn serialize<S: Serializer>(&self, s: S) -> std::result::Result<S::Ok, S::Error> {
        let (name, value) = self.property();
        let mut map = s.serialize_map(Some(1))?;
        map.serialize_entry(name, &value)?;
        map.end()
    }
}

/// The UTC offset the server of `slug` writes its timestamps with: that of `known`, one it wrote, or
/// else of the repository, or of an issue of it for a token that may read those alone. `None`, which
/// is said, when neither can be read: a due date then ends up to a day early.
pub async fn offset_of(api: &Api, slug: &RepoSlug, known: Option<Timestamp>) -> Option<Offset> {
    if let Some(offset) = known.and_then(Timestamp::offset) {
        return Some(offset);
    }
    let (owner, name) = (&slug.owner, &slug.name);
    let repo = api.repo().get(owner, name).await.ok();
    let mut offset = repo.and_then(|repo| repo.created_at?.offset());
    if offset.is_none() {
        let query = IssueListIssuesQuery::default().with_state("all");
        let one = Paging { limit: Some(1), per_page: Some(1) };
        let issues = api.issue().list_issues_page(owner, name, &query, one).await.ok();
        offset = issues.and_then(|(issues, _)| issues.first()?.created_at?.offset());
    }
    if offset.is_none() {
        support::warn(&format!(
            "the time zone of the server could not be read from {slug}, so the due date ends up to \
             a day early"
        ));
    }
    offset
}

// ------------------------------------------------------------------------------------ ref

/// The branch, tag or commit an issue refers to. Never empty: an empty one is how the API clears it.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(transparent)]
pub struct IssueRef(String);

impl IssueRef {
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl IssueRef {
    /// Refuse a ref that names no branch, tag or commit of `slug`: Forgejo stores whatever it is given, and
    /// links the issue to a page that is not there. A caller who may not read the code is not told.
    pub async fn check(&self, api: &Api, slug: &RepoSlug) -> Result<()> {
        let (owner, repo, api) = (&slug.owner, &slug.name, api.repo());
        if is_commit(&self.0) {
            let query = RepoGetSingleCommitQuery::default().with_files(false).with_stat(false);
            let query = query.with_verification(false);
            return match api.get_single_commit(owner, repo, &self.0, &query).await {
                Err(e) if e.answered_not_found() => {
                    Err(support::usage(format!("{slug} has no commit {}", self.0)))
                }
                _ => Ok(()),
            };
        }
        let missing = |what: &str, list: &str| {
            let list = support::command(list).with_repo(slug);
            support::usage(format!("{slug} has no {what} called {:?}; see `{list}`", self.0))
        };
        if let Some(tag) = self.0.strip_prefix("refs/tags/") {
            return match api.get_tag(owner, repo, tag).await {
                Err(e) if e.answered_not_found() => Err(missing("tag", "tag list")),
                _ => Ok(()),
            };
        }
        let branch = self.0.strip_prefix("refs/heads/");
        match api.get_branch(owner, repo, branch.unwrap_or(&self.0)).await {
            Err(e) if e.answered_not_found() => {}
            _ => return Ok(()),
        }
        if branch.is_none() && api.get_tag(owner, repo, &self.0).await.is_ok() {
            return Err(support::usage(format!(
                "{0:?} is a tag of {slug} and not a branch; give it as --ref refs/tags/{0}",
                self.0
            )));
        }
        Err(missing("branch", "branch list"))
    }
}

/// Whether Forgejo links an issue's ref to a commit: 40 digits, also where commits have 64
/// (`RefURL` in `modules/git/ref.go`). It takes a short one for a commit too, which may be a branch's
/// name, so that is looked up as one.
fn is_commit(name: &str) -> bool {
    name.len() == 40 && name.bytes().all(|b| b.is_ascii_hexdigit())
}

impl FromStr for IssueRef {
    type Err = Refusal;

    fn from_str(text: &str) -> std::result::Result<Self, Refusal> {
        match text.trim() {
            "" => Err(Refusal::new("a branch, tag or commit is needed")),
            // Forgejo knows it by its small letters alone.
            sha if is_commit(sha) => Ok(Self(sha.to_ascii_lowercase())),
            name => Ok(Self(name.to_owned())),
        }
    }
}

/// `--ref` on `issue edit`, or its removal.
#[derive(Debug, Default, ClapArgs)]
pub struct RefEdit {
    /// Set the branch, or commit by its full SHA, the issue refers to; a tag is refs/tags/NAME
    #[arg(long = "ref", value_name = "BRANCH")]
    pub set: Option<IssueRef>,

    /// Clear the branch the issue refers to
    #[arg(long, conflicts_with = "set")]
    pub remove_ref: bool,
}

impl RefEdit {
    /// The `ref` to send: the new one, or `""` to clear it.
    pub fn change(&self) -> Option<String> {
        match (&self.set, self.remove_ref) {
            (Some(name), _) => Some(name.as_str().to_owned()),
            (None, true) => Some(String::new()),
            (None, false) => None,
        }
    }

    /// `cmd` with the flag given.
    pub fn flag(&self, cmd: Command) -> Command {
        match (&self.set, self.remove_ref) {
            (Some(name), _) => cmd.flag_value("--ref", name.as_str()),
            (None, true) => cmd.flag("--remove-ref"),
            (None, false) => cmd,
        }
    }
}

// --------------------------------------------------------------------------- dependencies

/// Which way a dependency points, seen from the issue it is asked about.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Direction {
    /// `/issues/{index}/dependencies`: the other issue must be finished first.
    BlockedBy,
    /// `/issues/{index}/blocks`: the other issue is waiting for this one.
    Blocks,
}

impl Direction {
    /// Its value in the JSON's `dependency` field.
    pub fn key(self) -> &'static str {
        match self {
            Self::BlockedBy => "blocked_by",
            Self::Blocks => "blocks",
        }
    }

    pub fn words(self) -> &'static str {
        match self {
            Self::BlockedBy => "blocked by",
            Self::Blocks => "blocks",
        }
    }
}

/// Whether a dependency is put there or taken away.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Change {
    Add,
    Remove,
}

/// One change to what an issue waits for, or to what waits for it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Link {
    pub other: IssueIndex,
    pub direction: Direction,
    pub change: Change,
}

impl Link {
    /// `this` as it then is: `#42 is now blocked by #7`.
    pub fn done(self, this: IssueIndex) -> String {
        let other = self.other;
        match (self.change, self.direction) {
            (Change::Add, Direction::BlockedBy) => format!("#{this} is now blocked by #{other}"),
            (Change::Add, Direction::Blocks) => format!("#{this} now blocks #{other}"),
            (Change::Remove, Direction::BlockedBy) => {
                format!("#{this} is no longer blocked by #{other}")
            }
            (Change::Remove, Direction::Blocks) => format!("#{this} no longer blocks #{other}"),
        }
    }

    /// `this` when there was nothing to change: `#42 is already blocked by #7`.
    pub fn already(self, this: IssueIndex) -> String {
        let other = self.other;
        match (self.change, self.direction) {
            (Change::Add, Direction::BlockedBy) => {
                format!("#{this} is already blocked by #{other}")
            }
            (Change::Add, Direction::Blocks) => format!("#{this} already blocks #{other}"),
            (Change::Remove, Direction::BlockedBy) => {
                format!("#{this} is not blocked by #{other}")
            }
            (Change::Remove, Direction::Blocks) => format!("#{this} does not block #{other}"),
        }
    }

    /// The step, for a report: `record that #42 is blocked by #7`.
    fn step(self, this: IssueIndex) -> String {
        let what = match self.change {
            Change::Add => "record",
            Change::Remove => "no longer record",
        };
        match self.direction {
            Direction::BlockedBy => format!("{what} that #{this} is blocked by #{}", self.other),
            Direction::Blocks => format!("{what} that #{this} blocks #{}", self.other),
        }
    }

    /// Make it. Forgejo answers with `this`.
    pub async fn send(self, at: At<'_>, this: IssueIndex, other: &IssueMeta) -> Result<Issue> {
        let (api, RepoSlug { owner, name, .. }, n) = (at.api.issue(), at.slug, this.get());
        match (self.change, self.direction) {
            (Change::Add, Direction::BlockedBy) => {
                api.create_issue_dependencies(owner, name, n, other).await
            }
            (Change::Remove, Direction::BlockedBy) => {
                api.remove_issue_dependencies(owner, name, n, other).await
            }
            (Change::Add, Direction::Blocks) => {
                api.create_issue_blocking(owner, name, n, other).await
            }
            (Change::Remove, Direction::Blocks) => {
                api.remove_issue_blocking(owner, name, n, other).await
            }
        }
    }

    /// The flag of `edit` that asks for it.
    fn flag(self) -> &'static str {
        match (self.change, self.direction) {
            (Change::Add, Direction::BlockedBy) => "--add-blocked-by",
            (Change::Add, Direction::Blocks) => "--add-blocks",
            (Change::Remove, Direction::BlockedBy) => "--remove-blocked-by",
            (Change::Remove, Direction::Blocks) => "--remove-blocks",
        }
    }
}

/// `--blocked-by` and `--blocks` on `create`.
#[derive(Debug, Default, Clone, ClapArgs, serde::Serialize, serde::Deserialize)]
pub struct LinksArg {
    /// It must wait for this issue or pull request. Repeatable
    #[arg(long, value_name = "NUMBER", value_parser = crate::args::refusing::<IssueIndex>)]
    #[serde(default)]
    pub blocked_by: Vec<IssueIndex>,

    /// This issue or pull request must wait for it. Repeatable
    #[arg(long, value_name = "NUMBER", value_parser = crate::args::refusing::<IssueIndex>)]
    #[serde(default)]
    pub blocks: Vec<IssueIndex>,
}

impl LinksArg {
    /// Every dependency the flags name, each once.
    pub fn links(&self) -> Result<Vec<Link>> {
        refuse_both_ways([("--blocked-by", &self.blocked_by), ("--blocks", &self.blocks)])?;
        Ok(each_once([
            (&self.blocked_by, Direction::BlockedBy, Change::Add),
            (&self.blocks, Direction::Blocks, Change::Add),
        ]))
    }

    pub fn is_empty(&self) -> bool {
        self.blocked_by.is_empty() && self.blocks.is_empty()
    }
}

/// `--add-blocked-by`, `--remove-blocked-by`, `--add-blocks` and `--remove-blocks` on `edit`.
#[derive(Debug, Default, ClapArgs)]
pub struct LinksEdit {
    /// Make it wait for this issue or pull request. Repeatable
    #[arg(long, value_name = "NUMBER", value_parser = crate::args::refusing::<IssueIndex>)]
    pub add_blocked_by: Vec<IssueIndex>,

    /// Stop it waiting for this issue or pull request. Repeatable
    #[arg(long, value_name = "NUMBER", value_parser = crate::args::refusing::<IssueIndex>)]
    pub remove_blocked_by: Vec<IssueIndex>,

    /// Make this issue or pull request wait for it. Repeatable
    #[arg(long, value_name = "NUMBER", value_parser = crate::args::refusing::<IssueIndex>)]
    pub add_blocks: Vec<IssueIndex>,

    /// Stop this issue or pull request waiting for it. Repeatable
    #[arg(long, value_name = "NUMBER", value_parser = crate::args::refusing::<IssueIndex>)]
    pub remove_blocks: Vec<IssueIndex>,
}

impl LinksEdit {
    /// Every change the flags ask for, each once, the removals first: a dependency turned round
    /// (`--remove-blocks 7 --add-blocked-by 7`) would be refused as a circle the other way.
    pub fn links(&self) -> Result<Vec<Link>> {
        let words = |ns: &[IssueIndex]| ns.iter().map(ToString::to_string).collect::<Vec<_>>();
        for (flag, add, remove) in [
            ("blocked-by", &self.add_blocked_by, &self.remove_blocked_by),
            ("blocks", &self.add_blocks, &self.remove_blocks),
        ] {
            SetEdit::new(&words(add), &words(remove)).validate(flag, Compare::Exact)?;
        }
        refuse_both_ways([
            ("--add-blocked-by", &self.add_blocked_by),
            ("--add-blocks", &self.add_blocks),
        ])?;
        Ok(each_once([
            (&self.remove_blocked_by, Direction::BlockedBy, Change::Remove),
            (&self.remove_blocks, Direction::Blocks, Change::Remove),
            (&self.add_blocked_by, Direction::BlockedBy, Change::Add),
            (&self.add_blocks, Direction::Blocks, Change::Add),
        ]))
    }
}

/// Refuse a number on both sides: two issues that wait for one another are never finished, and
/// Forgejo refuses the second of the two with the first one made.
fn refuse_both_ways(sides: [(&str, &Vec<IssueIndex>); 2]) -> Result<()> {
    let [(one, these), (other, those)] = sides;
    match these.iter().find(|n| those.contains(n)) {
        None => Ok(()),
        Some(n) => Err(support::usage(format!(
            "#{n} is named by both {one} and {other}, and two issues cannot wait for one another; \
             drop one"
        ))),
    }
}

fn each_once<const N: usize>(flags: [(&Vec<IssueIndex>, Direction, Change); N]) -> Vec<Link> {
    let mut links: Vec<Link> = Vec::new();
    for (numbers, direction, change) in flags {
        for &other in numbers {
            let link = Link { other, direction, change };
            if !links.contains(&link) {
                links.push(link);
            }
        }
    }
    links
}

/// The dependency changes of one command, every other issue looked up.
#[derive(Debug, Default)]
pub struct Links {
    links: Vec<(Link, IssueMeta)>,
}

impl Links {
    /// Read the other issue of each of `links`, so that a number with no issue is refused before
    /// anything is written. `this` is the issue they are changed on, when it exists already.
    pub async fn find(
        api: &Api,
        slug: &RepoSlug,
        this: Option<IssueIndex>,
        links: Vec<Link>,
    ) -> Result<Self> {
        if links.iter().any(|l| Some(l.other) == this) {
            return Err(support::usage("an issue cannot depend on itself"));
        }
        if !links.is_empty() {
            dependencies_are_on(api, slug).await?;
        }
        let mut found: Vec<(Link, IssueMeta)> = Vec::new();
        for link in links {
            let index = link.other.get();
            let meta = match found.iter().find(|(l, _)| l.other == link.other) {
                Some((_, meta)) => meta.clone(),
                None => {
                    let issue = api.issue().get_issue(&slug.owner, &slug.name, index).await?;
                    named_as_stored(slug, index, &issue)
                }
            };
            found.push((link, meta));
        }
        Ok(Self { links: found })
    }

    pub fn is_empty(&self) -> bool {
        self.links.is_empty()
    }

    /// `cmd`, an `edit`, with the flags that ask for every one of them.
    pub fn flags(&self, cmd: Command) -> Command {
        self.links.iter().fold(cmd, |cmd, (link, _)| ask(cmd, *link))
    }

    /// Make each change on `this`, as steps of `rest`. One already made is left alone: Forgejo
    /// answers a second dependency on the same issue with a 500, and the removal of one that is
    /// not there with success.
    pub async fn write(
        &self,
        at: At<'_>,
        this: IssueIndex,
        written: Written,
        rest: &mut Rest,
    ) -> Result<()> {
        let mut now: Vec<(Direction, Vec<i64>)> = Vec::new();
        for direction in [Direction::BlockedBy, Direction::Blocks] {
            let asked = |link: &Link| link.direction == direction;
            if !self.links.iter().any(|(link, _)| asked(link)) {
                continue;
            }
            match written {
                Written::Now => now.push((direction, Vec::new())),
                Written::Before => match current(at, this, direction).await {
                    Ok(others) => now.push((direction, others)),
                    Err(e) => {
                        let links = self.links.iter().map(|(link, _)| *link).filter(asked);
                        rest.failed(format!("read what #{this} depends on"), e, |cmd| {
                            links.fold(cmd, ask)
                        })?;
                    }
                },
            }
        }
        for (link, meta) in &self.links {
            let Some((_, others)) = now.iter().find(|(d, _)| *d == link.direction) else {
                continue;
            };
            if others.contains(&meta.index) == (link.change == Change::Add) {
                support::note(at.term, &link.already(this));
                continue;
            }
            match link.send(at, this, meta).await {
                Ok(_) => rest.done(link.done(this)),
                Err(e) => rest.failed(link.step(this), e, |cmd| ask(cmd, *link))?,
            }
        }
        Ok(())
    }
}

/// Refuse a repository that has issue dependencies switched off. Forgejo answers a change to one
/// there with the 404 of an issue that does not exist, and a new issue would be made by then. One
/// that cannot be read, for which a token that may write issues is not enough, is not refused.
async fn dependencies_are_on(api: &Api, slug: &RepoSlug) -> Result<()> {
    let Ok(repo) = api.repo().get(&slug.owner, &slug.name).await else { return Ok(()) };
    match repo.internal_tracker.and_then(|tracker| tracker.enable_issue_dependencies) {
        Some(false) => Err(support::usage(format!(
            "issue dependencies are switched off in {slug}; an administrator of the repository \
             can switch them on in its settings, under the issue tracker"
        ))),
        _ => Ok(()),
    }
}

/// `e`, from a request about dependencies: the reason for a 404 when it is that `slug` does not
/// use them, and `e` itself otherwise.
pub async fn explained(api: &Api, slug: &RepoSlug, e: Error) -> Error {
    if !e.answered_not_found() {
        return e;
    }
    dependencies_are_on(api, slug).await.err().unwrap_or(e)
}

fn ask(cmd: Command, link: Link) -> Command {
    cmd.flag_value(link.flag(), &link.other.to_string())
}

/// `issue`, as a dependency names it. Its repository is spelled as Forgejo has it: the names are
/// compared to the letter there, and an `-R O/R` for `o/r` would make it one between two
/// repositories, which an instance may not allow.
fn named_as_stored(slug: &RepoSlug, index: i64, issue: &Issue) -> IssueMeta {
    let stored = issue.repository.as_ref().filter(|r| !r.owner.is_empty() && !r.name.is_empty());
    let (owner, repo) = match stored {
        Some(repo) => (repo.owner.clone(), repo.name.clone()),
        None => (slug.owner.clone(), slug.name.clone()),
    };
    IssueMeta { index, owner, repo }
}

/// The numbers `this` depends on, or that depend on it, in its own repository.
async fn current(at: At<'_>, this: IssueIndex, direction: Direction) -> Result<Vec<i64>> {
    let (api, RepoSlug { owner, name, .. }, n) = (at.api.issue(), at.slug, this.get());
    let issues: Vec<Issue> = match direction {
        Direction::BlockedBy => {
            let query = Default::default();
            api.list_issue_dependencies(owner, name, n, &query).try_collect().await?
        }
        Direction::Blocks => {
            api.list_blocks(owner, name, n, &Default::default()).try_collect().await?
        }
    };
    let here = |issue: &Issue| {
        issue
            .repository
            .as_ref()
            .is_none_or(|r| r.full_name.is_empty() || at.slug.is_full_name(&r.full_name))
    };
    Ok(issues.into_iter().filter(here).map(|i| i.number.get()).collect())
}

/// Whether the issue a step is about was written by this command, and so has nothing yet.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Written {
    Now,
    Before,
}

/// Where the steps after a write are taken.
#[derive(Clone, Copy)]
pub struct At<'a> {
    pub api: &'a Api,
    pub slug: &'a RepoSlug,
    pub term: &'a Term,
}

// ------------------------------------------------------------------------- several steps

/// The last steps of a `create` or an `edit`, which do not need one another: each is tried, and
/// [`Rest::finish`] answers for those that failed.
pub struct Rest {
    steps: Steps,
    /// `fjo issue edit 42`, for the failed ones to be asked for again with.
    again: Command,
    asked: bool,
    failed: Vec<(String, Error)>,
    /// Commands for what no flag of `again` does.
    others: Vec<Carried>,
    withheld: Option<Error>,
}

impl Rest {
    /// After `steps`; `again` is the `edit` command of the issue they are on.
    pub fn after(steps: Steps, again: Command) -> Self {
        let (failed, others) = (Vec::new(), Vec::new());
        Self { steps, again, asked: false, failed, others, withheld: None }
    }

    pub fn done(&mut self, step: String) {
        self.steps.done(step);
    }

    /// Take back a `step` that turned out not to have happened after all.
    pub fn not_done(&mut self, step: &str) {
        self.steps.not_done(step);
    }

    /// Whether `step` was done.
    pub fn did(&self, step: &str) -> bool {
        self.steps.did(step)
    }

    /// `step` failed with `e`; `flags` adds to the `edit` command what asks for it again.
    ///
    /// The error itself, at once, when nothing at all was done or tried before it: running the
    /// command again repeats nothing. A write that a dry run withheld is no failure, and the next one is shown too.
    pub fn failed(
        &mut self,
        step: String,
        e: Error,
        flags: impl FnOnce(Command) -> Command,
    ) -> Result<()> {
        if self.take(step, e)? {
            self.again = flags(self.again.clone());
            self.asked = true;
        }
        Ok(())
    }

    /// [`Rest::failed`] for a step the later ones do not wait for even when it is the first: they
    /// are tried too, unless `e` would stop them as well (the credential, the connection).
    pub fn failed_first(
        &mut self,
        step: String,
        e: Error,
        flags: impl FnOnce(Command) -> Command,
    ) -> Result<()> {
        if forgejo_core::dry_run::withheld(&e) || self.steps.reports(&e) || e.stops_a_batch() {
            return self.failed(step, e, flags);
        }
        self.failed.push((step, e));
        self.again = flags(self.again.clone());
        self.asked = true;
        Ok(())
    }

    /// `step` failed with `e`, and `other` is the command that takes it.
    pub fn failed_apart(&mut self, step: &str, e: Error, other: Option<Carried>) -> Result<()> {
        if self.take(step.to_owned(), e)? {
            self.others.extend(other);
        }
        Ok(())
    }

    /// `others` are the commands of steps that were not tried.
    pub fn left(&mut self, others: impl IntoIterator<Item = Carried>) {
        self.others.extend(others);
    }

    /// Whether `e`, of `step`, is a failure to report at the end.
    fn take(&mut self, step: String, e: Error) -> Result<bool> {
        if forgejo_core::dry_run::withheld(&e) {
            self.withheld.get_or_insert(e);
            return Ok(false);
        }
        // After another failure the rest is tried too, so that the report leaves none out.
        if self.failed.is_empty() && !self.steps.reports(&e) {
            return Err(e);
        }
        self.failed.push((step, e));
        Ok(true)
    }

    /// The end of the command: an error when a step failed or a dry run withheld one.
    pub fn finish(self) -> Result<()> {
        if self.failed.is_empty() {
            return self.withheld.map_or(Ok(()), Err);
        }
        let again = self.asked.then_some(self.again);
        let retry = again.clone().map(Carried::from).into_iter().chain(self.others);
        let mut failed = match self.steps.several(self.failed, retry) {
            Ok(e) => return Err(e),
            Err(failed) => failed,
        };
        // Nothing was done. The commands besides `again` only show what was.
        if failed.len() == 1 {
            return failed.pop().map_or(Ok(()), |(_, e)| Err(e));
        }
        let failed = steps::failures(failed);
        let (phase, total, retry) = (TargetsPhase::Act, failed.len(), again.into_iter().collect());
        Err(Error::new(ErrorKind::TargetsFailed { phase, failed, total, retry }))
    }
}

// ----------------------------------------------------------------------- what came of it

/// The part of a write that Forgejo can leave out with a success: what the caller may not write
/// (`CreateIssue` and `EditPullRequest` in `routers/api/v1/repo`), the assignees and the due date
/// of a locked issue whoever asks (`hackEditIssue` in `routers/api/v1/api.go`), and the base of a
/// merged pull request.
#[derive(Debug, Default)]
pub struct Asked {
    pub labels: Option<Vec<LabelId>>,
    /// 0 for none.
    pub milestone: Option<i64>,
    pub assignees: Option<Vec<String>>,
    pub due: Option<Due>,
    pub base: Option<String>,
}

/// The same part of an issue or pull request as it is.
#[derive(Debug, Default)]
pub struct Got {
    labels: Vec<LabelId>,
    milestone: i64,
    milestone_title: String,
    assignees: Vec<String>,
    due: Option<Timestamp>,
    base: String,
}

impl From<&Issue> for Got {
    fn from(issue: &Issue) -> Self {
        Self {
            labels: issue.labels.iter().map(|l| l.id).collect(),
            milestone: issue.milestone.as_ref().map_or(0, |m| m.id.get()),
            milestone_title: issue.milestone.as_ref().map(|m| m.title.clone()).unwrap_or_default(),
            assignees: issue.assignees.iter().map(|u| u.login.clone()).collect(),
            due: issue.due_date.filter(|t| !t.is_unset()),
            base: String::new(),
        }
    }
}

impl From<&PullRequest> for Got {
    fn from(pr: &PullRequest) -> Self {
        Self {
            labels: pr.labels.iter().map(|l| l.id).collect(),
            milestone: pr.milestone.as_ref().map_or(0, |m| m.id.get()),
            milestone_title: pr.milestone.as_ref().map(|m| m.title.clone()).unwrap_or_default(),
            assignees: pr.assignees.iter().map(|u| u.login.clone()).collect(),
            due: pr.due_date.filter(|t| !t.is_unset()),
            base: pr.base.as_ref().map(|b| b.r#ref.clone()).unwrap_or_default(),
        }
    }
}

/// One part of an [`Asked`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Part {
    Labels,
    Milestone,
    Assignees,
    Due,
    Base,
}

/// The parts of a write that were not made, never none. Shown as `labels, milestone`.
#[derive(Debug, PartialEq, Eq)]
pub struct LeftOut(pub Vec<Part>);

impl fmt::Display for LeftOut {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let words = self.0.iter().map(|part| match part {
            Part::Labels => "labels",
            Part::Milestone => "milestone",
            Part::Assignees => "assignees",
            Part::Due => "due date",
            Part::Base => "base branch",
        });
        f.write_str(&words.collect::<Vec<_>>().join(", "))
    }
}

impl Asked {
    /// The parts that are not `now` as asked, but as they were `before`; `None` when nothing is.
    /// One that somebody else changed meanwhile counts as changed, where `before` is known: for the
    /// milestone see [`Asked::moved`].
    pub fn left_out(&self, before: Option<&Got>, now: &Got) -> Option<LeftOut> {
        let ids = |a: &[LabelId], b: &[LabelId]| same_set(a, b, |a, b| a == b);
        let names = |a: &[String], b: &[String]| same_set(a, b, |a, b| same_name_ci(a, b));
        // Whether a part is `now` as asked, and whether it is as it was.
        let left = |made: Option<bool>, as_it_was: &dyn Fn(&Got) -> bool| {
            made == Some(false) && before.is_none_or(as_it_was)
        };
        let due = |due: &Due| match due {
            Due::On(day) => now.due.is_some_and(|due| day.is(due)),
            Due::Never => now.due.is_none(),
        };
        let parts = [
            (
                Part::Labels,
                left(self.labels.as_ref().map(|a| ids(a, &now.labels)), &|b| {
                    ids(&b.labels, &now.labels)
                }),
            ),
            (
                Part::Milestone,
                left(self.milestone.map(|a| a == now.milestone), &|b| b.milestone == now.milestone),
            ),
            (
                Part::Assignees,
                left(self.assignees.as_ref().map(|a| names(a, &now.assignees)), &|b| {
                    names(&b.assignees, &now.assignees)
                }),
            ),
            (Part::Due, left(self.due.as_ref().map(due), &|b| b.due == now.due)),
            (Part::Base, left(self.base.as_ref().map(|a| *a == now.base), &|b| b.base == now.base)),
        ];
        let left: Vec<Part> = parts.into_iter().filter_map(|(p, left)| left.then_some(p)).collect();
        (!left.is_empty()).then_some(LeftOut(left))
    }

    /// The error of an edit of `this` that finds it in another milestone than was asked for and than
    /// it was in `before`: `None` when it is not.
    pub fn moved(&self, this: IssueIndex, before: Option<&Got>, now: &Got) -> Option<Error> {
        let (asked, before) = (self.milestone?, before?.milestone);
        let elsewhere = now.milestone != asked && now.milestone != before;
        elsewhere.then(|| moved(this, Some(now.milestone_title.as_str()).filter(|t| !t.is_empty())))
    }

    /// Whether any part was made, `left` and, with `moved`, the milestone not being so.
    pub fn made_any(&self, left: Option<&LeftOut>, moved: bool) -> bool {
        let Self { labels, milestone, assignees, due, base } = self;
        [labels.is_some(), milestone.is_some(), assignees.is_some(), due.is_some(), base.is_some()]
            .into_iter()
            .filter(|asked| *asked)
            .count()
            > left.map_or(0, |left| left.0.len()) + usize::from(moved)
    }
}

fn same_set<T>(a: &[T], b: &[T], same: impl Fn(&T, &T) -> bool) -> bool {
    let within = |these: &[T], those: &[T]| these.iter().all(|x| those.iter().any(|y| same(x, y)));
    within(a, b) && within(b, a)
}

/// The error of an edit that Forgejo answered with success and left `what` out of, on a locked
/// issue that `unlock` unlocks.
pub fn not_made_while_locked(what: &LeftOut, this: IssueIndex, unlock: &Command) -> Error {
    support::not_made(format!(
        "the {what} did not change: #{this} is locked, and Forgejo ignores that part of an edit to \
         a locked issue, and answers with success, whoever asks. Unlock it first with `{unlock}`"
    ))
}

/// The error of a change of milestone that finds `this` in `now`, where somebody else put it.
pub fn moved(this: IssueIndex, now: Option<&str>) -> Error {
    let now = now.map_or("no milestone".to_owned(), |title| format!("milestone {title:?}"));
    support::not_made(format!(
        "#{this} is now in {now}: somebody else changed its milestone at the same time"
    ))
}

/// The error of an edit that Forgejo answered with success and left `what` out of.
pub fn not_made(what: impl fmt::Display, slug: &RepoSlug) -> Error {
    support::not_made(format!(
        "the {what} did not change: Forgejo ignores that part of an edit, and answers with \
         success, for an account that cannot write to {slug}"
    ))
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use forgejo_core::http::FakeTransport;
    use forgejo_core::http::transport::{Canned, RecordedCall};
    use serde_json::json;

    use super::*;
    use crate::cmd::support::testing as t;

    const ISSUES: &str = "/api/v1/repos/o/r/issues";
    const PULL: &str = "/api/v1/repos/o/r/pulls/6";
    const LABELS: &str = "/api/v1/repos/o/r/labels";

    fn at(n: &str) -> String {
        format!("{ISSUES}/{n}")
    }

    /// `o/r`, which the server spells `O/R`: issues 5, 7 and 8 and pull request 6. Issue 5 waits for 8,
    /// and every write is accepted and answered as Forgejo does for somebody who may make it.
    fn server() -> FakeTransport {
        with_dependencies(true)
    }

    fn with_dependencies(on: bool) -> FakeTransport {
        with(t::transport(), on)
    }

    /// `fake`, whose own routes come first, with the rest of [`server`].
    fn with(fake: FakeTransport, on: bool) -> FakeTransport {
        let mut fake = fake.fallback(Canned::json(404, r#"{"message":"no"}"#));
        for n in [5, 7, 8] {
            let issue = json!({"id": n * 10, "number": n, "title": "T", "state": "open",
                "repository": {"owner": "O", "name": "R", "full_name": "O/R"}});
            fake = t::on(fake, "GET", &at(&n.to_string()), Canned::json(200, issue.to_string()));
            fake = t::on_fn(fake, "PATCH", &at(&n.to_string()), patched(issue));
        }
        let repo = format!(r#"{{"internal_tracker":{{"enable_issue_dependencies":{on}}}}}"#);
        fake = t::on(fake, "GET", "/api/v1/repos/o/r", Canned::json(200, repo));
        for (n, waits) in [("5", r#"[{"id":80,"number":8}]"#), ("6", "[]")] {
            for (side, there) in [("dependencies", waits), ("blocks", "[]")] {
                let path = format!("{}/{side}", at(n));
                fake = t::on(fake, "GET", &path, t::one_page(there));
                for method in ["POST", "DELETE"] {
                    fake = t::on(fake, method, &path, Canned::json(201, r#"{"id":50,"number":5}"#));
                }
            }
        }
        let pull = r#"{"id":60,"number":6,"title":"T","state":"open","html_url":"https://forge.test/o/r/pulls/6","milestone":{"id":4,"title":"1.0"}}"#;
        let fake = t::on(fake, "GET", PULL, Canned::json(200, pull));
        let fake = t::on_fn(fake, "PATCH", PULL, patched(serde_json::from_str(pull).unwrap()));
        let fake = t::on(fake, "PATCH", &at("6"), Canned::json(201, r#"{"id":61,"number":6}"#));
        t::on_fn(fake, "GET", LABELS, |c| t::paged(c, r#"[{"id":2,"name":"bug"}]"#))
    }

    /// `was` with the texts and the due date a `PATCH` sends: what Forgejo leaves out for some is
    /// left out here for everybody.
    fn patched(was: serde_json::Value) -> impl Fn(&RecordedCall) -> Canned + Send + Sync {
        move |call| {
            let mut now = was.clone();
            let sent: serde_json::Value = serde_json::from_str(&call.body_str()).unwrap();
            let locked = was["is_locked"] == true;
            let kept =
                |key: &str| ["title", "body"].contains(&key) || (key == "due_date" && !locked);
            for (key, value) in sent.as_object().unwrap().iter().filter(|(key, _)| kept(key)) {
                now[key] = value.clone();
            }
            Canned::json(201, now.to_string())
        }
    }

    /// `METHOD path body` of each write.
    fn writes(fake: &FakeTransport) -> Vec<String> {
        let calls = fake.calls().into_iter().filter(|c| c.method.as_str() != "GET");
        calls
            .map(|c| {
                let path = c.path.trim_start_matches("/api/v1/repos/o/r/");
                format!("{} {path} {}", c.method, c.body_str())
            })
            .collect()
    }

    fn run(argv: &[&str]) -> (Result<()>, Vec<String>, String) {
        let fake = Arc::new(server());
        let argv: Vec<&str> = argv.iter().copied().chain(["-R", "o/r"]).collect();
        let (ran, said) = t::run_said(&argv, fake.clone(), t::checkout);
        (ran, writes(&fake), said)
    }

    /// Bug this prevents: a due date and its removal in one body, which Forgejo reads as a removal.
    #[test]
    fn a_due_date_is_one_property() {
        let day = "2026-12-31".parse::<DueDay>().unwrap();
        let sent = |due: Due| serde_json::to_value(due).unwrap();
        assert_eq!(sent(Due::On(day)), json!({"due_date": "2026-12-31T23:59:59+13:00"}));
        assert_eq!(sent(Due::Never), json!({"unset_due_date": true}));
    }

    /// Bug this prevents: a due date that is overdue half a day early, and shown a day late, on a
    /// server west of UTC. Its zone is in every timestamp it writes: the issue's, or else the
    /// repository's.
    #[test]
    fn a_due_date_ends_with_the_day_where_the_server_is() {
        let there = json!({"id": 90, "number": 9, "title": "T", "state": "open", "body": "",
            "created_at": "2026-06-01T08:00:00-05:00", "due_date": "2026-12-31T23:59:59-05:00",
            "head": {"ref": "x"}, "base": {"ref": "main"}});
        let made = json!({"id": 90, "number": 9, "title": "T",
            "due_date": "2026-12-31T22:59:59-05:00"});
        let there = || Canned::json(200, there.to_string());
        let run = |argv: &str| {
            let repo = r#"{"full_name":"o/r","created_at":"2026-01-01T08:00:00-05:00"}"#;
            let fake = t::on(t::transport(), "GET", "/api/v1/repos/o/r", Canned::json(200, repo));
            let mut fake = with(fake, true);
            for path in [&at("9"), "/api/v1/repos/o/r/pulls/9"] {
                fake = t::on(fake, "GET", path, there());
                fake = t::on(fake, "PATCH", path, there());
            }
            fake = t::on(fake, "GET", "/api/v1/repos/o/r/pulls", t::one_page("[]"));
            for path in [ISSUES, "/api/v1/repos/o/r/pulls"] {
                fake = t::on(fake, "POST", path, Canned::json(201, made.to_string()));
            }
            let fake = Arc::new(fake);
            let argv: Vec<&str> = argv.split(' ').chain(["-R", "o/r"]).collect();
            let said = t::run_both(&argv, &fake, t::checkout);
            said.result.unwrap_or_else(|e| panic!("{argv:?}: {e:?}"));
            (writes(&fake).concat(), said.out)
        };
        for command in ["issue edit 9", "pr edit 9"] {
            let (sent, _) = run(&format!("{command} --deadline 2026-12-31"));
            assert!(sent.contains(r#""due_date":"2026-12-31T23:59:59-04:00""#), "{sent}");
        }
        for command in ["issue create", "pr create -B main -H x"] {
            let (sent, _) = run(&format!("{command} --title T --body= --deadline 2026-12-31"));
            assert!(sent.contains(r#""due_date":"2027-01-01T03:59:59Z""#), "{sent}");
        }
        assert!(run("issue view 9").1.contains("Due: 2026-12-31"));
    }

    #[test]
    fn a_ref_is_never_empty() {
        assert!("  ".parse::<IssueRef>().is_err());
        assert_eq!(" main ".parse::<IssueRef>().unwrap().as_str(), "main");
        assert_eq!(RefEdit { set: None, remove_ref: true }.change().as_deref(), Some(""));
        assert_eq!(RefEdit::default().change(), None);
    }

    /// Bug this prevents: an issue linked to a branch that is not there, since Forgejo stores
    /// whatever it is given.
    #[test]
    fn a_ref_that_names_nothing_is_refused_before_anything_is_written() {
        let create = &["issue", "create", "--title", "T", "-b", "x"][..];
        let edit = &["issue", "edit", "5", "--title", "N"][..];
        for (name, says) in [
            ("nope", "has no branch called \"nope\"; see `fjo branch list"),
            ("refs/heads/nope", "no branch called"),
            ("refs/tags/nope", "has no tag called"),
            ("v1", "--ref refs/tags/v1"),
            ("main", ""),
            ("refs/heads/main", ""),
            ("refs/tags/v1", ""),
            ("ABCDEF0123456789abcdef0123456789abcdef01", ""),
            ("0000000000000000000000000000000000000000", "o/r has no commit 0000000"),
            // Its start alone is looked for as a branch.
            ("abcdef0", "has no branch called"),
            // Not told apart from one that is there.
            ("closed", ""),
        ] {
            for command in [create, edit] {
                let there = |path: &str| format!("/api/v1/repos/o/r/{path}");
                let fake = t::on(server(), "GET", &there("branches/main"), Canned::json(200, "{}"));
                let fake = t::on(fake, "GET", &there("tags/v1"), Canned::json(200, "{}"));
                let fake = t::on(fake, "GET", &there("branches/closed"), Canned::json(403, "{}"));
                let sha = "abcdef0123456789abcdef0123456789abcdef01";
                let commit = there(&format!("git/commits/{sha}"));
                let fake = t::on(fake, "GET", &commit, Canned::json(200, "{}"));
                let made = Canned::json(201, r#"{"id":90,"number":9,"title":"T"}"#);
                let fake = Arc::new(t::on(fake, "POST", ISSUES, made));
                let argv: Vec<&str> =
                    command.iter().copied().chain(["--ref", name, "-R", "o/r"]).collect();
                let ran = t::run_said(&argv, fake.clone(), t::checkout).0;
                assert_eq!(writes(&fake).len(), usize::from(says.is_empty()), "{argv:?}");
                match ran {
                    Ok(()) => assert!(says.is_empty(), "{argv:?}"),
                    Err(e) => {
                        assert_eq!(e.exit_code(), 2, "{e:?}");
                        assert!(e.to_string().contains(says) && !says.is_empty(), "{argv:?}: {e}");
                    }
                }
            }
        }
    }

    /// Bug this prevents: a dependency already there sent again, which Forgejo answers with a 500;
    /// one that is not there reported as removed; and a repository spelled as `-R` had it, which
    /// Forgejo takes for another one.
    #[test]
    fn only_dependencies_that_change_are_written_in_the_repositorys_own_spelling() {
        let (ran, wrote, _) = run(&[
            "issue",
            "edit",
            "5",
            "--add-blocked-by",
            "8",
            "--add-blocked-by",
            "7",
            "--add-blocked-by",
            "7",
            "--remove-blocks",
            "7",
        ]);
        ran.unwrap();
        let sent = r#"{"index":7,"owner":"O","repo":"R"}"#;
        assert_eq!(wrote.len(), 1, "{wrote:?}");
        assert!(wrote[0].starts_with("POST ") && wrote[0].ends_with(sent), "{wrote:?}");
        assert!(wrote[0].contains("issues/5/dependencies"), "{wrote:?}");
    }

    /// Bug this prevents: a dependency turned round by adding the new one first, which Forgejo
    /// refuses as a circle while the old one is there.
    #[test]
    fn a_dependency_is_turned_round_by_removing_it_first() {
        let (ran, wrote, _) =
            run(&["issue", "edit", "5", "--add-blocks", "8", "--remove-blocked-by", "8"]);
        ran.unwrap();
        let told: Vec<&str> = wrote.iter().filter_map(|w| w.split(" {").next()).collect();
        assert_eq!(told.len(), 2, "{wrote:?}");
        assert!(told[0].starts_with("DELETE") && told[0].ends_with("5/dependencies"), "{told:?}");
        assert!(told[1].starts_with("POST") && told[1].ends_with("5/blocks"), "{told:?}");
    }

    /// Bug this prevents: an issue created, or its other changes made, and only then a dependency
    /// found to be on an issue nobody has, or on itself.
    #[test]
    fn a_dependency_that_cannot_be_is_refused_before_anything_is_written() {
        let create = &["issue", "create", "--title", "T", "-b", "x"];
        let cases: &[(&[&str], &[&str], i32)] = &[
            (create, &["--blocked-by", "99"], 5),
            (create, &["--blocked-by", "7", "--blocks", "7"], 2),
            (&["issue", "edit", "5", "--title", "N"], &["--add-blocks", "99"], 5),
            (&["issue", "edit", "5", "--title", "N"], &["--add-blocks", "5"], 2),
            (
                &["issue", "edit", "5", "--title", "N"],
                &["--add-blocks", "7", "--remove-blocks", "7"],
                2,
            ),
            (&["pr", "edit", "6", "--title", "N"], &["--add-blocked-by", "99"], 5),
            (&["pr", "edit", "6", "--title", "N"], &["--add-blocked-by", "6"], 2),
            (&["pr", "create", "-B", "main", "-H", "x", "--title", "T"], &["--blocks", "99"], 5),
        ];
        for (command, flags, exit) in cases {
            let argv: Vec<&str> = command.iter().chain(*flags).copied().collect();
            let (ran, wrote, _) = run(&argv);
            let e = ran.expect_err("refused");
            assert_eq!(e.exit_code(), *exit, "{argv:?}: {e:?}");
            assert_eq!(wrote, [""; 0], "{argv:?}");
        }
    }

    /// Bug this prevents: an issue created, and then "there is no issue 1", in a repository that
    /// has dependencies switched off: Forgejo answers a change to one with a bare 404 there.
    #[test]
    fn dependencies_that_are_switched_off_are_said_before_anything_is_written() {
        let cases: &[(&[&str], usize)] = &[
            (&["issue", "create", "--title", "T", "-b", "x", "--blocked-by", "7"], 0),
            (&["issue", "edit", "5", "--title", "N", "--add-blocks", "7"], 0),
            (&["pr", "edit", "6", "--title", "N", "--remove-blocked-by", "7"], 0),
            // These two write nothing else, so the reason is looked for only after the 404.
            (&["issue", "depends", "list", "7"], 0),
            (&["issue", "depends", "add", "7", "--blocks", "5"], 1),
        ];
        for (argv, sent) in cases {
            let fake = Arc::new(with_dependencies(false));
            let argv: Vec<&str> = argv.iter().copied().chain(["-R", "o/r"]).collect();
            let (ran, _) = t::run_said(&argv, fake.clone(), t::checkout);
            let e = ran.expect_err("refused");
            assert_eq!(e.exit_code(), 2, "{argv:?}: {e:?}");
            assert!(e.to_string().contains("switched off in o/r"), "{argv:?}: {e}");
            assert_eq!(writes(&fake).len(), *sent, "{argv:?}");
        }
    }

    /// Bug this prevents: `issue create --blocked-by` refused for a token that may write issues but
    /// not read the repository, which only the check beforehand needs, and a due date that is half
    /// a day early for it, with nothing said, though an issue tells the server's time zone.
    #[test]
    fn a_repository_that_cannot_be_read_stops_nothing() {
        let no = r#"{"message":"token does not have at least one of required scope(s)"}"#;
        let old = r#"[{"id":10,"number":1,"title":"T","created_at":"2026-01-02T03:04:05-05:00"}]"#;
        for (issues, due) in
            [(old, "2026-12-31T23:59:59-04:00"), ("[]", "2026-12-31T23:59:59+13:00")]
        {
            let fake = t::on(t::transport(), "GET", "/api/v1/repos/o/r", Canned::json(403, no));
            let fake = t::on(fake, "GET", ISSUES, t::one_page(issues));
            let fake = Arc::new(with(fake, true));
            let argv = ["issue", "edit", "5", "--add-blocks", "7", "--deadline", "2026-12-31"];
            let argv: Vec<&str> = argv.into_iter().chain(["-R", "o/r"]).collect();
            let t::Said { result, err: said, .. } = t::run_both(&argv, &fake, t::checkout);
            result.expect("both were made");
            let wrote = writes(&fake);
            assert_eq!(wrote[0], format!(r#"PATCH issues/5 {{"due_date":"{due}"}}"#));
            assert!(wrote[1].starts_with("POST issues/5/blocks"), "{wrote:?}");
            assert_eq!(said.contains("time zone of the server"), issues == "[]", "{said}");
        }
    }

    /// Bug this prevents: an empty title, which Forgejo ignores, reported as an update.
    #[test]
    fn an_empty_title_is_refused() {
        for argv in [["issue", "edit", "5", "--title", " "], ["pr", "edit", "6", "--title", ""]] {
            let (ran, wrote, _) = run(&argv);
            assert_eq!(ran.expect_err("refused").exit_code(), 2);
            assert_eq!(wrote, [""; 0]);
        }
    }

    /// Bug this prevents: `pr edit -m ''` sending `milestone: 0` to the pull request, which its
    /// route reads as "leave the milestone" and answers with success.
    #[test]
    fn a_pull_requests_milestone_is_cleared_through_its_issue() {
        let (ran, wrote, _) = run(&["pr", "edit", "6", "-m", "", "--deadline", "2026-12-31"]);
        ran.unwrap();
        assert_eq!(
            wrote,
            [
                r#"PATCH pulls/6 {"due_date":"2026-12-31T23:59:59+13:00"}"#,
                r#"PATCH issues/6 {"milestone":0}"#,
            ]
        );
    }

    /// Bug this prevents: "Created" and "Updated" for labels, assignees or a milestone that
    /// Forgejo left out because the caller may not set them. It says so with nothing but what it
    /// answers.
    #[test]
    fn what_forgejo_leaves_out_is_said() {
        let made =
            r#"{"id":90,"number":9,"title":"T","html_url":"https://forge.test/o/r/issues/9"}"#;
        let fake = t::on(server(), "POST", ISSUES, Canned::json(201, made));
        let argv = ["issue", "create", "--title", "T", "-b", "x", "-l", "bug", "-a", "ann"];
        let argv: Vec<&str> =
            argv.into_iter().chain(["--deadline", "2026-12-31", "-R", "o/r"]).collect();
        let t::Said { result: ran, out: printed, err: said } =
            t::run_both(&argv, &Arc::new(fake), t::checkout);
        ran.expect("the issue is there");
        assert!(printed.contains("issues/9"), "{printed}");
        assert!(said.contains("without its labels, assignees, due date"), "{said}");

        for (what, flags) in
            [("assignees", ["--add-assignee", "ann"]), ("base branch", ["--base", "dev"])]
        {
            let argv: Vec<&str> = ["pr", "edit", "6"].into_iter().chain(flags).collect();
            let (ran, ..) = run(&argv);
            let e = ran.expect_err("nothing changed");
            assert_eq!(e.exit_code(), 1, "{e:?}");
            assert!(e.to_string().contains(&format!("the {what} did not change")), "{e}");

            let argv: Vec<&str> = argv.into_iter().chain(["--title", "N"]).collect();
            let (ran, ..) = run(&argv);
            let e = ran.expect_err("one part did not change");
            let ErrorKind::PartlyDone { what: done, failed, .. } = e.kind() else {
                panic!("{e:?}")
            };
            assert_eq!(
                (done.as_str(), &failed[0].0),
                ("#6 was updated", &format!("change the {what}"))
            );
        }
    }

    /// Bug this prevents: "Updated" for the assignees and the due date of a locked issue, which
    /// Forgejo leaves as they are whoever asks, and "cannot write to o/r" said to its owner.
    #[test]
    fn what_forgejo_leaves_out_of_an_edit_to_a_locked_issue_is_said() {
        let issue = json!({"id": 90, "number": 9, "title": "T", "state": "open", "is_locked": true,
            "due_date": "2026-01-01T10:59:59Z", "assignees": [{"id": 3, "login": "bob"}]});
        let run = |flags: &[&str]| {
            let fake = t::on(server(), "GET", &at("9"), Canned::json(200, issue.to_string()));
            let fake = t::on_fn(fake, "PATCH", &at("9"), patched(issue.clone()));
            let argv: Vec<&str> =
                ["issue", "edit", "9", "-R", "o/r"].iter().chain(flags).copied().collect();
            t::run_said(&argv, Arc::new(fake), t::checkout).0
        };
        for (flags, what) in [
            (&["--deadline", "2026-12-31"][..], "due date"),
            (&["--remove-deadline"], "due date"),
            (&["--add-assignee", "ann"], "assignees"),
            (&["--remove-assignee", "bob", "--deadline", "2026-12-31"], "assignees, due date"),
        ] {
            let e = run(flags).expect_err("nothing changed");
            assert_eq!(e.exit_code(), 1, "{e:?}");
            let said = e.to_string();
            assert!(said.contains(&format!("the {what} did not change: #9 is locked")), "{said}");
            assert!(said.contains("with `fjo issue unlock 9 "), "{said}");

            let flags: Vec<&str> = flags.iter().copied().chain(["--title", "N"]).collect();
            let e = run(&flags).expect_err("one part did not change");
            let ErrorKind::PartlyDone { what: done, retry, .. } = e.kind() else { panic!("{e:?}") };
            assert_eq!(done, "the other changes were made to #9");
            let retry = retry[0].to_string();
            assert!(retry.ends_with(&flags[..flags.len() - 2].join(" ")), "{retry}");
        }
        // What is as asked already did not fail to change.
        run(&["--deadline", "2026-01-01", "--title", "N"]).expect("nothing was left out");
    }

    /// Bug this prevents: `pr edit -B` on a merged pull request saying "Updated", for a base that
    /// Forgejo leaves as it is.
    #[test]
    fn the_base_of_a_merged_pull_request_is_refused_before_anything_is_written() {
        let merged = r#"{"id":70,"number":7,"title":"T","state":"closed","merged":true,"base":{"ref":"main"}}"#;
        let run = |flags: &[&str]| {
            let path = "/api/v1/repos/o/r/pulls/7";
            let fake = t::on(server(), "GET", path, Canned::json(200, merged));
            let fake = t::on(fake, "PATCH", path, Canned::json(201, merged));
            let fake = Arc::new(fake);
            let argv: Vec<&str> =
                ["pr", "edit", "7", "-R", "o/r"].iter().chain(flags).copied().collect();
            (t::run_said(&argv, fake.clone(), t::checkout).0, writes(&fake).len())
        };
        let (ran, wrote) = run(&["--title", "N", "-B", "dev"]);
        let e = ran.expect_err("refused");
        assert_eq!((e.exit_code(), wrote), (2, 0), "{e:?}");
        assert!(e.to_string().contains("#7 is merged already"), "{e}");
        let (ran, wrote) = run(&["--title", "N", "-B", "main"]);
        ran.expect("the base is as asked");
        assert_eq!(wrote, 1);
    }

    /// Bug this prevents: `pr edit --add-label prio/high` sending the whole set, of which Forgejo
    /// keeps the last of an exclusive scope: the new label was lost and the account blamed. And a
    /// label that was refused keeping the title, the dependencies and the board from being tried.
    #[test]
    fn a_label_goes_through_its_own_route_and_stops_nothing() {
        for (command, number) in [("pr", "6"), ("issue", "5")] {
            let path = format!("{}/labels", at(number));
            let argv = [
                command,
                "edit",
                number,
                "--add-label",
                "bug",
                "--title",
                "N",
                "--add-blocks",
                "7",
                "-R",
                "o/r",
            ];
            for (status, body) in
                [(200, r#"[{"id":2,"name":"bug"}]"#), (403, r#"{"message":"no"}"#)]
            {
                let fake = Arc::new(t::on(server(), "POST", &path, Canned::json(status, body)));
                let ran = t::run_said(&argv, fake.clone(), t::checkout).0;
                let wrote = writes(&fake);
                assert_eq!(wrote.len(), 3, "{wrote:?}");
                assert!(wrote[0].ends_with(r#"/labels {"labels":[2]}"#), "{wrote:?}");
                assert!(!wrote[1].contains("labels"), "{wrote:?}");
                if status == 200 {
                    ran.expect("all of it was done");
                    continue;
                }
                let e = ran.expect_err("the label was refused");
                let ErrorKind::PartlyDone { failed, retry, .. } = e.kind() else { panic!("{e:?}") };
                assert_eq!((failed.len(), retry.len()), (1, 1), "{e:?}");
                let retry = retry[0].to_string();
                assert!(retry.ends_with(&String::from("-R o/r --add-label bug")), "{retry}");
            }
        }
    }

    /// Bug this prevents: of several steps that failed only one named, the last to be tried or the
    /// first, where none of them had gone through.
    #[test]
    fn every_failure_is_listed_though_nothing_was_done() {
        for (command, number) in [("pr", "6"), ("issue", "5")] {
            let there = json!({"id": 60, "number": 6, "title": "T", "state": "open",
                "labels": [{"id": 3, "name": "old"}, {"id": 4, "name": "older"}]});
            let no = || Canned::json(403, r#"{"message":"no"}"#);
            let labels = format!("{}/labels", at(number));
            let own = if command == "pr" { PULL.to_owned() } else { at("5") };
            let fake = t::on(t::transport(), "GET", &own, Canned::json(200, there.to_string()));
            let fake = t::on(fake, "PATCH", &own, no());
            let fake = t::on(fake, "POST", &labels, no());
            let fake = t::on(fake, "DELETE", &format!("{labels}/old"), no());
            let fake = t::on(fake, "DELETE", &format!("{labels}/older"), no());
            let fake = Arc::new(with(fake, true));
            let edit = [command, "edit", number, "-R", "o/r"];
            let wanted = "--add-label bug --remove-label old --remove-label older";
            let argv: Vec<&str> = edit.into_iter().chain(wanted.split(' ')).collect();
            for (more, steps) in [(&[][..], 3), (&["--title", "N"], 4)] {
                let argv: Vec<&str> = argv.iter().chain(more).copied().collect();
                let e = t::run_said(&argv, fake.clone(), t::checkout).0.expect_err("refused");
                let ErrorKind::TargetsFailed { failed, total, retry, .. } = e.kind() else {
                    panic!("{e:?}")
                };
                assert_eq!((failed.len(), *total), (steps, steps), "{e:?}");
                assert_eq!(e.exit_code(), failed[0].1.exit);
                let asked = argv[5..].join(" ");
                let [retry] = retry.as_slice() else { panic!("{retry:?}") };
                assert!(retry.to_string().ends_with(&asked), "{retry}");
            }
        }
    }

    /// Bug this prevents: a label reported as removed, and still there, when the other request of
    /// the edit was not answered: only the issue says so, and it was not read.
    #[test]
    fn a_removal_is_confirmed_without_the_answer_to_the_patch() {
        let labels = |on: bool| {
            let on: &[_] = if on { &[json!({"id": 3, "name": "old"})] } else { &[] };
            json!({"id": 60, "number": 6, "title": "T", "state": "open", "labels": on}).to_string()
        };
        for (command, number) in [("pr", "6"), ("issue", "5")] {
            let own = if command == "pr" { PULL.to_owned() } else { at("5") };
            // What the reading after the failed request says, and the step that fails for it.
            let cases = [
                (Canned::json(200, labels(false)), None),
                (Canned::json(200, labels(true)), Some("remove label old".to_owned())),
                (
                    Canned::json(500, r#"{"message":"no"}"#),
                    Some(format!("confirm that #{number} no longer has label old")),
                ),
            ];
            for (after, step) in cases {
                let get = || "GET".parse().unwrap();
                let first = Canned::json(200, labels(true));
                let fake = if command == "pr" {
                    let fake = t::on(t::transport(), "GET", PULL, first);
                    t::on(fake, "GET", &at("6"), after)
                } else {
                    t::transport().on_sequence(get(), &own, vec![first, after])
                };
                let fake = t::on(fake, "PATCH", &own, Canned::json(500, r#"{"message":"no"}"#));
                let gone = format!("{}/labels/old", at(number));
                let fake = t::on(fake, "DELETE", &gone, t::empty());
                // Another label is called by its number, so it cannot be taken off by that.
                let named = r#"[{"id":3,"name":"old"},{"id":9,"name":"3"}]"#;
                let fake = t::on_fn(fake, "GET", LABELS, move |c| t::paged(c, named));
                let fake = Arc::new(with(fake, true));
                let argv = [command, "edit", number, "--remove-label", "old", "--title", "N"];
                let argv: Vec<&str> = argv.into_iter().chain(["-R", "o/r"]).collect();
                let e = t::run_said(&argv, fake, t::checkout).0.expect_err("no answer");
                let failed: Vec<&str> = match (e.kind(), &step) {
                    (ErrorKind::PartlyDone { failed, .. }, _)
                    | (ErrorKind::TargetsFailed { failed, .. }, Some(_)) => {
                        failed.iter().map(|(step, _)| step.as_str()).collect()
                    }
                    _ => panic!("{e:?}"),
                };
                let patch = format!("make the other changes to #{number}");
                let wanted: Vec<&str> =
                    [Some(patch.as_str()), step.as_deref()].into_iter().flatten().collect();
                assert_eq!(failed, wanted, "{e:?}");
            }
        }
    }

    /// Bug this prevents: an issue or a pull request made with one of two labels that exclude each
    /// other, by a command that looks its labels up without comparing them.
    #[test]
    fn labels_that_exclude_each_other_are_refused_before_anything_is_written() {
        for argv in [
            &["issue", "create", "--title", "T", "-b", "x", "-l", "prio/low", "-l", "prio/high"][..],
            &["issue", "edit", "5", "--add-label", "prio/low", "--add-label", "prio/high"],
            &[
                "pr",
                "create",
                "-B",
                "main",
                "-H",
                "x",
                "--title",
                "T",
                "-b",
                "",
                "-l",
                "prio/low",
                "-l",
                "prio/high",
            ],
            &["pr", "edit", "6", "--add-label", "prio/low", "--add-label", "prio/high"],
        ] {
            let fake = t::on_fn(t::transport(), "GET", LABELS, |c| {
                t::paged(
                    c,
                    r#"[{"id":3,"name":"prio/low","exclusive":true},{"id":4,"name":"prio/high","exclusive":true}]"#,
                )
            });
            let fake = Arc::new(with(fake, true));
            let argv: Vec<&str> = argv.iter().copied().chain(["-R", "o/r"]).collect();
            let e = t::run_said(&argv, fake.clone(), t::checkout).0.expect_err("refused");
            assert!(e.to_string().contains("exclude each other"), "{argv:?}: {e}");
            assert_eq!((e.exit_code(), writes(&fake).len()), (2, 0), "{argv:?}");
        }
    }

    /// Bug this prevents: "Updated" for a label that Forgejo left out of the ones it answers.
    #[test]
    fn a_label_that_forgejo_leaves_out_is_said() {
        for (command, number) in [("pr", "6"), ("issue", "5")] {
            let labels = r#"[{"id":2,"name":"bug"},{"id":3,"name":"prio/low","exclusive":true}]"#;
            let fake = t::on_fn(t::transport(), "GET", LABELS, move |c| t::paged(c, labels));
            let path = format!("{}/labels", at(number));
            let only = Canned::json(200, r#"[{"id":2,"name":"bug"}]"#);
            let fake = Arc::new(with(t::on(fake, "POST", &path, only), true));
            let argv = [command, "edit", number, "--add-label", "bug", "--add-label", "prio/low"];
            let argv: Vec<&str> = argv.into_iter().chain(["-R", "o/r"]).collect();
            let e = t::run_said(&argv, fake, t::checkout).0.expect_err("one is not on");
            let ErrorKind::PartlyDone { what, failed, retry, .. } = e.kind() else {
                panic!("{e:?}")
            };
            assert_eq!(what, &format!("label bug was added to #{number}"));
            assert_eq!(failed[0].0, format!("add label prio/low to #{number}"));
            let retry = retry[0].to_string();
            assert!(retry.ends_with("-R o/r --add-label prio/low"), "{retry}");
        }
    }

    /// Bug this prevents: an answer that could not be read back after a label was changed ending
    /// the command, with the dependencies it had not come to named nowhere.
    #[test]
    fn a_failed_read_back_does_not_stop_what_is_left() {
        for (command, number, read) in [("pr", "6", PULL), ("issue", "5", &at("5"))] {
            let labels = format!("{}/labels", at(number));
            let there = json!({"id": 60, "number": 6, "title": "T", "state": "open"}).to_string();
            let fake = t::transport().on_sequence(
                "GET".parse().unwrap(),
                read,
                vec![Canned::json(200, there), Canned::json(500, r#"{"message":"no"}"#)],
            );
            let fake = with(fake, true);
            let bug = r#"[{"id":2,"name":"bug"}]"#;
            let fake = Arc::new(t::on(fake, "POST", &labels, Canned::json(200, bug)));
            let argv =
                [command, "edit", number, "--add-label", "bug", "--add-blocks", "7", "-R", "o/r"];
            let e = t::run_said(&argv, fake.clone(), t::checkout).0.expect_err("not read back");
            let ErrorKind::PartlyDone { done, failed, retry, .. } = e.kind() else {
                panic!("{e:?}")
            };
            assert_eq!(done.len(), 1, "the dependency too: {e:?}");
            assert_eq!(failed[0].0, format!("read #{number} back"));
            assert!(
                retry[0].to_string().contains(&format!("{command} view {number}")),
                "{retry:?}"
            );
            assert_eq!(writes(&fake).len(), 2);
        }
    }

    /// Bug this prevents: an account that may write told that it "cannot write", or "Updated", when
    /// somebody else moved the issue to a third milestone at the same moment.
    #[test]
    fn a_milestone_somebody_else_changed_is_named() {
        for (command, number) in [("pr", "6"), ("issue", "5")] {
            let own = if command == "pr" { PULL.to_owned() } else { at("5") };
            let within = |id: i64, title: &str| {
                json!({"id": 60, "number": number.parse::<i64>().unwrap(), "title": "N",
                    "state": "open", "milestone": {"id": id, "title": title}})
                .to_string()
            };
            let stones =
                r#"[{"id":4,"title":"1.0"},{"id":5,"title":"2.0"},{"id":6,"title":"3.0"}]"#;
            let run = |(id, title): (i64, &str), more: &[&str]| {
                let fake = t::on(t::transport(), "GET", &own, Canned::json(200, within(4, "1.0")));
                let fake = t::on(fake, "PATCH", &own, Canned::json(201, within(id, title)));
                let path = "/api/v1/repos/o/r/milestones";
                let fake = t::on(fake, "GET", path, t::one_page(stones));
                let argv = [command, "edit", number, "-m", "2.0", "-R", "o/r"];
                let argv: Vec<&str> = argv.iter().chain(more).copied().collect();
                t::run_said(&argv, Arc::new(with(fake, true)), t::checkout).0
            };
            run((5, "2.0"), &[]).expect("as asked");
            let e = run((6, "3.0"), &[]).expect_err("elsewhere").to_string();
            assert!(e.contains(&format!(r#"#{number} is now in milestone "3.0""#)), "{e}");
            assert!(!e.contains("cannot write"), "{e}");
            let e = run((4, "1.0"), &[]).expect_err("not changed").to_string();
            assert!(e.contains("cannot write"), "{e}");

            let e = run((6, "3.0"), &["--title", "N"]).expect_err("one part");
            let ErrorKind::PartlyDone { failed, retry, .. } = e.kind() else { panic!("{e:?}") };
            assert_eq!((failed.len(), &*failed[0].0), (1, "change the milestone"));
            assert!(retry[0].to_string().ends_with("--milestone 2.0"), "{retry:?}");
        }
    }

    /// A set changed by somebody else as well is not one that was left out.
    #[test]
    fn a_set_that_changed_at_all_was_not_left_out() {
        let labels = |ids: &[i64]| Got {
            labels: ids.iter().map(|id| LabelId::new(*id)).collect(),
            ..Got::default()
        };
        let asked = |ids: &[i64]| Asked { labels: Some(labels(ids).labels), ..Asked::default() };
        assert_eq!(asked(&[1, 2]).left_out(Some(&labels(&[1])), &labels(&[2, 1, 3])), None);
        assert_eq!(asked(&[1]).left_out(Some(&labels(&[1])), &labels(&[1])), None);
        let gone = asked(&[]).left_out(Some(&labels(&[1])), &labels(&[1]));
        assert_eq!(gone, Some(LeftOut(Vec::from([Part::Labels]))));
    }
}
