//! Where each argument's values come from, attached to the tree by one walk.
//!
//! An argument is recognised by what it is rather than by which command declares it, so a
//! command added later is covered without anybody remembering to: a few command-specific rules
//! first ([`UNDER`], where one id means different things in different groups), then the
//! argument's value type ([`TYPES`]: a `RepoArg` is a repository wherever it appears), then its
//! id ([`IDS`], with `add_`/`remove_` and a plural taken off). An argument with values of its own
//! (an enum) or a path, directory or URL hint keeps clap's completion. A test walks every leaf
//! and fails on an argument that names something on the instance (a label, a branch, a team)
//! and has no source, unless [`NO_SOURCE`] says why.

use std::any::TypeId;
use std::sync::Arc;

use clap::builder::StyledStr;
use clap::{Arg, Command};
use clap_complete::engine::{ArgValueCompleter, CompletionCandidate};
use forgejo_core::config::{Config, Hosts, Origin};

use super::context::Context;
use crate::args::{PrSelector, Principal, RepoArg, RevArg, TeamRef, UserArg};

/// Where a value's candidates come from.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum Source {
    // ------------------------------------------------- read locally, never from the network
    /// The hosts `hosts.toml` saves.
    Host,
    /// The logins saved for the line's host.
    Login,
    /// User aliases.
    Alias,
    /// `fjo help` topics and command words.
    HelpTopic,
    /// `--json`/`--csv` field names of the line's command.
    Fields,
    /// git remotes of the checkout.
    Remote,
    // -------------------------------------------------------- from the selected instance
    /// `owner/name`: the checkout's own first, then the instance's.
    Repo,
    /// A user or organization that owns repositories.
    Owner,
    Org,
    /// A team's bare name, in the organization the line names (`--org`, `--owner`, the owner
    /// of a repository being created) or the repository's owner.
    Team,
    /// `org/team`: organizations first, as `org/`, then their teams.
    TeamRef,
    User,
    /// A user, or `org/team` once a `/` is typed.
    Principal,
    Issue,
    Pull,
    Label,
    Milestone,
    /// Local and remote branches.
    Branch,
    Tag,
    /// Branches and tags.
    Revision,
    /// A release, by tag.
    Release,
    /// A workflow file.
    Workflow,
    Run,
    Secret,
    Variable,
    Project,
    /// A repository's push mirrors, by their remote name.
    PushMirror,
    /// What one route lists whole, by the field the command takes.
    Listed(&'static Listing),
}

/// A route that lists what an argument names, and where in each element the value to offer and
/// what to show beside it are, as JSON pointers.
#[derive(PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct Listing {
    pub under: Under,
    pub path: &'static str,
    pub value: &'static str,
    pub help: &'static str,
}

impl std::fmt::Debug for Listing {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.path)
    }
}

/// What a [`Listing`]'s path is below.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum Under {
    Instance,
    Repo,
    /// The organization, the user (`--user`) or the instance (`--global`) the line names, else
    /// the repository.
    Scope,
}

impl Source {
    /// Whether the candidates come from the instance rather than from this machine.
    pub fn is_instance(self) -> bool {
        match self {
            Self::Host
            | Self::Login
            | Self::Alias
            | Self::HelpTopic
            | Self::Fields
            | Self::Remote => false,
            Self::Repo
            | Self::Owner
            | Self::Org
            | Self::Team
            | Self::TeamRef
            | Self::User
            | Self::Principal
            | Self::Issue
            | Self::Pull
            | Self::Label
            | Self::Milestone
            | Self::Branch
            | Self::Tag
            | Self::Revision
            | Self::Release
            | Self::Workflow
            | Self::Run
            | Self::Secret
            | Self::Variable
            | Self::Project
            | Self::PushMirror
            | Self::Listed(_) => true,
        }
    }
}

use Under::{Instance, Repo, Scope};

const fn at(under: Under, path: &'static str, value: &'static str, help: &'static str) -> Listing {
    Listing { under, path, value, help }
}

static CRON_TASKS: Listing = at(Instance, "/admin/cron", "/name", "/schedule");
static DEPLOY_KEYS: Listing = at(Repo, "/keys", "/id", "/title");
static FLAGS: Listing = at(Repo, "/flags", "", "");
static GIT_HOOKS: Listing = at(Repo, "/hooks/git", "/name", "");
static GITIGNORES: Listing = at(Instance, "/gitignore/templates", "", "");
static GPG_KEYS: Listing = at(Instance, "/user/gpg_keys", "/id", "/key_id");
static ISSUE_TEMPLATES: Listing = at(Repo, "/issue_templates", "/name", "/about");
static LABEL_SETS: Listing = at(Instance, "/label/templates", "", "");
static LICENSES: Listing = at(Instance, "/licenses", "/key", "/name");
static NOTIFICATIONS: Listing = at(Instance, "/notifications", "/id", "/subject/title");
static QUOTA_GROUPS: Listing = at(Instance, "/admin/quota/groups", "/name", "");
static QUOTA_RULES: Listing = at(Instance, "/admin/quota/rules", "/name", "");
static SSH_KEYS: Listing = at(Instance, "/user/keys", "/id", "/title");
static TOPICS: Listing = at(Repo, "/topics", "", "");
// Never the address, which is often a credential: `webhook list` shows it only when asked to.
static WEBHOOKS: Listing = at(Scope, "/hooks", "/id", "/type");
static WIKI_PAGES: Listing = at(Repo, "/wiki/pages", "/title", "/last_commit/message");

/// Command-specific rules, checked first: `(command or group, argument id, source)`, the id as
/// [`normalise`] spells it.
const UNDER: &[(&str, &str, Source)] = &[
    ("issue", "number", Source::Issue),
    ("milestone issue", "number", Source::Issue),
    ("milestone", "title", Source::Milestone),
    ("release create", "tag", Source::Tag),
    ("release", "tag", Source::Release),
    ("tag", "tag", Source::Tag),
    ("branch rename", "from", Source::Branch),
    ("branch protection view", "rule", Source::Branch),
    ("branch unprotect", "rule", Source::Branch),
    ("secret", "name", Source::Secret),
    ("variable", "name", Source::Variable),
    ("alias delete", "name", Source::Alias),
    ("help", "word", Source::HelpTopic),
    ("schema", "command", Source::HelpTopic),
    ("man", "command", Source::HelpTopic),
    ("label clone", "source", Source::Repo),
    ("label", "name", Source::Label),
    ("project view", "title", Source::Project),
    ("project edit", "title", Source::Project),
    ("project close", "title", Source::Project),
    ("project reopen", "title", Source::Project),
    ("project delete", "title", Source::Project),
    ("project", "owner", Source::Owner),
    ("ci", "target", Source::Revision),
    ("repo sync", "source", Source::Repo),
    ("branch create", "source", Source::Revision),
    ("activity", "owner", Source::Owner),
    ("status", "exclude", Source::Repo),
    ("mirror delete", "remote", Source::PushMirror),
    ("quota rules", "name", Source::Listed(&QUOTA_RULES)),
    ("quota groups", "name", Source::Listed(&QUOTA_GROUPS)),
    ("quota groups", "group", Source::Listed(&QUOTA_GROUPS)),
    ("quota groups", "rule", Source::Listed(&QUOTA_RULES)),
    ("admin quota rule", "name", Source::Listed(&QUOTA_RULES)),
    ("admin quota group create", "rule", Source::Listed(&QUOTA_RULES)),
    ("admin quota group", "name", Source::Listed(&QUOTA_GROUPS)),
    ("admin quota group", "group", Source::Listed(&QUOTA_GROUPS)),
    ("admin quota group", "rule", Source::Listed(&QUOTA_RULES)),
    ("admin cron run", "task", Source::Listed(&CRON_TASKS)),
    ("deploy-key", "id", Source::Listed(&DEPLOY_KEYS)),
    ("git-hook", "hook", Source::Listed(&GIT_HOOKS)),
    ("notification", "id", Source::Listed(&NOTIFICATIONS)),
    ("user ssh-key", "id", Source::Listed(&SSH_KEYS)),
    ("user ssh-key view", "key", Source::Listed(&SSH_KEYS)),
    ("user gpg-key", "id", Source::Listed(&GPG_KEYS)),
    ("user gpg-key view", "key", Source::Listed(&GPG_KEYS)),
    ("topic remove", "topic", Source::Listed(&TOPICS)),
    ("transfer start", "new_owner", Source::Owner),
    ("webhook", "id", Source::Listed(&WEBHOOKS)),
    ("wiki", "page", Source::Listed(&WIKI_PAGES)),
    ("issue template view", "name", Source::Listed(&ISSUE_TEMPLATES)),
    ("issue create", "template", Source::Listed(&ISSUE_TEMPLATES)),
    ("repo flag remove", "flag", Source::Listed(&FLAGS)),
    ("repo gitignore view", "name", Source::Listed(&GITIGNORES)),
    ("repo label-set view", "name", Source::Listed(&LABEL_SETS)),
    ("repo license view", "key", Source::Listed(&LICENSES)),
    ("repo create", "gitignore", Source::Listed(&GITIGNORES)),
    ("admin repo create", "gitignore", Source::Listed(&GITIGNORES)),
    ("repo create", "label_set", Source::Listed(&LABEL_SETS)),
    ("repo create", "license", Source::Listed(&LICENSES)),
    ("admin repo create", "license", Source::Listed(&LICENSES)),
    ("workflow", "file", Source::Workflow),
    ("issue create", "refers_to", Source::Branch),
    ("issue edit", "set", Source::Branch),
    ("pr backport", "to", Source::Branch),
    ("release edit", "commitish", Source::Revision),
    ("repo create", "from_template", Source::Repo),
    ("repo edit", "default_branch", Source::Branch),
    ("release edit", "new_tag", Source::Tag),
];

/// A value type, named by the function that answers its `TypeId` (`TypeId::of` is not const).
type TypeOf = fn() -> TypeId;

/// Value types, checked second: an argument of one of these types is the same thing wherever
/// it appears.
const TYPES: &[(TypeOf, Source)] = &[
    (TypeId::of::<RepoArg>, Source::Repo),
    (TypeId::of::<forgejo_core::types::RepoRef>, Source::Repo),
    (TypeId::of::<UserArg>, Source::User),
    (TypeId::of::<PrSelector>, Source::Pull),
    (TypeId::of::<Principal>, Source::Principal),
    (TypeId::of::<TeamRef>, Source::TeamRef),
    (TypeId::of::<RevArg>, Source::Revision),
];

/// Value names, checked after [`UNDER`] and before [`TYPES`]: an owner (`OWNER`) may be a user
/// or an organization, an `ORG` only an organization, whatever the argument's type (`UserArg`
/// takes owners too, as `status --org OWNER` does).
const VALUE_NAMES: &[(&str, Source)] = &[("OWNER", Source::Owner), ("ORG", Source::Org)];

/// Argument ids, checked last, as [`normalise`] spells them.
const IDS: &[(&str, Source)] = &[
    ("label", Source::Label),
    ("milestone", Source::Milestone),
    ("assignee", Source::User),
    ("reviewer", Source::User),
    ("author", Source::User),
    ("user", Source::User),
    ("username", Source::User),
    ("owner", Source::Owner),
    ("project", Source::Project),
    ("org", Source::Org),
    ("team", Source::Team),
    ("branch", Source::Branch),
    ("base", Source::Branch),
    ("head", Source::Branch),
    ("tag", Source::Tag),
    ("target", Source::Revision),
    ("ref", Source::Revision),
    ("git_ref", Source::Revision),
    ("rev", Source::Revision),
    ("commit", Source::Revision),
    ("workflow", Source::Workflow),
    ("run", Source::Run),
    ("issue", Source::Issue),
    ("block", Source::Issue),
    ("blocked_by", Source::Issue),
    ("pr", Source::Pull),
    ("repo", Source::Repo),
    ("host", Source::Host),
    ("login", Source::Login),
    ("json", Source::Fields),
    ("csv", Source::Fields),
    ("remote", Source::Remote),
];

/// Arguments that name something on the instance and deliberately complete nothing, each with
/// why: `(command or group, argument id, reason)`.
pub const NO_SOURCE: &[(&str, &str, &str)] = &[
    ("org create", "name", "a new organization's name"),
    ("admin org create", "name", "a new organization's name"),
    ("admin user create", "username", "a new account's name"),
    ("admin user rename", "new_username", "a new account's name"),
    ("team create", "name", "a new team's name"),
    ("branch create", "branch", "a new branch's name"),
    ("repo edit", "wiki_branch", "a new branch's name, in the repository of the wiki"),
    ("branch rename", "to", "a new branch's name"),
    ("tag create", "tag", "a new tag's name"),
    ("milestone create", "title", "a new milestone's title"),
    ("label create", "name", "a new label's name"),
    ("quota rules create", "name", "a new rule's name"),
    ("quota groups create", "name", "a new group's name"),
    ("admin quota rule create", "name", "a new rule's name"),
    ("admin quota group create", "name", "a new group's name"),
    ("project create", "title", "a new board's title"),
    ("repo create", "name", "a new repository's name"),
    ("admin repo create", "name", "a new repository's name"),
    ("repo migrate", "name", "a new repository's name"),
    ("mirror add", "username", "an account on the remote being mirrored, not this instance"),
    ("transfer start", "team", "a team's id, which nobody would know it by"),
    ("runner", "runner", "runners are listed per scope (--org, --user, --admin) at once"),
    ("pr checkout", "branch", "the local branch to create"),
    ("repo create", "remote", "the name of a remote to add to --source"),
    ("", "sudo", "any account on the instance, for an administrator to act as"),
    ("repo create", "default_branch", "the branch a new repository starts with"),
    ("admin repo create", "default_branch", "the branch a new repository starts with"),
    ("repo migrate", "auth_user", "an account on the source being migrated, not this instance"),
    (
        "admin adopt",
        "path",
        "unadopted repositories on the server's disk; `admin adopt list` shows them",
    ),
];

/// Ids that name something on the instance: an argument with one of these ids, or one of
/// [`ADDRESSABLE_NAMES`] as its value name, must have a source or a [`NO_SOURCE`] reason.
#[cfg(test)]
const ADDRESSABLE: &[&str] = &[
    "label",
    "milestone",
    "assignee",
    "reviewer",
    "team",
    "org",
    "repo",
    "branch",
    "tag",
    "project",
    "workflow",
    "run",
    "user",
    "username",
    "owner",
    "issue",
    "pr",
];

#[cfg(test)]
const ADDRESSABLE_NAMES: &[&str] =
    &["USER", "ORG", "TEAM", "BRANCH", "TAG", "REPOSITORY", "OWNER/NAME", "PROJECT"];

/// `add_label`, `remove_labels`, `labels` and `label` are all `label`; `g:host` is `host`.
pub fn normalise(id: &str) -> String {
    let id = id.strip_prefix("g:").unwrap_or(id);
    let id = id.strip_prefix("add_").or_else(|| id.strip_prefix("remove_")).unwrap_or(id);
    match id {
        "branches" => "branch".to_owned(),
        "prs" => "pr".to_owned(),
        "words" => "word".to_owned(),
        "rules" => "rule".to_owned(),
        other => other.strip_suffix('s').filter(|s| !s.is_empty()).unwrap_or(other).to_owned(),
    }
}

/// Whether `path` is the command `under`, or a command in that group.
fn is_under(path: &str, under: &str) -> bool {
    path == under || path.strip_prefix(under).is_some_and(|rest| rest.starts_with(' '))
}

/// Whether clap completes `arg` itself, or nothing completes it: a flag with no value, one with
/// its own values, or a path, directory or URL.
fn left_to_clap(arg: &Arg) -> bool {
    let takes =
        arg.get_num_args().is_none_or(|n| n.takes_values()) && arg.get_action().takes_values();
    !takes
        || !arg.get_possible_values().is_empty()
        || !matches!(arg.get_value_hint(), clap::ValueHint::Unknown | clap::ValueHint::Other)
}

/// The source for argument `arg` of the command at `path`, if it has one.
pub fn source_for(path: &str, arg: &Arg) -> Option<Source> {
    matched(path, arg).map(|(source, _)| source)
}

/// Which of the tables gave an argument its source: what the inventory snapshot shows beside
/// each one, so a reviewer can tell a deliberate rule from a name that merely matched.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Rule {
    /// [`UNDER`]: a rule for that command.
    Under,
    /// [`VALUE_NAMES`]: the argument's value name.
    ValueName,
    /// [`TYPES`]: the argument's value type.
    Type,
    /// [`IDS`]: the argument's id.
    Id,
}

/// Value-name words that say an argument is not a branch or tag, whatever its id: a commit's
/// SHA (`pr merge --commit SHA`), a path (`browse [NUMBER | SHA | PATH]`), an HTTP method.
const NOT_A_REVISION: &[&str] = &["SHA", "PATH", "METHOD", "URL", "NUMBER"];

/// The source for argument `arg` of the command at `path`, and which table gave it.
fn matched(path: &str, arg: &Arg) -> Option<(Source, Rule)> {
    if left_to_clap(arg) {
        return None;
    }
    let id = normalise(arg.get_id().as_str());
    if NO_SOURCE.iter().any(|(under, i, _)| is_under(path, under) && *i == id) {
        return None;
    }
    let ty = arg.get_value_parser().type_id();
    let names: Vec<String> =
        arg.get_value_names().unwrap_or_default().iter().map(ToString::to_string).collect();
    let words: Vec<&str> = names
        .iter()
        .flat_map(|n| n.split(|c: char| !c.is_ascii_alphanumeric()))
        .filter(|w| !w.is_empty())
        .collect();
    UNDER
        .iter()
        .find(|(under, i, _)| is_under(path, under) && *i == id)
        .map(|(_, _, s)| (*s, Rule::Under))
        .or_else(|| {
            VALUE_NAMES
                .iter()
                .find(|(n, _)| names.iter().any(|v| v == n))
                .map(|(_, s)| (*s, Rule::ValueName))
        })
        .or_else(|| TYPES.iter().find(|(t, _)| ty == t()).map(|(_, s)| (*s, Rule::Type)))
        .or_else(|| {
            let (_, source) = IDS.iter().find(|(i, _)| *i == id)?;
            // An id such as `commit` or `target` says revision only when the value name does
            // not say otherwise.
            let refused = matches!(source, Source::Revision | Source::Branch | Source::Tag)
                && words.iter().any(|w| NOT_A_REVISION.contains(w));
            (!refused).then_some((*source, Rule::Id))
        })
}

/// Arguments that name a checkout (a clone's directory, a worktree, `--source`), which git reads
/// relative to `--cwd` (`session::checkout_path`), so they complete from there: `(command, id)`.
const CHECKOUT_PATHS: &[(&str, &str)] =
    &[("repo clone", "directory"), ("repo create", "source"), ("pr checkout", "worktree")];

/// The completer for a checkout path: directories, from `--cwd` when the line gives one.
fn checkout_path_completer(ctx: &Context) -> ArgValueCompleter {
    let completer = clap_complete::engine::PathCompleter::dir();
    match ctx.globals.cwd.as_ref() {
        Some(cwd) => ArgValueCompleter::new(completer.current_dir(cwd.path())),
        None => ArgValueCompleter::new(completer),
    }
}

/// Attach a completer to every argument of `cmd` and its subcommands that has a source. `fjo
/// raw`'s generated leaves are left as clap completes them: their flags are path and body
/// parameters (`--repo` is a name there, not `owner/name`), which the instance completes worse
/// than nothing.
pub fn annotate(cmd: Command, ctx: &Arc<Context>) -> Command {
    walk(cmd, "", ctx)
}

fn walk(cmd: Command, path: &str, ctx: &Arc<Context>) -> Command {
    let cmd = cmd.mut_args(|arg| match source_for(path, &arg) {
        None if CHECKOUT_PATHS.iter().any(|(p, id)| *p == path && arg.get_id() == *id) => {
            arg.add(checkout_path_completer(ctx))
        }
        Some(source) => {
            let ctx = Arc::clone(ctx);
            let id = arg.get_id().as_str().to_owned();
            let positional = arg.is_positional();
            arg.add(ArgValueCompleter::new(move |current: &std::ffi::OsStr| {
                let current = current.to_string_lossy();
                // clap asks every positional too for the whole of `--repo=o`.
                match positional && ctx.is_flag(&current) {
                    true => Vec::new(),
                    false => candidates(source, &ctx, &id, &current),
                }
            }))
        }
        None => arg,
    });
    cmd.mut_subcommands(|sub| {
        let name = sub.get_name().to_owned();
        if path.is_empty() && matches!(name.as_str(), "raw" | "x") {
            return sub;
        }
        let deeper = if path.is_empty() { name } else { format!("{path} {name}") };
        walk(sub, &deeper, ctx)
    })
}

/// `(command, argument id, source)` for every annotated argument of `cmd`: what the audit and
/// the inventory snapshot read.
pub fn inventory(cmd: &Command) -> Vec<(String, String, Source, Rule)> {
    fn visit(cmd: &Command, path: &str, out: &mut Vec<(String, String, Source, Rule)>) {
        for arg in cmd.get_arguments().filter(|a| path.is_empty() || !a.is_global_set()) {
            if let Some((s, rule)) = matched(path, arg) {
                out.push((path.to_owned(), arg.get_id().as_str().to_owned(), s, rule));
            }
        }
        for sub in cmd.get_subcommands().filter(|s| !(path.is_empty() && s.get_name() == "raw")) {
            let deeper = if path.is_empty() {
                sub.get_name().to_owned()
            } else {
                format!("{path} {}", sub.get_name())
            };
            visit(sub, &deeper, out);
        }
    }
    let mut out = Vec::new();
    visit(cmd, "", &mut out);
    out
}

/// One value to offer, and what to show beside it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Item {
    pub value: String,
    pub help: String,
}

impl Item {
    pub fn new(value: impl Into<String>, help: impl Into<String>) -> Self {
        Self { value: value.into(), help: help.into() }
    }
}

/// How wide a candidate's description may be.
const HELP_WIDTH: usize = 60;

/// The candidates `source` offers for `current`, the value typed so far of argument `id`.
fn candidates(source: Source, ctx: &Context, id: &str, current: &str) -> Vec<CompletionCandidate> {
    // A comma-separated list (`--json a,b,`) completes its last element and keeps the rest.
    let (prefix, last) = match source {
        Source::Fields => current.rsplit_once(',').map_or(("", current), |(p, l)| (p, l)),
        _ => ("", current),
    };
    let given: Vec<&str> = match source {
        Source::Fields => prefix.split(',').filter(|s| !s.is_empty()).collect(),
        _ => ctx.given(id).iter().map(String::as_str).collect(),
    };
    let items = match source.is_instance() {
        true => {
            let mut items = local_part(source, ctx);
            items.extend(instance_items(source, ctx, id, last));
            items
        }
        false => local(source, ctx),
    };
    // Read as a flag wherever it is a word of its own, whatever the shell makes of it: only after
    // `--flag=` can it be meant.
    let attached = ctx.words.get(ctx.index).is_some_and(|w| {
        let word = w.to_string_lossy();
        word.starts_with("--") && word.contains('=')
    });
    let lead = if prefix.is_empty() { String::new() } else { format!("{prefix},") };
    let mut seen = std::collections::BTreeSet::new();
    items
        .into_iter()
        .filter(|i| i.value.starts_with(last) && !given.contains(&i.value.as_str()))
        .filter(|i| attached || !i.value.starts_with('-'))
        .filter(|i| !i.value.is_empty() && !i.value.chars().any(crate::output::escape::steers))
        .filter(|i| seen.insert(i.value.clone()))
        .take(super::api::LIMIT)
        .map(|i| {
            let help = i.help.lines().next().unwrap_or_default();
            let help = crate::output::escape::visible(help);
            let help = crate::output::color::truncate_visible(&help, HELP_WIDTH);
            let candidate = CompletionCandidate::new(format!("{lead}{}", i.value));
            match help.is_empty() {
                true => candidate,
                false => candidate.help(Some(StyledStr::from(help))),
            }
        })
        .collect()
}

/// `source`'s values from the instance. A repository typed with its host first
/// (`localhost:3000/o<TAB>`, as `-R` takes it) is looked up on that host when `hosts.toml` saves
/// it, and each candidate given the host back; a host it does not save is asked nothing.
fn instance_items(source: Source, ctx: &Context, id: &str, current: &str) -> Vec<Item> {
    if source != Source::Repo {
        return super::api::fetch(ctx, source, id, current);
    }
    match host_prefix(current) {
        HostPrefix::None => super::api::fetch(ctx, source, id, current),
        HostPrefix::Unsaved => Vec::new(),
        HostPrefix::Saved { name, typed } => {
            let mut on_host = ctx.clone();
            on_host.globals.host = Some(name);
            on_host.globals.repo = None;
            let rest = current.get(typed.len()..).unwrap_or("");
            super::api::fetch(&on_host, source, id, rest)
                .into_iter()
                .map(|i| Item { value: format!("{typed}{}", i.value), help: i.help })
                .collect()
        }
    }
}

/// What the first segment of a repository being typed is.
#[derive(Debug, PartialEq, Eq)]
enum HostPrefix {
    /// No host: `owner/name`, or `owner` alone.
    None,
    /// A host `hosts.toml` saves, as `name`; `typed` is the segment as typed, with its `/`.
    Saved { name: String, typed: String },
    /// Something that can only be a host (it has a `:` or a `.` and a second `/` follows, or a
    /// port), which `hosts.toml` does not save.
    Unsaved,
}

/// [`HostPrefix`] of `current`: a first segment naming a saved host, before a `/`.
fn host_prefix(current: &str) -> HostPrefix {
    let Some((first, rest)) = current.split_once('/') else { return HostPrefix::None };
    let saved = configuration().and_then(|(_, hosts)| {
        hosts
            .typed(first)
            .ok()
            .flatten()
            .filter(|e| e.origin == Origin::File)
            .map(|e| e.name.to_string())
    });
    match saved {
        Some(name) => HostPrefix::Saved { name, typed: format!("{first}/") },
        // A port, or a second `/` after a dotted name, says host: an owner has neither.
        None if first.contains(':') || (first.contains('.') && rest.contains('/')) => {
            HostPrefix::Unsaved
        }
        None => HostPrefix::None,
    }
}

/// `config.toml` and `hosts.toml`, read the way commands read them; `None` when either will not.
fn configuration() -> Option<(Config, Hosts)> {
    #[cfg(test)]
    if crate::runtime::testing::active() {
        return crate::runtime::testing::config().ok();
    }
    let config = Config::load(&crate::env::PROCESS).ok()?;
    let hosts = Hosts::load_at(&config.hosts_path()).ok()?;
    Some((config, hosts))
}

/// The candidates of a source read on this machine.
fn local(source: Source, ctx: &Context) -> Vec<Item> {
    match source {
        Source::Host => configuration().map_or_else(Vec::new, |(_, hosts)| {
            hosts
                .hosts()
                .iter()
                .map(|h| {
                    let logins: Vec<&str> = h.logins.iter().map(|l| l.user.as_str()).collect();
                    Item::new(h.name.to_string(), logins.join(", "))
                })
                .collect()
        }),
        Source::Login => configuration().map_or_else(Vec::new, |(_, mut hosts)| {
            // The host the command would use: `--host`, `$FJO_HOST`, `-R`, `$FJO_REPO`, the
            // checkout's remote, `hosts.toml`, as `runtime::locate` decides for every command.
            let git = crate::runtime::work_dir_git();
            let env = &crate::env::PROCESS;
            let Ok((selected, _)) =
                crate::runtime::locate(&ctx.globals, &mut hosts, git.as_ref(), env)
            else {
                return Vec::new();
            };
            let Some(entry) = hosts.get(&selected.host) else { return Vec::new() };
            entry
                .logins
                .iter()
                .map(|l| {
                    let active = entry.active_login.as_deref() == Some(l.user.as_str());
                    Item::new(l.user.clone(), if active { "(active)" } else { "" })
                })
                .collect()
        }),
        Source::Alias => alias_items(),
        Source::HelpTopic => {
            let topics =
                crate::cmd::help::Topic::ALL.iter().map(|t| Item::new(t.name(), t.summary()));
            let commands = super::root()
                .get_subcommands()
                .filter(|c| !c.is_hide_set())
                .map(|c| {
                    Item::new(
                        c.get_name(),
                        c.get_about().map(ToString::to_string).unwrap_or_default(),
                    )
                })
                .collect::<Vec<_>>();
            topics.chain(commands).collect()
        }
        Source::Fields => crate::cmd::schema::SCHEMA
            .iter()
            .find(|(leaf, _)| *leaf == ctx.leaf)
            .map(|(_, table)| table.specs().into_iter().map(|f| Item::new(f.name, f.doc)).collect())
            .unwrap_or_default(),
        Source::Remote => remotes()
            .into_iter()
            .map(|r| {
                let url = r
                    .fetch
                    .as_deref()
                    .map(forgejo_core::http::redact::without_credentials)
                    .unwrap_or_default();
                Item::new(r.name, url)
            })
            .collect(),
        Source::Repo
        | Source::Owner
        | Source::Org
        | Source::Team
        | Source::TeamRef
        | Source::User
        | Source::Principal
        | Source::Issue
        | Source::Pull
        | Source::Label
        | Source::Milestone
        | Source::Branch
        | Source::Tag
        | Source::Revision
        | Source::Release
        | Source::Workflow
        | Source::Run
        | Source::Secret
        | Source::Variable
        | Source::Project
        | Source::PushMirror
        | Source::Listed(_) => local_part(source, ctx),
    }
}

/// The user's aliases, each with its expansion; never the hidden built-in `tea` ones, nor one a
/// command of the same name now hides. Read from `config.toml` alone, so a `hosts.toml` that will
/// not load hides no alias.
pub fn alias_items() -> Vec<Item> {
    let Ok(config) = crate::cmd::auth::common::Setup::load_config() else { return Vec::new() };
    config
        .aliases()
        .into_iter()
        .filter(|(name, _)| !crate::cmd::alias::is_command(name))
        .map(|(name, exp)| Item::new(name, format!("alias: {exp}")))
        .collect()
}

/// What an instance source can offer before asking the instance: the checkout's own
/// repositories, local branches, `@me`.
fn local_part(source: Source, ctx: &Context) -> Vec<Item> {
    match source {
        Source::Repo => checkout_repos(ctx),
        Source::Branch | Source::Revision => local_branches(),
        Source::User | Source::Principal => vec![Item::new("@me", "you")],
        Source::Host
        | Source::Login
        | Source::Alias
        | Source::HelpTopic
        | Source::Fields
        | Source::Remote
        | Source::Owner
        | Source::Org
        | Source::Team
        | Source::TeamRef
        | Source::Issue
        | Source::Pull
        | Source::Label
        | Source::Milestone
        | Source::Tag
        | Source::Release
        | Source::Workflow
        | Source::Run
        | Source::Secret
        | Source::Variable
        | Source::Project
        | Source::PushMirror
        | Source::Listed(_) => Vec::new(),
    }
}

fn remotes() -> Vec<forgejo_core::context::git::Remote> {
    crate::runtime::work_dir_git().remotes().unwrap_or_default()
}

/// Each remote of the checkout that is on a saved host: `owner/name` on the host the command
/// would use, `host/owner/name` (the host as saved, as `-R` takes it) on any other.
fn checkout_repos(ctx: &Context) -> Vec<Item> {
    let Some((_, mut hosts)) = configuration() else { return Vec::new() };
    let git = crate::runtime::work_dir_git();
    let selected =
        crate::runtime::locate(&ctx.globals, &mut hosts, git.as_ref(), &crate::env::PROCESS)
            .ok()
            .map(|(chosen, _)| chosen.host);
    let targets = hosts.remote_targets();
    git.remotes()
        .unwrap_or_default()
        .into_iter()
        .filter_map(|r| {
            let url = r.fetch.as_deref()?;
            match forgejo_core::context::remote_url::resolve(url, &targets) {
                forgejo_core::context::remote_url::Resolution::Matched { slug, host } => {
                    let value = match selected.as_ref() == Some(host) {
                        true => slug.to_string(),
                        false => format!("{host}/{slug}"),
                    };
                    Some(Item::new(value, format!("remote {} on {host}", r.name)))
                }
                _ => None,
            }
        })
        .collect()
}

/// The checkout's local branches.
fn local_branches() -> Vec<Item> {
    let git = crate::runtime::work_dir_git();
    let out = git
        .stdout_of(&["for-each-ref", "--format=%(refname:short)", "refs/heads"])
        .unwrap_or_default();
    out.lines().filter(|l| !l.is_empty()).map(|b| Item::new(b, "local branch")).collect()
}

#[cfg(test)]
mod tests;
