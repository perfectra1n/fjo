//! Turning a name somebody typed into the thing it names.
//!
//! A porcelain flag takes a label's name, a milestone's title, a team's name or a job's name,
//! because those are what a human has; the API wants an id. Every such lookup goes through
//! [`pick`], which applies the caller's [`Matching`] rule and refuses to guess: when there is
//! not exactly one hit it returns a [`Miss`], and the caller turns that into its error.
//!
//! The lookups themselves live here too, one per kind of thing, so that `fjo issue`, `fjo pr`
//! and `fjo label` cannot drift apart on what `-l bug` means.

use std::fmt;

use forgejo_client::Api;
use forgejo_core::context::git::Rev;
use forgejo_core::context::{GitCtx, RepoContext};
use forgejo_core::dry_run::shell_word;
use forgejo_core::error::render::Command;
use forgejo_core::error::{Error, ErrorKind, Resource, Result};
use forgejo_core::http::redact;
use forgejo_core::types::ids::{LabelId, MilestoneId};
/// Whether two names are one name, ignoring case: the one case rule every name comparison in
/// `fjo` uses, [`pick`]'s [`Matching::IgnoreCase`] and `SetEdit`'s
/// [`Compare::IgnoreCase`](super::set_edit::Compare::IgnoreCase) included. Unicode aware, so
/// `Ärger` is `ärger`.
pub use forgejo_core::types::same_name_ci;
use forgejo_core::types::{AbbrevSha, CommitSha, RepoSlug};
use forgejo_model::{Label, Milestone, PrBranchInfo, PullRequest, StateType, Team};
use futures::{StreamExt, TryStreamExt};

use super::set_edit::SetEdit;
use super::steps::Steps;
use super::{not_found, not_made, usage};
use crate::args::{RevArg, StateFilter};

/// How a typed name is matched against what exists. Each caller states its rule; nothing is
/// guessed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Matching {
    /// Byte-for-byte: `Done` and `done` are different columns of a project board.
    Exact,
    /// Ignoring case, for display names people retype (`Bug` for `bug`). When several items
    /// match, the one that matches exactly as typed wins; with no such single item the name is
    /// ambiguous.
    IgnoreCase,
    /// [`Matching::IgnoreCase`] first; when that finds nothing, the items whose name contains
    /// the typed text, ignoring case. A job called `build` is reached by `build` even though
    /// `build (linux)` also contains it, and `linux` reaches `build (linux)` alone.
    IgnoreCaseThenUniqueSubstring,
}

/// Why [`pick`] found no single item.
#[derive(Debug)]
pub enum Miss<'a, T> {
    /// Nothing matched. `known` is every item's name, in the order the items came.
    None {
        /// The names there are, for the "it has: …" half of the message.
        known: Vec<&'a str>,
    },
    /// Several matched, and nothing tells them apart.
    Ambiguous {
        /// The items that matched, in the order they came.
        hits: Vec<&'a T>,
    },
}

/// The item of `items` whose name (`key`) is `name` under `rule`.
pub fn pick<'a, T>(
    items: &'a [T],
    name: &str,
    key: impl Fn(&T) -> &str,
    rule: Matching,
) -> std::result::Result<&'a T, Miss<'a, T>> {
    let hits: Vec<&T> = match rule {
        Matching::Exact => items.iter().filter(|item| key(item) == name).collect(),
        Matching::IgnoreCase => ignoring_case(items, name, &key),
        Matching::IgnoreCaseThenUniqueSubstring => {
            let whole = ignoring_case(items, name, &key);
            if whole.is_empty() {
                let want = name.to_lowercase();
                items.iter().filter(|item| key(item).to_lowercase().contains(&want)).collect()
            } else {
                whole
            }
        }
    };
    match hits.as_slice() {
        [one] => Ok(one),
        [] => Err(Miss::None { known: items.iter().map(key).collect() }),
        _ => Err(Miss::Ambiguous { hits }),
    }
}

/// The items whose name is `name` under [`same_name_ci`], narrowed to the one typed exactly when
/// that tells several apart.
fn ignoring_case<'a, T>(items: &'a [T], name: &str, key: &impl Fn(&T) -> &str) -> Vec<&'a T> {
    let hits: Vec<&T> = items.iter().filter(|item| same_name_ci(key(item), name)).collect();
    if hits.len() > 1 {
        let exact: Vec<&T> = hits.iter().copied().filter(|item| key(item) == name).collect();
        if exact.len() == 1 {
            return exact;
        }
    }
    hits
}

/// What a lookup was for, in the words its refusals use.
#[derive(Debug, Clone, Copy)]
pub struct Noun {
    /// One of them: `label`.
    pub one: &'static str,
    /// Several: `labels`.
    pub many: &'static str,
    /// How one is called: `named`, `titled`.
    pub called: &'static str,
    /// What it is called by, plural: `names`, `titles`.
    pub keys: &'static str,
    /// The API field that holds what it is called by: `name`, `title`.
    pub field: &'static str,
}

/// A repository's or organization's label, called by its name.
pub const LABEL: Noun =
    Noun { one: "label", many: "labels", called: "named", keys: "names", field: "name" };

/// A repository's milestone, called by its title.
pub const MILESTONE: Noun =
    Noun { one: "milestone", many: "milestones", called: "titled", keys: "titles", field: "title" };

impl<T> Miss<'_, T> {
    /// The convention's refusal (`docs/porcelain-conventions.md`): a `Usage` error naming
    /// `place` and, when nothing matched, every name there is, sorted. The way out of several of
    /// one name is [`by_id`]'s.
    pub fn into_error(
        self,
        noun: Noun,
        name: &str,
        place: &dyn fmt::Display,
        collection: &str,
        id_of: impl Fn(&T) -> String,
    ) -> Error {
        self.refusal(noun, name, place, id_of, |id| by_id(noun, collection, id))
    }

    /// [`Miss::into_error`] for things that commands of their own reach by an id: `apart` says
    /// which, given the id of the first.
    ///
    /// `Usage` rather than `ResourceNotFound` because nothing was sent: this is a name the user
    /// typed that does not exist, discovered locally, and the list of what does exist is the
    /// useful part. `id_of` names each of several hits, so the user can tell them apart.
    pub fn refusal(
        self,
        noun: Noun,
        name: &str,
        place: &dyn fmt::Display,
        id_of: impl Fn(&T) -> String,
        apart: impl Fn(&str) -> String,
    ) -> Error {
        let name = redact::name(name);
        match self {
            // Only a lookup by the exact name leaves one behind.
            Miss::None { mut known } => {
                known.sort_unstable();
                let near = did_you_mean(&name, &known);
                usage(format!(
                    "{place} has no {} {} {name:?}{near}; it has: {}",
                    noun.one,
                    noun.called,
                    if known.is_empty() { "none".to_owned() } else { known.join(", ") }
                ))
            }
            Miss::Ambiguous { hits } => {
                let ids: Vec<String> = hits.iter().map(|hit| id_of(hit)).collect();
                usage(format!(
                    "{place} has {} {} {} {name:?} (ids {}); Forgejo does not require {} to be \
                     unique, and fjo will not guess which you meant. {}",
                    hits.len(),
                    noun.many,
                    noun.called,
                    ids.join(", "),
                    noun.keys,
                    apart(ids.first().map_or("", String::as_str)),
                ))
            }
        }
    }
}

/// The names of `known` that differ from `name` only in case, quoted.
pub fn near(name: &str, known: &[&str]) -> Option<String> {
    let mut near: Vec<String> = known
        .iter()
        .filter(|k| **k != name && same_name_ci(k, name))
        .map(|k| format!("{k:?}"))
        .collect();
    near.sort_unstable();
    near.dedup();
    (!near.is_empty()).then(|| near.join(" or "))
}

/// What a lookup by the exact `name` that found nothing adds to its refusal: the names of `known`
/// that differ only in case, or nothing.
pub fn did_you_mean(name: &str, known: &[&str]) -> String {
    near(name, known).map_or_else(String::new, |near| {
        format!(" (did you mean {near}? Upper and lower case differ here)")
    })
}

/// The way out of two items sharing a name: rename or delete one by its id, at `collection`,
/// spelled out for `id`, the first of them, so each command pastes as it is.
///
/// Not `label edit` or `milestone delete`, which look the item up by the same name and are
/// refused the same way. The commands go to the instance this command runs against.
pub fn by_id(noun: Noun, collection: &str, id: &str) -> String {
    let api = |words: String| super::command(&words);
    let item = shell_word(&format!("{collection}/{id}"));
    let field = noun.field;
    let new = shell_word(&format!("NEW {}", field.to_uppercase()));
    format!(
        "Rename or delete one by its id, as in: `{}` or `{}`",
        api(format!("api -X PATCH {item} -f {field}={new}")),
        api(format!("api -X DELETE {item}")),
    )
}

// ----------------------------------------------------------------------------------- labels

/// Whether a label lives on a repository or on an organization.
///
/// Forgejo has both, and they are different objects with different ids on different routes —
/// a fact `gh` has no equivalent for, and the reason `--org` exists on every `label`
/// subcommand.
#[derive(Debug, Clone)]
pub enum LabelScope {
    /// A repository's own labels.
    Repo(RepoSlug),
    /// An organization's labels, which its repositories share.
    Org(String),
}

impl LabelScope {
    /// The API route of the scope's labels: `repos/o/r/labels` or `orgs/o/labels`.
    pub fn collection(&self) -> String {
        match self {
            Self::Repo(slug) => format!("repos/{slug}/labels"),
            Self::Org(org) => format!("orgs/{org}/labels"),
        }
    }

    /// Who owns the labels: the repository's owner, or the organization.
    pub fn owner(&self) -> &str {
        match self {
            Self::Repo(slug) => &slug.owner,
            Self::Org(org) => org,
        }
    }
}

impl fmt::Display for LabelScope {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Repo(slug) => write!(f, "{slug}"),
            Self::Org(org) => write!(f, "organization {org}"),
        }
    }
}

/// Every label in a scope, following pagination to the end.
pub async fn labels(api: &Api, scope: &LabelScope) -> Result<Vec<Label>> {
    match scope {
        LabelScope::Repo(slug) => {
            let q = forgejo_client::query::IssueListLabelsQuery::default();
            api.issue().list_labels(&slug.owner, &slug.name, &q).try_collect().await
        }
        LabelScope::Org(org) => {
            let q = forgejo_client::query::OrgListLabelsQuery::default();
            api.org().list_labels(org, &q).try_collect().await
        }
    }
}

/// The label of `scope` called `name`, ignoring case: label names are display strings, and
/// `Bug` vs `bug` is not a distinction worth a refusal.
pub async fn label(api: &Api, scope: &LabelScope, name: &str) -> Result<Label> {
    let all = labels(api, scope).await?;
    pick(&all, name, label_name, Matching::IgnoreCase).cloned().map_err(|miss| {
        miss.into_error(LABEL, name, scope, &scope.collection(), |l| l.id.to_string())
    })
}

/// Resolve label **names** to the ids `CreateIssueOption.labels` and
/// `CreatePullRequestOption.labels` want.
///
/// The create endpoint takes ids only, so a porcelain `-l bug` has to look them up; without
/// this, `fjo issue create -l bug` would be `fjo issue create -l 4`, which nobody can type
/// from memory. The repository's labels are searched first, then the owning organization's,
/// because that is the order Forgejo's own UI offers them in; a repository label shadows an
/// organization label of the same name.
///
/// `fjo pr` uses this too: Forgejo models a pull request *as* an issue — same index space, same
/// labels, same `/issues/{index}` route. A copy that searched only the repository's own labels
/// once made `fjo pr create -l <an org label>` fail for a label the server would have accepted.
pub async fn label_ids(api: &Api, slug: &RepoSlug, names: &[String]) -> Result<Vec<LabelId>> {
    if names.is_empty() {
        return Ok(Vec::new());
    }
    let (repo, org, unread) = usable_labels(api, slug, names, Matching::IgnoreCase).await?;
    ids_among(&repo, &org, slug, names).map_err(|e| or_unread(e, unread))
}

/// [`label_ids`] for what a new issue or pull request is to carry: refuses two labels that
/// exclude each other, of which Forgejo would keep the last and say nothing.
pub async fn labels_to_set(api: &Api, slug: &RepoSlug, names: &[String]) -> Result<Vec<LabelId>> {
    Ok(labels_with_offered(api, slug, names, &[]).await?.ids)
}

/// The labels of a new issue, some of which come from its template.
#[derive(Debug, Default)]
pub struct Labels {
    pub ids: Vec<LabelId>,
    /// Those offered that there are none of.
    pub missing: Vec<String>,
    /// Those offered that another one excludes.
    pub excluded: Vec<String>,
}

/// [`labels_to_set`], where those of `names` that are in `offered` too were not typed, and come from
/// a template. None of these is an error: of several with one name the first is taken, as the page
/// does, and one that is not there or that excludes another is left out. Of two that exclude each
/// other a typed one stays, else the last, as with labels set one after the other.
pub async fn labels_with_offered(
    api: &Api,
    slug: &RepoSlug,
    names: &[String],
    offered: &[String],
) -> Result<Labels> {
    if names.is_empty() {
        return Ok(Labels::default());
    }
    let (repo, org, unread) = usable_labels(api, slug, names, Matching::IgnoreCase).await?;
    let (offered, typed): (Vec<String>, Vec<String>) =
        names.iter().cloned().partition(|name| offered.contains(name));
    let typed = among(&repo, &org, slug, &typed).map_err(|e| or_unread(e, unread))?;
    refuse_exclusive(&typed)?;
    let mut labels = Labels::default();
    let mut chosen: Vec<&Label> = Vec::new();
    for name in offered.into_iter().rev() {
        let Some(label) = repo.iter().chain(&org).find(|l| same_name_ci(&l.name, &name)) else {
            labels.missing.push(name);
            continue;
        };
        if typed.iter().chain(&chosen).any(|other| excludes(other, label)) {
            labels.excluded.push(name);
        } else {
            chosen.push(label);
        }
    }
    labels.missing.reverse();
    labels.excluded.reverse();
    labels.ids = typed.into_iter().chain(chosen.into_iter().rev()).map(|l| l.id).collect();
    Ok(labels)
}

/// Whether an issue carries only one of the two.
fn excludes(a: &Label, b: &Label) -> bool {
    a.id != b.id && exclusive_scope(a).is_some_and(|scope| exclusive_scope(b) == Some(scope))
}

/// Refuse `labels`, which one command adds, when two are of one exclusive scope: an issue carries
/// one of them at most.
fn refuse_exclusive(labels: &[&Label]) -> Result<()> {
    for (i, label) in labels.iter().enumerate() {
        let Some(scope) = exclusive_scope(label) else { continue };
        let other = labels[..i].iter().find(|other| excludes(other, label));
        if let Some(other) = other {
            return Err(usage(format!(
                "labels {:?} and {:?} exclude each other: Forgejo keeps one label of {scope:?} on \
                 an issue or pull request. Name one of them",
                other.name, label.name
            )));
        }
    }
    Ok(())
}

/// The scope that `label` is the only one of on an issue: `prio` for an exclusive `prio/high`
/// (`ExclusiveScope` in `models/issues/label.go`).
fn exclusive_scope(label: &Label) -> Option<&str> {
    let (scope, name) = label.name.rsplit_once('/').filter(|_| label.exclusive)?;
    (!scope.is_empty() && !name.is_empty()).then_some(scope)
}

/// The ids of the labels `names` name among `repo` and `org`, the labels [`usable_labels`] read:
/// the repository's first, then the organization's.
fn ids_among(
    repo: &[Label],
    org: &[Label],
    slug: &RepoSlug,
    names: &[String],
) -> Result<Vec<LabelId>> {
    Ok(among(repo, org, slug, names)?.into_iter().map(|l| l.id).collect())
}

/// [`ids_among`], the labels themselves.
fn among<'a>(
    repo: &'a [Label],
    org: &'a [Label],
    slug: &RepoSlug,
    names: &[String],
) -> Result<Vec<&'a Label>> {
    let in_repo = LabelScope::Repo(slug.clone());
    let in_org = LabelScope::Org(slug.owner.clone());
    names
        .iter()
        .map(|name| {
            // The scope the miss is in, for the route a refusal of two same-named labels names.
            let hit = match pick(repo, name, label_name, Matching::IgnoreCase) {
                Err(Miss::None { .. }) => {
                    pick(org, name, label_name, Matching::IgnoreCase).map_err(|miss| match miss {
                        // Name both scopes' labels: either would have done.
                        Miss::None { .. } => (no_label(repo, org), &in_repo),
                        ambiguous @ Miss::Ambiguous { .. } => (ambiguous, &in_org),
                    })
                }
                found => found.map_err(|miss| (miss, &in_repo)),
            };
            hit.map_err(|(miss, scope)| {
                miss.into_error(LABEL, name, slug, &scope.collection(), |l| l.id.to_string())
            })
        })
        .collect()
}

/// The labels `slug`'s issues can carry, as far as `names` need: the repository's, and its
/// organization's only when one of `names`, compared by `rule`, is not among the repository's.
///
/// Only pay for the organization's labels if a name is still unaccounted for. On a user-owned
/// repository the `/orgs/{owner}` call is a guaranteed 404, which means "no organization
/// labels"; any other failure (a 401, a 500, a dropped connection) is reported, rather than
/// passed off as a label that does not exist. A token that may not read them is neither: the name
/// is still most likely a typo, so the third answer says, for [`or_unread`] to add to the refusal,
/// that they were left out.
pub(super) async fn usable_labels(
    api: &Api,
    slug: &RepoSlug,
    names: &[String],
    rule: Matching,
) -> Result<(Vec<Label>, Vec<Label>, Option<String>)> {
    let repo = labels(api, &LabelScope::Repo(slug.clone())).await?;
    let missing =
        |name: &String| matches!(pick(&repo, name, label_name, rule), Err(Miss::None { .. }));
    if !names.iter().any(missing) {
        return Ok((repo, Vec::new(), None));
    }
    let (org, unread) = org_labels(api, &slug.owner).await?;
    Ok((repo, org, unread))
}

/// The labels of the organization `owner`: none for a user, whose `/orgs/{owner}` is a 404. With
/// a login that may not read them, none and why, which is no reason to stop.
pub(super) async fn org_labels(api: &Api, owner: &str) -> Result<(Vec<Label>, Option<String>)> {
    match labels(api, &LabelScope::Org(owner.to_owned())).await {
        Ok(org) => Ok((org, None)),
        Err(e) if e.is_not_found() => Ok((Vec::new(), None)),
        Err(e) => match e.kind() {
            ErrorKind::InsufficientScope { needed, .. } => {
                let needs = match needed.as_slice() {
                    [] => "a scope it lacks".to_owned(),
                    all => all.join(", "),
                };
                let unread = format!(
                    "{owner}'s organization labels were not looked at: reading them takes a token \
                     with {needs}"
                );
                Ok((Vec::new(), Some(unread)))
            }
            ErrorKind::Forbidden { .. } => {
                let unread =
                    format!("{owner}'s organization labels may not be read with this login");
                Ok((Vec::new(), Some(unread)))
            }
            _ => Err(e),
        },
    }
}

/// Whether nothing `slug`'s issues can carry is called `name`: neither a label of the repository
/// nor one of its organization, whose labels must have been readable to say so.
pub async fn no_label_is_named(api: &Api, slug: &RepoSlug, name: &str) -> Result<bool> {
    let (repo, org, unread) =
        usable_labels(api, slug, &[name.to_owned()], Matching::IgnoreCase).await?;
    Ok(unread.is_none() && !repo.iter().chain(&org).any(|l| same_name_ci(&l.name, name)))
}

/// A refused label name, with why a label of that name may have been missed.
fn or_unread(e: Error, unread: Option<String>) -> Error {
    match unread {
        Some(unread) => e.with_hint(unread),
        None => e,
    }
}

/// The miss for a label name neither scope has, naming every label of both.
fn no_label<'a>(repo: &'a [Label], org: &'a [Label]) -> Miss<'a, Label> {
    Miss::None { known: repo.iter().chain(org).map(label_name).collect() }
}

fn label_name(label: &Label) -> &str {
    &label.name
}

/// An `--add-label`/`--remove-label` edit, worked out against the labels an issue or pull request
/// carries now.
#[derive(Debug, Clone, Default)]
pub struct LabelChange {
    /// The `--add-label` labels it does not carry yet, resolved as [`label_ids`] resolves them.
    pub add: Vec<Label>,
    /// The labels it carries whose name a `--remove-label` names.
    pub remove: Vec<LabelId>,
}

/// The label edit `labels` makes to an issue or pull request carrying `current`, in `slug`, and
/// the notes to print about it.
///
/// Only the names being added are looked up. A label already attached is kept by its id, as it
/// is: looking its name up again would read an organization label as the repository label of the
/// same name (swapping one for the other), and would refuse a name two attached labels share. A
/// removal matches the attached labels by name, ignoring case, so it takes off every attached
/// label called that. A removal that matches no attached label is looked up as an added name is:
/// a label there is but not attached removes nothing, with a note; a name no label has is
/// refused, as a typo would otherwise be ignored in silence. Everything is settled before the
/// caller writes. `fjo issue edit` and `fjo pr edit` both go through here.
///
/// The notes are handed back rather than printed, for the caller to print once its last write
/// has gone through, so a failed edit never notes a change it did not make. The labels there are
/// are read at most once (the repository's, then the organization's only when a name needs
/// them), however many names are removed and added.
pub async fn plan_label_change(
    api: &Api,
    slug: &RepoSlug,
    current: &[Label],
    labels: SetEdit<'_>,
) -> Result<(LabelChange, Vec<String>)> {
    let attached = |name: &String| current.iter().any(|l| same_name_ci(name, &l.name));
    let remove: Vec<LabelId> = current
        .iter()
        .filter(|l| labels.remove.iter().any(|n| same_name_ci(n, &l.name)))
        .map(|l| l.id)
        .collect();
    let unattached: Vec<String> = labels.remove.iter().filter(|n| !attached(n)).cloned().collect();
    let missing: Vec<String> = labels.add.iter().filter(|n| !attached(n)).cloned().collect();
    let kept = |id: &LabelId| current.iter().any(|l| l.id == *id) && !remove.contains(id);
    let looked_up: Vec<String> = unattached.iter().chain(&missing).cloned().collect();
    let named = labels.add.iter().filter_map(|n| current.iter().find(|l| same_name_ci(n, &l.name)));
    let mut asked: Vec<&Label> = named.collect();
    if looked_up.is_empty() {
        refuse_exclusive(&asked)?;
        return Ok((LabelChange { add: Vec::new(), remove }, Vec::new()));
    }
    let (repo, org, unread) = usable_labels(api, slug, &looked_up, Matching::IgnoreCase).await?;

    // A `--remove-label` that matches no attached label: a note for each label there is, and a
    // refusal for a name no label has.
    let exists = |name: &String| repo.iter().chain(&org).any(|l| same_name_ci(name, &l.name));
    if let Some(name) = unattached.iter().find(|n| !exists(n)) {
        let labels = LabelScope::Repo(slug.clone()).collection();
        let e = no_label(&repo, &org).into_error(LABEL, name, slug, &labels, |l| l.id.to_string());
        return Err(or_unread(e, unread));
    }
    let mut add: Vec<Label> = Vec::new();
    for label in among(&repo, &org, slug, &missing).map_err(|e| or_unread(e, unread))? {
        asked.push(label);
        if !kept(&label.id) && !add.iter().any(|l| l.id == label.id) {
            add.push(label.clone());
        }
    }
    refuse_exclusive(&asked)?;
    let notes = unattached
        .iter()
        .map(|name| format!("label {name:?} is not attached; nothing to remove"))
        .collect();
    Ok((LabelChange { add, remove }, notes))
}

// ------------------------------------------------------------------------------- milestones

/// Whether a `-m/--milestone` that is a number is taken as the milestone's id.
///
/// Only `fjo pr` does, as it always has: somebody who already has the id should not be forced
/// to look up a title for it. Everywhere else a milestone is named by title, so that `-m 2024`
/// means the milestone titled `2024`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum IdFallback {
    /// A number is the id, unchecked; anything else is a title.
    Accept,
    /// Always a title.
    Refuse,
}

/// Every milestone of `slug`, open and closed: closing a milestone must not stop
/// `fjo issue list -m 1.0` from working.
pub async fn milestones(api: &Api, slug: &RepoSlug) -> Result<Vec<Milestone>> {
    let q = forgejo_client::query::IssueGetMilestonesListQuery::default()
        .with_state(StateFilter::All.as_query());
    api.issue().get_milestones_list(&slug.owner, &slug.name, &q).try_collect().await
}

/// The milestone of `slug` titled `title`, ignoring case.
///
/// **Two milestones may share a title.** Forgejo does not enforce uniqueness — creating `1.0`
/// twice succeeds and yields two ids — so an ambiguous title is refused rather than resolved to
/// whichever one the server listed first. Silently picking one is the same class of bug as
/// confusing an `IssueIndex` with an `IssueId`: it succeeds, and it operates on the wrong
/// object.
pub async fn milestone(api: &Api, slug: &RepoSlug, title: &str) -> Result<Milestone> {
    let all = milestones(api, slug).await?;
    milestone_among(&all, slug, title, Matching::IgnoreCase).cloned()
}

/// [`milestone`] among `all` of `slug`'s, for a command that asks more of them. One that deletes
/// or changes it takes the exact title: done again once the milestone is gone, it would otherwise
/// be done to one whose title differs only in case.
pub fn milestone_among<'a>(
    all: &'a [Milestone],
    slug: &RepoSlug,
    title: &str,
    rule: Matching,
) -> Result<&'a Milestone> {
    pick(all, title, milestone_title, rule).map_err(|miss| {
        miss.into_error(MILESTONE, title, slug, &milestones_route(slug), |m| m.id.to_string())
    })
}

/// The id a `-m/--milestone` names: [`milestone`]'s, or under [`IdFallback::Accept`] the
/// number itself. An ambiguous title is refused either way.
pub async fn milestone_id(
    api: &Api,
    slug: &RepoSlug,
    title: &str,
    ids: IdFallback,
) -> Result<MilestoneId> {
    match ids {
        IdFallback::Refuse => Ok(milestone(api, slug, title).await?.id),
        IdFallback::Accept => {
            if let Ok(id) = title.parse::<i64>() {
                return Ok(MilestoneId::new(id));
            }
            let all = milestones(api, slug).await?;
            pick(&all, title, milestone_title, Matching::IgnoreCase).map(|m| m.id).map_err(|miss| {
                match miss {
                    Miss::None { known } => usage(format!(
                        "{slug} has no milestone called {title:?}.\nit has: {}",
                        if known.is_empty() { "none at all".to_owned() } else { known.join(", ") }
                    )),
                    // Naming the ids is the way out here: `-m` with one of them picks it.
                    Miss::Ambiguous { hits } => {
                        let ids: Vec<String> = hits.iter().map(|m| m.id.to_string()).collect();
                        let first = ids.first().map_or("", String::as_str);
                        usage(format!(
                            "{slug} has {} milestones titled {title:?} (ids {}); Forgejo does \
                             not require titles to be unique, and fjo will not guess which you \
                             meant. Pass one of the ids with -m, as in `-m {first}`. {}",
                            hits.len(),
                            ids.join(", "),
                            by_id(MILESTONE, &milestones_route(slug), first),
                        ))
                    }
                }
            })
        }
    }
}

/// The API route of `slug`'s milestones.
fn milestones_route(slug: &RepoSlug) -> String {
    format!("repos/{slug}/milestones")
}

fn milestone_title(milestone: &Milestone) -> &str {
    &milestone.title
}

// ------------------------------------------------------------------------------------ teams

/// How many teams to walk when resolving a name. An organization with more than this many teams
/// exists, but a name that is not in the first thousand is better reported as "not found" than
/// paged for forever.
const TEAM_SCAN: usize = 1000;

/// An organization's teams, the first [`TEAM_SCAN`] of them.
pub async fn teams(api: &Api, org: &str) -> Result<Vec<Team>> {
    let q = forgejo_client::query::OrgListTeamsQuery::default();
    api.org().list_teams(org, &q).take(TEAM_SCAN).try_collect().await
}

/// What an account name is, as `GET /orgs/{owner}` tells it.
#[derive(Debug)]
pub enum OwnerKind {
    /// An organization, by its name as the server spells it.
    Org(String),
    /// Not an organization: a user, or nothing at all (the 404 is the answer, not an error).
    User,
    /// The server would not say: a token that may not read organizations (403, or a missing
    /// scope). The error is kept for a caller that cannot go on without knowing; one that can
    /// treats the name as a user's, whose route such a token can read, and a real organization
    /// then fails there with its own not-found.
    Unknown(Error),
}

/// Whether `owner` names an organization: one `GET /orgs/{owner}`.
pub async fn owner_kind(api: &Api, owner: &str) -> Result<OwnerKind> {
    match api.org().get(owner).await {
        Ok(org) => Ok(OwnerKind::Org(org.name)),
        Err(e) if e.is_not_found() => Ok(OwnerKind::User),
        Err(e)
            if matches!(
                e.kind(),
                ErrorKind::Forbidden { .. } | ErrorKind::InsufficientScope { .. }
            ) =>
        {
            Ok(OwnerKind::Unknown(e))
        }
        Err(e) => Err(e),
    }
}

/// The team of `org` called `name`, ignoring case: Forgejo's own team names are display-cased
/// (`Owners`) while people type `owners`. Of two teams differing only in case, the one typed
/// exactly wins.
///
/// Every team write route takes a numeric id, which is why this exists.
pub async fn team(api: &Api, org: &str, name: &str) -> Result<Team> {
    let all = teams(api, org).await?;
    pick(&all, name, |t| t.name.as_str(), Matching::IgnoreCase).cloned().map_err(
        |miss| match miss {
            // `ResourceNotFound` rather than a `Usage` string: it exits 5, and its renderer
            // suggests `fjo team list <org>` for the organization it carries.
            Miss::None { .. } => Error::new(ErrorKind::ResourceNotFound {
                kind: Resource::Team,
                id: name.to_owned(),
                // Not `slug`, which is a repository: filling it with an organization's name
                // printed `repository: acme  (found)`.
                slug: None,
                org: Some(org.to_owned()),
                // Discovered locally: there was no server reply to quote.
                server_message: None,
            }),
            Miss::Ambiguous { hits } => usage(format!(
                "organization {org} has {} teams named {name:?} ({}); type the name with its exact \
             case — fjo will not guess which you meant",
                hits.len(),
                hits.iter()
                    .map(|t| format!("{} (id {})", t.name, t.id))
                    .collect::<Vec<_>>()
                    .join(", ")
            )),
        },
    )
}

// --------------------------------------------------------------------------------- branches

/// The repository's default branch, as the server has it. One request.
pub async fn default_branch(api: &Api, slug: &RepoSlug) -> Result<String> {
    Ok(api.repo().get(&slug.owner, &slug.name).await?.default_branch)
}

/// The branch checked out in `git`.
///
/// There is none on a detached HEAD, or outside a git checkout, and then the error says what to
/// pass instead: `instead` completes "pass …" (`-H/--head`, `-b <branch>`).
pub fn current_branch(git: &dyn GitCtx, instead: &str) -> Result<String> {
    git.current_branch()?.ok_or_else(|| {
        usage(format!(
            "no branch is checked out (HEAD is detached, or this is not a git checkout); pass \
             {instead}"
        ))
    })
}

/// The branch checked out in `git`, for a command about `repo`: refused when this is not a
/// checkout of `repo`, whose branch of the same name is another one. `instead` is as for
/// [`current_branch`].
pub fn current_branch_of(git: &dyn GitCtx, repo: &RepoContext, instead: &str) -> Result<String> {
    let branch = current_branch(git, instead)?;
    in_checkout_of(git, repo, instead)?;
    Ok(branch)
}

/// Refuses to go by what is checked out in `git` when it is not `repo`.
pub fn in_checkout_of(git: &dyn GitCtx, repo: &RepoContext, instead: &str) -> Result<()> {
    if crate::cmd::repo::is_checkout_of(git, repo)? {
        return Ok(());
    }
    Err(usage(format!(
        "this is not a checkout of {}, so what is checked out here does not say what to act on \
         there; pass {instead}",
        repo.slug
    )))
}

/// The branch checked out in `git` when it is a checkout of `repo`, else `repo`'s default branch.
///
/// Another repository's checkout says nothing about `repo`: under `-R other/repo` its branch
/// would be one `repo` may not have, or has with something else on it. The request is made only
/// when there is no checked-out branch, so a command run inside a checkout stays offline. Failing to ask git is the same as having no branch: the default is
/// still a good answer.
pub async fn current_or_default_branch(
    git: &dyn GitCtx,
    api: &Api,
    repo: &RepoContext,
) -> Result<String> {
    if crate::cmd::repo::is_checkout_of(git, repo).unwrap_or(false)
        && let Ok(Some(branch)) = git.current_branch()
    {
        return Ok(branch);
    }
    default_branch(api, &repo.slug).await
}

// ------------------------------------------------------------------------------------ commits

/// The full id of the commit `rev` names in `git`'s checkout, `None` when it names none there or
/// there is no checkout.
///
/// `<rev>^{commit}` rather than `rev` alone, because `git rev-parse --verify` succeeds for any
/// well-formed 40-hex string whether or not the object exists, and for a short one it would
/// happily resolve a tree or a blob. A `rev` git would read as an option is not asked about.
pub fn local_commit(git: &dyn GitCtx, rev: &str) -> Result<Option<CommitSha>> {
    let Ok(rev) = Rev::new(rev) else { return Ok(None) };
    if git.git_dir()?.is_none() {
        return Ok(None);
    }
    let out = git.try_run(&["rev-parse", "--verify", &format!("{rev}^{{commit}}")])?;
    Ok(out.stdout.parse().ok().filter(|_| out.ok))
}

/// The full id of the commit `rev` names in `slug`, by the server's own lookup: it takes a
/// commit, a branch or a tag, so a caller that means a commit checks what came back. Only the id
/// is wanted, so the parts of the answer that cost the server most are not asked for.
pub async fn server_commit(api: &Api, slug: &RepoSlug, rev: &str) -> Result<String> {
    let only_the_id = forgejo_client::query::RepoGetSingleCommitQuery {
        files: Some(false),
        stat: Some(false),
        verification: Some(false),
    };
    Ok(api.repo().get_single_commit(&slug.owner, &slug.name, rev, &only_the_id).await?.sha)
}

/// [`server_commit`] for a `rev` the user named, saying which commit is missing when there is none.
pub async fn named_commit(api: &Api, slug: &RepoSlug, rev: &str) -> Result<String> {
    server_commit(api, slug, rev).await.map_err(|e| {
        if e.answered_not_found() { not_found(Resource::Commit, rev, slug) } else { e }
    })
}

/// The commit `rev` names in `slug`: a branch, a tag or a commit id, full or short, whichever the
/// server finds, or `HEAD`, which is what is checked out in `git` when that is a checkout of the
/// repository. One nothing there has is `ResourceNotFound` naming it as typed, and `same` is what a
/// name that a branch and a tag have does.
pub async fn commit_of(
    git: &dyn GitCtx,
    api: &Api,
    ctx: &RepoContext,
    rev: &RevArg,
    same: SameName,
) -> Result<CommitSha> {
    let slug = &ctx.slug;
    if rev.is_head() {
        const INSTEAD: &str = "a branch, a tag or a commit SHA";
        in_checkout_of(git, ctx, INSTEAD)?;
        let head = local_head(git)
            .ok_or_else(|| usage(format!("HEAD does not resolve to a commit; pass {INSTEAD}")))?;
        pushed(api, slug, &head).await?;
        return Ok(head);
    }
    let missing = || not_found(ref_kind(rev), rev, slug);
    let id = match server_commit(api, slug, rev.as_str()).await {
        Ok(id) => id,
        Err(e) if e.answered_not_found() => return Err(missing()),
        Err(e) => return Err(e),
    };
    let sha = id.parse().map_err(|_| missing())?;
    same.settle(api, slug, rev, &sha).await?;
    Ok(sha)
}

/// What a name does that a branch and a tag both have, of which Forgejo goes by one without a word:
/// the tag's commit where it looks up a commit, the branch's where it compares.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SameName {
    /// Refused, by a command that writes: something would be made from the other one.
    Refuse,
    /// Said on stderr, by one that reads, with the commit used.
    Say,
}

impl SameName {
    /// Settle `rev`, which the server found the commit `used` for.
    pub async fn settle(
        self,
        api: &Api,
        slug: &RepoSlug,
        rev: &RevArg,
        used: &CommitSha,
    ) -> Result<()> {
        if self == Self::Refuse {
            not_a_literal_name(api, slug, rev, used).await?;
        }
        let two = match (self, of_one_name(api, slug, rev, Some(used)).await) {
            (_, Ok(two)) => two,
            (Self::Refuse, Err(e)) => return Err(e),
            // What was asked for has been found; only the note is missing.
            (Self::Say, Err(_)) => None,
        };
        let Some((branch, tag)) = two else { return Ok(()) };
        match self {
            Self::Refuse => Err(usage(format!(
                "{rev} is both a branch ({}) and a tag ({}) of {slug}; pass heads/{rev} or \
                 tags/{rev}",
                branch.short(),
                tag.short()
            ))),
            Self::Say => {
                say_which(slug, rev, if *used == tag { "tag" } else { "branch" }, used);
                Ok(())
            }
        }
    }
}

/// Refuse `heads/NAME` or `tags/NAME`, for which the server found `used`, when a branch or a tag is
/// really called that, prefix and all, and is at another commit: a script that goes through the
/// names there are would have something made from the wrong one without a word.
async fn not_a_literal_name(
    api: &Api,
    slug: &RepoSlug,
    rev: &RevArg,
    used: &CommitSha,
) -> Result<()> {
    let name = rev.as_str();
    if !["heads/", "tags/"].iter().any(|kind| name.starts_with(kind)) {
        return Ok(());
    }
    let there = |found: Result<CommitSha>| match found {
        Ok(sha) => Ok(Some(sha)),
        Err(e) if e.answered_not_found() => Ok(None),
        Err(e) => Err(e),
    };
    let branch = there(branch_tip(api, slug, name).await)?;
    let tag = there(tag_commit(api, slug, name).await)?;
    for (kind, dir, literal) in [("branch", "heads", branch), ("tag", "tags", tag)] {
        if let Some(literal) = literal.filter(|sha| sha != used) {
            return Err(usage(format!(
                "{rev} means refs/{rev} ({}), and there is a {kind} of {slug} with that whole name \
                 ({}); pass refs/{rev} or refs/{dir}/{rev}",
                used.short(),
                literal.short()
            )));
        }
    }
    Ok(())
}

/// Say on stderr that `rev` is both a branch and a tag, and that `used` is the commit of the
/// `kind` of them that was gone by.
pub fn say_which(slug: &RepoSlug, rev: &RevArg, kind: &str, used: &CommitSha) {
    let other = if kind == "tag" { "heads" } else { "tags" };
    super::warn(&format!(
        "note: {rev} is both a branch and a tag of {slug}; this goes by the {kind}, at {}. \
         {other}/{rev} is the other one",
        used.short()
    ));
}

/// The commits of the branch and of the tag called `rev`, when there are both and they differ.
///
/// Not asked for what already says which it is: `heads/…`, `tags/…`, `refs/…`, and the start of
/// `found`, the id of the commit it is known to be.
pub async fn of_one_name(
    api: &Api,
    slug: &RepoSlug,
    rev: &RevArg,
    found: Option<&CommitSha>,
) -> Result<Option<(CommitSha, CommitSha)>> {
    let name = rev.as_str();
    if ["heads/", "tags/", "refs/"].iter().any(|kind| name.starts_with(kind))
        || found.is_some_and(|sha| sha.as_str().starts_with(name))
    {
        return Ok(None);
    }
    // The tag first: most names are a branch's alone, and then one request has settled it.
    let tag = match tag_commit(api, slug, name).await {
        Ok(tag) => tag,
        Err(e) if e.answered_not_found() => return Ok(None),
        Err(e) => return Err(e),
    };
    let branch = match branch_tip(api, slug, name).await {
        Ok(tip) => tip,
        Err(e) if e.answered_not_found() => return Ok(None),
        Err(e) => return Err(e),
    };
    Ok((branch != tag).then_some((branch, tag)))
}

/// Whether the server has `sha`, which is checked out here, as an error when it does not: it may be
/// a commit nobody pushed, and Forgejo answers for the statuses of a commit it lacks with none at
/// all, which would make `commit status` exit 0 for work CI never saw.
pub async fn pushed(api: &Api, slug: &RepoSlug, sha: &CommitSha) -> Result<()> {
    match server_commit(api, slug, sha.as_str()).await {
        Ok(_) => Ok(()),
        Err(e) if e.answered_not_found() => Err(not_found(Resource::Commit, sha.short(), slug)
            .with_hint(format!(
                "HEAD is at {} here, which {slug} does not have; push it, or name another commit",
                sha.short()
            ))),
        Err(e) => Err(e),
    }
}

/// What a `rev` nothing has is said to be: a commit when it is written like the id of one, else a
/// ref, which is a branch or a tag.
pub fn ref_kind(rev: &RevArg) -> Resource {
    if AbbrevSha::looks_like(rev.as_str()) { Resource::Commit } else { Resource::Ref }
}

// ------------------------------------------------------------------ the commit you are on

/// Where "here" is in a checkout, before anything is asked of the server.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Here {
    /// On a branch. Its commit is the server's tip of that branch: see [`branch_tip`] and
    /// [`note_if_local_differs`].
    Branch(String),
    /// Detached, at this commit.
    Detached(CommitSha),
}

/// Where the checkout in `git` is: its branch, or the commit a detached HEAD is at.
///
/// Outside a checkout, and on a detached HEAD that names no commit, it is a usage error that says
/// what to pass instead: `instead` completes "pass …" (`a [TARGET]: a pull request (42), a branch,
/// or a commit SHA`). Whose checkout it is, is [`in_checkout_of`]'s question.
pub fn here(git: &dyn GitCtx, instead: &str) -> Result<Here> {
    if git.git_dir()?.is_none() {
        return Err(usage(format!(
            "not inside a git checkout, so there is no current branch; pass {instead}"
        )));
    }
    if let Some(branch) = git.current_branch()? {
        return Ok(Here::Branch(branch));
    }
    let head = local_head(git).ok_or_else(|| {
        usage(format!("HEAD is detached and does not resolve to a commit; pass {instead}"))
    })?;
    Ok(Here::Detached(head))
}

/// Refuse to call the `kind` `name`, just created at `asked`, done when the server's answer has it
/// at another commit, `got`. `look` shows it.
pub fn made_at(kind: &str, name: &str, asked: &CommitSha, got: &str, look: Command) -> Result<()> {
    if got.is_empty() || got == asked.as_str() {
        return Ok(());
    }
    let mut steps = Steps::default();
    steps.done(format!("the {kind} {name} was created"));
    let e = not_made(format!("Forgejo answered that it is at {got}")).look_with(look);
    Err(steps.failed(format!("have it at {asked}"), e, None))
}

/// The commit at the tip of `branch` on the server. A branch that does not exist is
/// `ResourceNotFound` naming it.
pub async fn branch_tip(api: &Api, slug: &RepoSlug, branch: &str) -> Result<CommitSha> {
    let missing = || not_found(Resource::Branch, branch, slug);
    let found = match api.repo().get_branch(&slug.owner, &slug.name, branch).await {
        Ok(b) => b,
        Err(e) if e.answered_not_found() => return Err(missing()),
        Err(e) => return Err(e),
    };
    found.commit.and_then(|c| c.id.parse::<CommitSha>().ok()).ok_or_else(missing)
}

/// The commit the tag `name` is of on the server; `ResourceNotFound` naming a tag that is not there.
async fn tag_commit(api: &Api, slug: &RepoSlug, name: &str) -> Result<CommitSha> {
    let missing = || not_found(Resource::Tag, name, slug);
    let found = match api.repo().get_tag(&slug.owner, &slug.name, name).await {
        Ok(tag) => tag,
        Err(e) if e.answered_not_found() => return Err(missing()),
        Err(e) => return Err(e),
    };
    found.commit.and_then(|c| c.sha.parse::<CommitSha>().ok()).ok_or_else(missing)
}

/// Say so on stderr when `local`, the checkout's `HEAD`, is not `server`, the server's tip of
/// `branch`.
///
/// What the server has is what CI ran on and what other people see; "CI is green" about a commit
/// that is not the one on screen is how unpushed work gets merged untested.
pub fn note_if_local_differs(local: Option<&CommitSha>, branch: &str, server: &CommitSha) {
    if let Some(local) = local.filter(|l| *l != server) {
        super::warn(&format!(
            "note: local HEAD {} is not what the server has for {branch} ({}); showing the \
             server's. Push to run CI on your commits.",
            local.short(),
            server.short()
        ));
    }
}

/// A short SHA as a full one: local `git` first (when given), the server second.
///
/// Pass `git` only when it is the repository's checkout. A local miss is not final — the commit
/// may simply not have been fetched — so it falls through to the server rather than failing.
///
/// Both answers must **start with what was typed**. `rev-parse` (and the server's commit lookup)
/// resolve ref names too, so a hex-looking branch `deadbeef` would otherwise come back as that
/// branch's tip — locally, possibly an unpushed one — labelled "commit deadbeef". A result that is
/// not a prefix match is not this commit, and is `ResourceNotFound` for it.
pub async fn expand_sha(
    git: Option<&dyn GitCtx>,
    api: &Api,
    slug: &RepoSlug,
    short: &AbbrevSha,
) -> Result<CommitSha> {
    let expands =
        |full: &str| full.parse::<CommitSha>().ok().filter(|full| short.is_prefix_of(full));
    if let Some(git) = git
        && let Some(found) = local_commit(git, short.as_str())?
        && let Some(full) = expands(found.as_str())
    {
        return Ok(full);
    }
    expands(&server_commit(api, slug, short.as_str()).await?)
        .ok_or_else(|| not_found(Resource::Commit, short, slug))
}

// --------------------------------------------------------------------- a branch's pull request

/// How [`prs_for_branch`] looks for a branch's pull requests.
#[derive(Debug, Clone, Copy)]
pub struct PrForBranch {
    /// The states that count.
    pub states: StateFilter,
    /// How many pull requests to look at, newest first. Forgejo filters the listing by head
    /// branch, but an instance too old to know the filter ignores it and lists them all, and
    /// walking thousands of them would take a minute.
    pub scan: usize,
}

/// What [`prs_for_branch`] found, and how much it looked at.
#[derive(Debug)]
pub struct BranchScan {
    /// The pull requests whose head is the branch: open before closed, and among equals the
    /// highest number first.
    ///
    /// A branch that has been reused — merged once, then reopened for a follow-up — has several
    /// pull requests, and acting on the merged one is a silent mistake. Newest-open-first is what a
    /// human means by "the pull request for this branch".
    pub prs: Vec<PullRequest>,
    /// Whether the scan stopped at [`PrForBranch::scan`] rather than at the end of the
    /// collection, so that an older pull request may have the branch as its head.
    pub capped: bool,
}

/// The pull requests whose head is `branch`, in `slug` or in a fork of it, and whether the scan
/// reached its cap: what a "no pull request has this branch" message needs, to claim only what was
/// checked.
///
/// A scan that took exactly [`PrForBranch::scan`] pull requests counts as capped even when the
/// repository has no more; finding out would cost another page.
pub async fn prs_for_branch(
    api: &Api,
    slug: &RepoSlug,
    branch: &str,
    how: PrForBranch,
) -> Result<BranchScan> {
    let q = forgejo_client::query::RepoListPullRequestsQuery::default()
        .with_state(how.states.as_query())
        .with_head(branch);
    let scanned: Vec<PullRequest> = api
        .repo()
        .list_pull_requests(&slug.owner, &slug.name, &q)
        .take(how.scan)
        .try_collect()
        .await?;
    let capped = scanned.len() >= how.scan;
    let prs = scanned.into_iter().filter(|pr| head_matches(pr, branch)).collect();
    Ok(BranchScan { prs: newest_open_first(prs), capped })
}

/// Open before closed; among equals, the highest number.
fn newest_open_first(mut prs: Vec<PullRequest>) -> Vec<PullRequest> {
    prs.sort_by_key(|pr| (pr.state != StateType::Open, std::cmp::Reverse(pr.number.get())));
    prs
}

/// Which of `prs`, the pull requests of `branch` as [`prs_for_branch`] lists them, is meant.
///
/// Only the open ones count while there are any. `local` is asked for the checkout's `HEAD`, and is
/// `None` when the branch was named rather than being the one checked out: a branch typed says
/// nothing about this checkout. The one at the local `HEAD` is meant, else the repository's own.
/// Several forks may have a branch of one name (`patch-1` is what the web editor calls each), and
/// then the name does not say which: refused, naming them, unless `same` finds them all to be one
/// answer to the question asked.
pub fn the_one_meant<'a>(
    slug: &RepoSlug,
    branch: &str,
    prs: &'a [PullRequest],
    local: impl FnOnce() -> Option<CommitSha>,
    same: impl Fn(&PullRequest, &PullRequest) -> bool,
) -> Result<Option<&'a PullRequest>> {
    let Some(newest) = prs.first() else { return Ok(None) };
    let mut left: Vec<&PullRequest> = prs.iter().filter(|pr| pr.state == newest.state).collect();
    let settled = |left: &[&PullRequest]| left.iter().all(|pr| same(pr, left[0]));
    if settled(&left) {
        let own = left.iter().find(|pr| head_is_base_repo(pr, slug));
        return Ok(Some(own.copied().unwrap_or(newest)));
    }
    if let Some(local) = local() {
        let is_here = |pr: &&PullRequest| {
            pr.head.as_ref().is_some_and(|h| h.sha.eq_ignore_ascii_case(local.as_str()))
        };
        if left.iter().any(is_here) {
            left.retain(is_here);
        }
    }
    if left.iter().any(|pr| head_is_base_repo(pr, slug)) {
        left.retain(|pr| head_is_base_repo(pr, slug));
    }
    if settled(&left) { Ok(Some(left[0])) } else { Err(several_forks(slug, branch, &left)) }
}

/// How many pull requests [`several_forks`] names.
const NAMED_FORKS: usize = 10;

fn several_forks(slug: &RepoSlug, branch: &str, prs: &[&PullRequest]) -> Error {
    let whose = |pr: &&PullRequest| {
        let owner = pr.head.as_ref().and_then(|h| h.repo.as_ref()).and_then(|r| r.owner.as_ref());
        match owner.or(pr.user.as_ref()) {
            Some(user) => format!("#{} ({})", pr.number, user.login),
            None => format!("#{}", pr.number),
        }
    };
    let named: Vec<String> = prs.iter().take(NAMED_FORKS).rev().map(whose).collect();
    let more = match prs.len().saturating_sub(NAMED_FORKS) {
        0 => String::new(),
        n => format!(" and {n} older"),
    };
    usage(format!(
        "several forks of {slug} have a pull request from a branch called {branch}: {}{more}; pass \
         the number of the one you mean",
        named.join(", ")
    ))
}

/// Whether two pull requests come from one repository's branch: by the repository's id, which a
/// deleted fork may no longer have, and then by who opened them.
pub fn from_one_repo(a: &PullRequest, b: &PullRequest) -> bool {
    let id = |pr: &PullRequest| side_id(pr.head.as_ref()?);
    let user = |pr: &PullRequest| pr.user.as_ref().map(|u| u.login.clone());
    match (id(a), id(b)) {
        (Some(a), Some(b)) => a == b,
        (None, None) => user(a) == user(b),
        _ => false,
    }
}

/// `git rev-parse HEAD`, when it names a commit — `None` in a repository with no commits yet.
pub fn local_head(git: &dyn GitCtx) -> Option<CommitSha> {
    let out = git.try_run(&["rev-parse", "HEAD"]).ok()?;
    if !out.ok {
        return None;
    }
    out.stdout.parse().ok()
}

/// Whether a pull request's head is `branch`, in either of the two forms Forgejo reports.
pub fn head_matches(pr: &PullRequest, branch: &str) -> bool {
    let Some(head) = &pr.head else { return false };
    head.r#ref == branch
        || head.label == branch
        // `owner:branch`, which is how a fork's head is labelled.
        || head.label.rsplit_once(':').is_some_and(|(_, b)| b == branch)
}

/// Whether the pull request's head branch lives in the repository it targets — not a fork's. A fork
/// opening a pull request from its own `main` has a head labelled `main` too, and is not "the pull
/// request for `main`" when the question is about the base repository's branch.
///
/// Repository ids when the server sends both: a renamed or transferred repository keeps its id, and
/// Forgejo answers for `slug`, its old name, with the new one. Otherwise the names of the two, with
/// `slug` for a base that has none, case-insensitively as Forgejo's names are. When neither is known
/// the answer is no: a wrong yes would report another repository's branch as this one's.
pub fn head_is_base_repo(pr: &PullRequest, slug: &RepoSlug) -> bool {
    let Some(head) = &pr.head else { return false };
    let base = pr.base.as_ref();
    if let (Some(base), Some(head)) = (base.and_then(side_id), side_id(head)) {
        return base == head;
    }
    let named = base.and_then(|b| b.repo.as_ref()).and_then(|r| r.full_name.parse().ok());
    let base = named.as_ref().unwrap_or(slug);
    head.repo.as_ref().is_some_and(|r| base.is_full_name(&r.full_name))
}

/// The id of the repository a side of a pull request is in. Forgejo sends -1 for one that is gone.
pub fn side_id(side: &PrBranchInfo) -> Option<i64> {
    let ids = [side.repo_id, side.repo.as_ref().map_or(0, |r| r.id.get())];
    ids.into_iter().find(|id| *id > 0)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn names<'a>(items: &[&'a str]) -> Vec<&'a str> {
        items.to_vec()
    }

    fn picked<'a>(items: &'a [&'a str], name: &str, rule: Matching) -> Result<&'a str, String> {
        pick(items, name, |s| s, rule).copied().map_err(|miss| match miss {
            Miss::None { known } => format!("none of {known:?}"),
            Miss::Ambiguous { hits } => format!("ambiguous: {hits:?}"),
        })
    }

    #[test]
    fn exact_matches_byte_for_byte_and_refuses_a_case_variant() {
        let items = names(&["Backlog", "Done", "done"]);
        assert_eq!(picked(&items, "Backlog", Matching::Exact), Ok("Backlog"));
        assert_eq!(picked(&items, "done", Matching::Exact), Ok("done"));
        assert_eq!(
            picked(&items, "backlog", Matching::Exact),
            Err(r#"none of ["Backlog", "Done", "done"]"#.to_owned())
        );
    }

    #[test]
    fn exact_refuses_two_items_with_the_same_name() {
        let items = names(&["1.0", "1.0", "2.0"]);
        assert_eq!(
            picked(&items, "1.0", Matching::Exact),
            Err(r#"ambiguous: ["1.0", "1.0"]"#.to_owned())
        );
    }

    #[test]
    fn ignore_case_finds_a_case_variant() {
        let items = names(&["Bug", "feature"]);
        assert_eq!(picked(&items, "bug", Matching::IgnoreCase), Ok("Bug"));
        assert_eq!(picked(&items, "FEATURE", Matching::IgnoreCase), Ok("feature"));
        assert_eq!(
            picked(&items, "bugs", Matching::IgnoreCase),
            Err(r#"none of ["Bug", "feature"]"#.to_owned())
        );
    }

    /// Two items differing only in case still resolve when one is exactly what was typed.
    #[test]
    fn ignore_case_prefers_the_single_exact_hit_among_case_variants() {
        let items = names(&["Owners", "owners"]);
        assert_eq!(picked(&items, "owners", Matching::IgnoreCase), Ok("owners"));
        assert_eq!(picked(&items, "Owners", Matching::IgnoreCase), Ok("Owners"));
        assert_eq!(
            picked(&items, "OWNERS", Matching::IgnoreCase),
            Err(r#"ambiguous: ["Owners", "owners"]"#.to_owned())
        );
    }

    #[test]
    fn ignore_case_refuses_two_items_with_the_same_name() {
        let items = names(&["1.0", "1.0"]);
        assert_eq!(
            picked(&items, "1.0", Matching::IgnoreCase),
            Err(r#"ambiguous: ["1.0", "1.0"]"#.to_owned())
        );
    }

    #[test]
    fn ignore_case_does_not_match_a_substring() {
        let items = names(&["build (linux)"]);
        assert!(picked(&items, "linux", Matching::IgnoreCase).is_err());
    }

    #[test]
    fn substring_is_tried_only_when_no_name_matches_whole() {
        let rule = Matching::IgnoreCaseThenUniqueSubstring;
        let items = names(&["build", "build (linux)", "build (macos)", "Fast Checks"]);
        assert_eq!(picked(&items, "BUILD", rule), Ok("build"));
        assert_eq!(picked(&items, "fast checks", rule), Ok("Fast Checks"));
        assert_eq!(picked(&items, "MacOS", rule), Ok("build (macos)"));
        assert_eq!(
            picked(&items, "build (", rule),
            Err(r#"ambiguous: ["build (linux)", "build (macos)"]"#.to_owned())
        );
        assert_eq!(
            picked(&items, "deploy", rule),
            Err(r#"none of ["build", "build (linux)", "build (macos)", "Fast Checks"]"#.to_owned())
        );
    }

    #[test]
    fn nothing_to_pick_from_is_a_miss_listing_nothing() {
        let items: Vec<&str> = Vec::new();
        for rule in [Matching::Exact, Matching::IgnoreCase, Matching::IgnoreCaseThenUniqueSubstring]
        {
            assert_eq!(picked(&items, "x", rule), Err("none of []".to_owned()));
        }
    }

    // ------------------------------------------------------------------------------- labels

    fn label_routes() -> std::sync::Arc<forgejo_core::http::FakeTransport> {
        use crate::cmd::support::testing;
        let fake = testing::on_fn(testing::transport(), "GET", "/api/v1/repos/o/r/labels", |c| {
            testing::paged(
                c,
                r#"[{"id":1,"name":"bug"},{"id":2,"name":"dup"},{"id":3,"name":"dup"}]"#,
            )
        });
        let fake = testing::on_fn(fake, "GET", "/api/v1/orgs/o/labels", |c| {
            testing::paged(c, r#"[{"id":10,"name":"Bug"},{"id":11,"name":"org-only"}]"#)
        });
        std::sync::Arc::new(fake)
    }

    /// A repository label shadows an organization label of the same name, and the organization's
    /// labels are fetched only for a name the repository lacks.
    #[tokio::test]
    async fn label_ids_search_the_repository_then_its_organization() {
        use crate::cmd::support::testing;
        let fake = label_routes();
        let api = testing::api(fake.clone());
        let slug = RepoSlug::new("o", "r");

        let ids = label_ids(&api, &slug, &["BUG".to_owned()]).await.unwrap();
        assert_eq!(ids, [LabelId::new(1)]);
        assert!(testing::calls(&fake, "GET", "/api/v1/orgs/o/labels").is_empty());

        let ids = label_ids(&api, &slug, &["bug".to_owned(), "org-only".to_owned()]).await.unwrap();
        assert_eq!(ids, [LabelId::new(1), LabelId::new(11)]);
    }

    /// Bug this prevents: every failure to read the organization's labels taken as "it has
    /// none", so a 500 or an expired token surfaced as `no label named "x"`. Only a 404 (the
    /// owner is a user, not an organization) means that.
    #[tokio::test]
    async fn only_a_missing_organization_means_no_organization_labels() {
        use forgejo_core::http::transport::Canned;

        use crate::cmd::support::testing;

        let with_org = |reply: Canned| {
            let fake =
                testing::on_fn(testing::transport(), "GET", "/api/v1/repos/o/r/labels", |c| {
                    testing::paged(c, r#"[{"id":1,"name":"bug"}]"#)
                });
            testing::api(std::sync::Arc::new(testing::on(
                fake,
                "GET",
                "/api/v1/orgs/o/labels",
                reply,
            )))
        };
        let slug = RepoSlug::new("o", "r");
        let names = ["nope".to_owned()];

        let api = with_org(Canned::json(404, r#"{"message":"GetOrgByName"}"#));
        let e = label_ids(&api, &slug, &names).await.unwrap_err();
        assert!(e.to_string().contains(r#"no label named "nope""#), "{e}");

        let api = with_org(Canned::json(500, r#"{"message":"database is locked"}"#));
        let e = label_ids(&api, &slug, &names).await.unwrap_err();
        assert!(matches!(e.kind(), ErrorKind::ServerError { .. }), "{e:?}");

        // Bug this prevents: a typo reported as a token without read:organization (exit 4), which
        // is what a token without it then reads as for every typo.
        let scope = "token does not have at least one of required scope(s): [read:organization]";
        for said in [scope, "user should be an owner of organization"] {
            let body = format!(r#"{{"message":"{said}"}}"#);
            let e = label_ids(&with_org(Canned::json(403, body)), &slug, &names).await.unwrap_err();
            assert_eq!(e.exit_code(), 2, "{e:?}");
            assert!(e.to_string().contains(r#"no label named "nope""#), "{e}");
            let hint = e.ctx.hint.as_deref().unwrap_or_default();
            assert!(hint.contains("o's organization labels"), "{hint}");
            assert_eq!(hint.contains("read:organization"), said == scope, "{hint}");
        }
    }

    fn attached(labels: &[(i64, &str)]) -> Vec<Label> {
        labels
            .iter()
            .map(|(id, name)| Label {
                id: LabelId::new(*id),
                name: (*name).to_owned(),
                ..Label::default()
            })
            .collect()
    }

    /// Bug this prevents: two labels or milestones sharing a name refused with "rename or delete
    /// one", which sends the user to `label edit` or `label delete`, and those look the item up by
    /// the same name and are refused the same way. The way out goes by id, on the route of the
    /// scope the two were found in: the repository's labels, the organization's, or the
    /// milestones.
    #[tokio::test]
    async fn two_items_with_one_name_are_reached_by_id() {
        let slug = RepoSlug::new("o", "r");
        let dup = attached(&[(4, "bug"), (9, "Bug")]);
        let e = ids_among(&dup, &[], &slug, &["BUG".to_owned()]).unwrap_err().to_string();
        assert!(e.contains("(ids 4, 9)"), "{e}");
        assert!(e.contains("`fjo api -X PATCH repos/o/r/labels/4 -f name='NEW NAME'`"), "{e}");
        assert!(e.contains("`fjo api -X DELETE repos/o/r/labels/4`"), "{e}");
        assert!(!e.contains('<'), "a shell reads <id> as a redirect: {e}");
        assert!(!e.contains("label edit") && !e.contains("label delete"), "{e}");

        let e = ids_among(&[], &dup, &slug, &["BUG".to_owned()]).unwrap_err().to_string();
        assert!(e.contains("`fjo api -X DELETE orgs/o/labels/4`"), "{e}");

        let api = two_milestones_titled_one_point_oh();
        let e = milestone(&api, &slug, "1.0").await.unwrap_err().to_string();
        assert!(
            e.contains("`fjo api -X PATCH repos/o/r/milestones/7 -f title='NEW TITLE'`"),
            "{e}"
        );
        let e = milestone_id(&api, &slug, "1.0", IdFallback::Accept).await.unwrap_err().to_string();
        assert!(e.contains("`-m 7`"), "{e}");
        assert!(e.contains("`fjo api -X DELETE repos/o/r/milestones/7`"), "{e}");
        assert!(!e.contains('<'), "a shell reads <id> as a redirect: {e}");
    }

    fn added(change: &LabelChange) -> Vec<LabelId> {
        change.add.iter().map(|l| l.id).collect()
    }

    /// Bug this prevents: `-l prio/low -l prio/high` attaching one of the two and saying nothing.
    #[tokio::test]
    async fn two_labels_of_one_exclusive_scope_are_refused() {
        use crate::cmd::support::testing;
        let label = |id: i64, name: &str, exclusive: bool| serde_json::json!({"id": id, "name": name, "exclusive": exclusive});
        let all = serde_json::json!([
            label(1, "prio/low", true),
            label(2, "prio/high", true),
            label(3, "prio/later", false),
            label(4, "Prio/none", true),
            label(5, "prio/a/b", true),
            label(6, "/low", true),
            label(7, "/high", true),
            label(8, "area/", true),
        ]);
        let every: Vec<Label> = serde_json::from_value(all.clone()).unwrap();
        let body: &'static str = Box::leak(all.to_string().into_boxed_str());
        let fake = testing::on_fn(testing::transport(), "GET", "/api/v1/repos/o/r/labels", |c| {
            testing::paged(c, body)
        });
        let api = testing::api(std::sync::Arc::new(fake));
        let slug = RepoSlug::new("o", "r");
        let names = |names: &[&str]| names.iter().map(|s| (*s).to_owned()).collect::<Vec<_>>();

        for (add, on, refused) in [
            (&["prio/low", "prio/high"][..], &[][..], true),
            // One is there already, and asked for again.
            (&["prio/low", "prio/high"], &[1], true),
            (&["prio/low", "prio/high"], &[1, 2], true),
            (&["prio/low", "prio/low"], &[], false),
            (&["prio/high"], &[1], false),
            (&["prio/low", "prio/later", "Prio/none", "prio/a/b"], &[], false),
            (&["/low", "/high", "area/"], &[], false),
        ] {
            let on: Vec<Label> =
                every.iter().filter(|l| on.contains(&l.id.get())).cloned().collect();
            let add = names(add);
            let edit = plan_label_change(&api, &slug, &on, SetEdit::new(&add, &[])).await;
            let create = labels_to_set(&api, &slug, &add).await;
            assert_eq!((edit.is_err(), create.is_err()), (refused, refused), "{add:?}");
            for e in [edit.err(), create.err()].into_iter().flatten() {
                assert_eq!(e.exit_code(), 2);
                assert!(
                    e.to_string().contains(r#""prio/low" and "prio/high" exclude each other"#),
                    "{e}"
                );
            }
        }
        // Taking one off for the other names each once.
        let (add, remove) = (names(&["prio/high"]), names(&["prio/low"]));
        plan_label_change(&api, &slug, &every[..1], SetEdit::new(&add, &remove)).await.unwrap();
    }

    /// Bug this prevents: an edit that re-resolved the labels already attached by name. An
    /// organization label (`Bug`, 10) was swapped for the repository label of the same name (1),
    /// and two attached labels sharing a name (`dup`, 2 and 3) made every edit fail as ambiguous.
    #[tokio::test]
    async fn a_label_edit_keeps_the_attached_ids_and_resolves_only_what_it_adds() {
        use crate::cmd::support::testing;
        let fake = label_routes();
        let api = testing::api(fake.clone());
        let slug = RepoSlug::new("o", "r");
        let current = attached(&[(10, "Bug"), (2, "dup"), (3, "dup")]);
        let change = |add: &[&str], remove: &[&str]| {
            let add: Vec<String> = add.iter().map(|s| (*s).to_owned()).collect();
            let remove: Vec<String> = remove.iter().map(|s| (*s).to_owned()).collect();
            let (api, slug, current) = (&api, &slug, &current);
            async move {
                plan_label_change(api, slug, current, SetEdit::new(&add, &remove))
                    .await
                    .map(|(change, _)| change)
            }
        };
        let ids = |ids: &[i64]| ids.iter().copied().map(LabelId::new).collect::<Vec<_>>();

        let c = change(&["org-only"], &[]).await.unwrap();
        assert_eq!((added(&c), c.remove), (ids(&[11]), ids(&[])));

        // Removing by name takes off every attached label called that, and reads nothing.
        let before = fake.calls().len();
        let c = change(&[], &["DUP"]).await.unwrap();
        assert_eq!((added(&c), c.remove), (ids(&[]), ids(&[2, 3])));
        assert_eq!(fake.calls().len(), before, "a removal needs no lookup");

        // Adding a name already attached is a no-op, rather than an ambiguous `dup`; removing a
        // label that exists but is not attached removes nothing.
        let c = change(&["dup", "bug"], &["org-only"]).await.unwrap();
        assert_eq!((added(&c), c.remove), (ids(&[]), ids(&[])));

        // Removing a name no label has is refused, naming the labels there are.
        let err = change(&[], &["nope"]).await.unwrap_err();
        assert_eq!(err.exit_code(), 2, "{err}");
        assert!(
            err.to_string()
                .contains(r#"o/r has no label named "nope"; it has: Bug, bug, dup, dup, org-only"#),
            "{err}"
        );
    }

    /// Bug this prevents: an edit that removed a label it did not carry and added another read
    /// the labels twice, and printed "not attached" for the removal before refusing a later
    /// name, so the note described an edit that never happened.
    #[tokio::test]
    async fn a_label_edit_reads_the_labels_once_and_notes_only_an_edit_it_makes() {
        use crate::cmd::support::testing;
        let current = attached(&[(10, "Bug")]);
        let owned = |names: &[&str]| names.iter().map(|s| (*s).to_owned()).collect::<Vec<_>>();
        // A listing is read from its first page on; a page past the first is the same read.
        let reads = |fake: &forgejo_core::http::FakeTransport| {
            let first = |path| {
                let calls = testing::calls(fake, "GET", path);
                calls.iter().filter(|c| !c.query.contains("page=")).count()
            };
            (first("/api/v1/repos/o/r/labels"), first("/api/v1/orgs/o/labels"))
        };
        let slug = RepoSlug::new("o", "r");

        // Removing a label that is attached (`bug`, as `Bug`) and one that is not, and adding an
        // organization label: one read of each scope, and a note for the one not attached.
        let fake = label_routes();
        let api = testing::api(fake.clone());
        let (remove, add) = (owned(&["dup", "bug"]), owned(&["org-only"]));
        let (c, notes) =
            plan_label_change(&api, &slug, &current, SetEdit::new(&add, &remove)).await.unwrap();
        assert_eq!((added(&c), c.remove), (vec![LabelId::new(11)], vec![LabelId::new(10)]));
        assert_eq!(reads(&fake), (1, 1), "{:?}", fake.calls());
        assert_eq!(notes, [r#"label "dup" is not attached; nothing to remove"#]);

        // Names the repository has: its labels only, once.
        let fake = label_routes();
        let api = testing::api(fake.clone());
        let (remove, add) = (owned(&["dup"]), owned(&["bug"]));
        plan_label_change(&api, &slug, &current, SetEdit::new(&add, &remove)).await.unwrap();
        assert_eq!(reads(&fake), (1, 0), "{:?}", fake.calls());

        // A later name refused, whether a removal or an addition: an error, and no note for the
        // removal before it.
        for (remove, add) in [(&["dup", "nope"][..], &[][..]), (&["dup"][..], &["nope"][..])] {
            let fake = label_routes();
            let api = testing::api(fake.clone());
            let (remove, add) = (owned(remove), owned(add));
            let err = plan_label_change(&api, &slug, &current, SetEdit::new(&add, &remove))
                .await
                .unwrap_err();
            assert!(err.to_string().contains(r#"no label named "nope""#), "{err}");
            assert_eq!(reads(&fake), (1, 1), "{:?}", fake.calls());
        }
    }

    /// Bug this prevents: `-l dup` attaching whichever of two labels called `dup` the server
    /// listed first.
    #[tokio::test]
    async fn label_ids_refuse_a_name_two_labels_share_and_list_every_name_on_a_miss() {
        use crate::cmd::support::testing;
        let api = testing::api(label_routes());
        let slug = RepoSlug::new("o", "r");

        let err = label_ids(&api, &slug, &["dup".to_owned()]).await.unwrap_err();
        assert_eq!(err.exit_code(), 2, "{err}");
        assert!(err.to_string().contains(r#"o/r has 2 labels named "dup" (ids 2, 3)"#), "{err}");

        let err = label_ids(&api, &slug, &["nope".to_owned()]).await.unwrap_err();
        assert_eq!(err.exit_code(), 2, "{err}");
        assert!(
            err.to_string()
                .contains(r#"o/r has no label named "nope"; it has: Bug, bug, dup, dup, org-only"#),
            "{err}"
        );
    }

    // --------------------------------------------------------------------------- milestones

    fn two_milestones_titled_one_point_oh() -> forgejo_client::Api {
        use crate::cmd::support::testing;
        let fake =
            testing::on_fn(testing::transport(), "GET", "/api/v1/repos/o/r/milestones", |c| {
                testing::paged(
                    c,
                    r#"[{"id":7,"title":"1.0"},{"id":8,"title":"1.0"},{"id":9,"title":"2.0"}]"#,
                )
            });
        testing::api(std::sync::Arc::new(fake))
    }

    /// Bug this prevents: `pr create/edit -m 1.0` attaching whichever of two milestones called
    /// `1.0` the server listed first. Forgejo does not require titles to be unique, so a guess
    /// attaches the wrong milestone and reports success.
    #[tokio::test]
    async fn two_milestones_with_one_title_are_refused_rather_than_guessed() {
        let api = two_milestones_titled_one_point_oh();
        let slug = RepoSlug::new("o", "r");
        for ids in [IdFallback::Accept, IdFallback::Refuse] {
            let err = milestone_id(&api, &slug, "1.0", ids).await.unwrap_err();
            assert_eq!(err.exit_code(), 2, "{err}");
            assert!(err.to_string().contains("ids 7, 8"), "{err}");
        }
        let err = milestone(&api, &slug, "1.0").await.unwrap_err();
        assert!(
            err.to_string().contains(r#"o/r has 2 milestones titled "1.0" (ids 7, 8)"#),
            "{err}"
        );

        // `fjo pr` takes a number as the id itself, which is the way out of the ambiguity.
        assert_eq!(
            milestone_id(&api, &slug, "8", IdFallback::Accept).await.unwrap(),
            MilestoneId::new(8)
        );
        assert!(milestone_id(&api, &slug, "8", IdFallback::Refuse).await.is_err());
        assert_eq!(milestone(&api, &slug, "2.0").await.unwrap().id, MilestoneId::new(9));
    }

    /// Each caller keeps its own wording for a title nothing has.
    #[tokio::test]
    async fn a_missing_title_lists_the_titles_there_are() {
        let api = two_milestones_titled_one_point_oh();
        let slug = RepoSlug::new("o", "r");
        let err = milestone(&api, &slug, "3.0").await.unwrap_err();
        assert_eq!(err.to_string(), r#"o/r has no milestone titled "3.0"; it has: 1.0, 1.0, 2.0"#);
        let err = milestone_id(&api, &slug, "3.0", IdFallback::Accept).await.unwrap_err();
        assert_eq!(err.to_string(), "o/r has no milestone called \"3.0\".\nit has: 1.0, 1.0, 2.0");
    }

    // -------------------------------------------------------------------------------- teams

    /// Two teams differing only in case resolve when one is typed exactly, and are refused
    /// with both listed when neither is.
    #[tokio::test]
    async fn a_team_typed_in_neither_case_of_two_is_refused() {
        use crate::cmd::support::testing;
        let fake = testing::on_fn(testing::transport(), "GET", "/api/v1/orgs/acme/teams", |c| {
            testing::paged(c, r#"[{"id":1,"name":"Owners"},{"id":2,"name":"owners"}]"#)
        });
        let api = testing::api(std::sync::Arc::new(fake));
        assert_eq!(team(&api, "acme", "owners").await.unwrap().id.get(), 2);
        assert_eq!(team(&api, "acme", "Owners").await.unwrap().id.get(), 1);
        let err = team(&api, "acme", "OWNERS").await.unwrap_err();
        assert_eq!(err.exit_code(), 2, "{err}");
        assert!(err.to_string().contains("Owners (id 1), owners (id 2)"), "{err}");
    }

    /// Bug this prevents: a team no organization has advising `fjo team list`, which refuses to
    /// run without the organization it lists. The way out names the one that was searched.
    #[tokio::test]
    async fn a_missing_team_points_at_its_organizations_teams() {
        use crate::cmd::support::testing;
        use forgejo_core::error::render::{Color, render};
        let fake = testing::on_fn(testing::transport(), "GET", "/api/v1/orgs/acme/teams", |c| {
            testing::paged(c, r#"[{"id":1,"name":"Owners"}]"#)
        });
        let api = testing::api(std::sync::Arc::new(fake));
        let err = team(&api, "acme", "devs").await.unwrap_err();
        assert_eq!(err.exit_code(), 5, "{err}");
        let text = render(&err, Color::Never);
        assert!(text.contains("there is no team devs in acme"), "{text}");
        assert!(text.contains("fjo team list acme"), "{text}");
    }

    // ----------------------------------------------------------------------------- branches

    /// One message for a detached HEAD, naming what to pass instead.
    #[test]
    fn a_detached_head_names_what_to_pass_instead() {
        use forgejo_core::context::git::FakeGit;
        assert_eq!(
            current_branch(&FakeGit::repo().with_branch("feature"), "-b <b>").unwrap(),
            "feature"
        );
        let err = current_branch(&FakeGit::repo(), "-H/--head").unwrap_err();
        assert_eq!(err.exit_code(), 2, "{err}");
        assert_eq!(
            err.to_string(),
            "no branch is checked out (HEAD is detached, or this is not a git checkout); pass \
             -H/--head"
        );
    }

    /// The default branch costs a request, so it is asked for only without a checked-out one.
    #[tokio::test]
    async fn the_default_branch_is_asked_for_only_without_a_current_one() {
        use crate::cmd::support::testing;
        use forgejo_core::context::RepoSource;
        use forgejo_core::context::git::FakeGit;
        use forgejo_core::http::transport::Canned;
        let fake = std::sync::Arc::new(testing::on(
            testing::transport(),
            "GET",
            "/api/v1/repos/o/r",
            Canned::json(200, r#"{"default_branch":"main"}"#),
        ));
        let api = testing::api(fake.clone());
        let mut repo = testing::here("o", "r");
        let branch = async |git: &FakeGit, repo: &RepoContext| {
            current_or_default_branch(git, &api, repo).await.unwrap()
        };
        let on_feature = || FakeGit::repo().with_branch("feature");
        // Named with `-R`, in a checkout whose remote is it.
        let of = |url| on_feature().with_remote("origin", url);
        assert_eq!(branch(&of("https://git.example.org/o/r.git"), &repo).await, "feature");
        repo.source = RepoSource::Remote { remote: "origin".into(), score: 3 };
        assert_eq!(branch(&on_feature(), &repo).await, "feature");
        assert_eq!(fake.call_count(), 0);
        assert_eq!(branch(&FakeGit::repo(), &repo).await, "main");
        assert_eq!(fake.call_count(), 1);
        // Bug this prevents: `-R o/r` in a checkout of another repository taking the branch that
        // is checked out there.
        repo.source = RepoSource::Flag;
        assert_eq!(branch(&of("https://git.example.org/me/other.git"), &repo).await, "main");
    }

    // -------------------------------------------------------------- the commit you are on

    const SHA: &str = "f36d1a7c0ffee0ddba11f00dfeedface0b5e55ed";

    #[test]
    fn here_outside_a_checkout_is_a_usage_error_naming_the_positional() {
        use forgejo_core::context::git::FakeGit;
        let err = here(&FakeGit::not_a_repo(), "a [TARGET]").unwrap_err();
        assert_eq!(err.exit_code(), 2);
        assert!(err.to_string().contains("[TARGET]"), "{err}");
    }

    #[test]
    fn here_on_a_detached_head_is_the_local_commit() {
        use forgejo_core::context::git::{FakeGit, GitOutput};
        let detached = |out| FakeGit::repo().with_response(out);
        let git = detached(GitOutput::success().with_stdout(format!("{SHA}\n")));
        assert_eq!(here(&git, "x").unwrap(), Here::Detached(SHA.parse().unwrap()));
        let git = FakeGit::repo().with_branch("main");
        assert_eq!(here(&git, "x").unwrap(), Here::Branch("main".into()));
        // An unborn HEAD names no commit.
        let err =
            here(&detached(GitOutput::failure(128, "unknown revision")), "a [TARGET]").unwrap_err();
        assert!(err.to_string().contains("detached"), "{err}");
    }

    #[tokio::test]
    async fn a_branch_tip_is_the_servers_and_a_missing_branch_is_named() {
        use crate::cmd::support::testing::{self, on};
        use forgejo_core::http::transport::Canned;
        let at = |name| format!("/api/v1/repos/o/r/branches/{name}");
        let main = Canned::json(200, format!(r#"{{"name":"main","commit":{{"id":"{SHA}"}}}}"#));
        let fake = on(testing::transport(), "GET", &at("main"), main);
        let gone = Canned::json(404, r#"{"message":"branch does not exist"}"#);
        let api = testing::api(std::sync::Arc::new(on(fake, "GET", &at("nope"), gone)));
        let slug = RepoSlug::new("o", "r");
        assert_eq!(branch_tip(&api, &slug, "main").await.unwrap().as_str(), SHA);
        let err = branch_tip(&api, &slug, "nope").await.unwrap_err();
        assert_eq!(err.exit_code(), 5);
        assert!(err.to_string().contains("branch nope"), "{err}");
    }

    // ---------------------------------------------------------------- a branch's pull request

    fn pr(json: &str) -> PullRequest {
        serde_json::from_str(json).unwrap()
    }

    fn on_branch(number: i64, state: &str, head: &str) -> PullRequest {
        pr(&format!(
            r#"{{"number":{number},"state":"{state}","head":{{"ref":"{head}","label":"{head}"}}}}"#
        ))
    }

    /// Bug this prevents: `fjo pr merge` acting on the *merged* pull request for a reused branch
    /// instead of the open one. That is silent — the command succeeds against the wrong object.
    #[test]
    fn an_open_pull_request_wins_over_a_merged_one_on_the_same_branch() {
        let chosen = newest_open_first(vec![
            on_branch(9, "closed", "feature"),
            on_branch(4, "open", "feature"),
        ]);
        assert_eq!(chosen[0].number.get(), 4);
    }

    /// With nothing open, the newest closed one is the answer — not the oldest.
    #[test]
    fn among_closed_ones_the_newest_wins() {
        let chosen = newest_open_first(vec![
            on_branch(4, "closed", "feature"),
            on_branch(9, "closed", "feature"),
        ]);
        assert_eq!(chosen[0].number.get(), 9);
        assert!(newest_open_first(Vec::new()).is_empty());
    }

    /// Bug this prevents: a pull request from a fork not being found by its branch name, because
    /// its head is labelled `contributor:branch` rather than `branch`.
    #[test]
    fn a_forks_head_label_still_matches_the_branch_name() {
        let forked = pr(r#"{"number":1,"head":{"ref":"x","label":"contributor:feature"}}"#);
        assert!(head_matches(&forked, "feature"));
        assert!(!head_matches(&forked, "other"));
    }

    /// Without ids, the head repository's name decides, and it is compared case-insensitively
    /// as Forgejo's names are.
    #[test]
    fn the_head_repository_is_matched_by_id_else_by_name() {
        let slug = RepoSlug::new("o", "r");
        let same = pr(r#"{"number":1,"base":{"repo_id":1},"head":{"ref":"main","repo_id":1}}"#);
        let fork = pr(r#"{"number":1,"base":{"repo_id":1},"head":{"ref":"main","repo_id":2}}"#);
        let named = pr(r#"{"number":1,"head":{"ref":"x","repo":{"full_name":"O/R"}}}"#);
        let other = pr(r#"{"number":1,"head":{"ref":"x","repo":{"full_name":"them/r"}}}"#);
        let unknown = pr(r#"{"number":1,"head":{"ref":"x"}}"#);
        assert!(head_is_base_repo(&same, &slug));
        assert!(!head_is_base_repo(&fork, &slug));
        assert!(head_is_base_repo(&named, &slug));
        assert!(!head_is_base_repo(&other, &slug));
        assert!(!head_is_base_repo(&unknown, &slug), "unknown is not ours");
    }

    /// The scan keeps only the branch's pull requests, a fork's among them, newest open first.
    #[tokio::test]
    async fn a_branchs_pull_requests_are_told_from_others_and_from_forks() {
        use crate::cmd::support::testing;
        let fake = testing::on_fn(testing::transport(), "GET", "/api/v1/repos/o/r/pulls", |c| {
            testing::paged(
                c,
                r#"[{"number":9,"state":"open","base":{"repo_id":1},"head":{"ref":"main","label":"main","repo_id":2}},
                    {"number":3,"state":"open","base":{"repo_id":1},"head":{"ref":"main","label":"main","repo_id":1}},
                    {"number":5,"state":"open","base":{"repo_id":1},"head":{"ref":"other","label":"other","repo_id":1}}]"#,
            )
        });
        let api = testing::api(std::sync::Arc::new(fake));
        let slug = RepoSlug::new("o", "r");
        let how = PrForBranch { states: StateFilter::Open, scan: 200 };
        let found = prs_for_branch(&api, &slug, "main", how).await.unwrap().prs;
        let numbered: Vec<_> =
            found.iter().map(|pr| (pr.number.get(), head_is_base_repo(pr, &slug))).collect();
        assert_eq!(numbered, [(9, false), (3, true)]);
        assert!(prs_for_branch(&api, &slug, "gone", how).await.unwrap().prs.is_empty());
    }
}
