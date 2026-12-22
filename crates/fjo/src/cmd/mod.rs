//! Layer 3: the hand-written, `gh`-shaped commands.
//!
//! Layer 2 (`fjo raw`) already reaches all 506 operations, so a command belongs here only if
//! it is *nicer* than layer 2 — by inferring the repository, orchestrating several calls,
//! prompting when something is missing, or rendering better than pretty-printed JSON. See
//! `docs/porcelain-conventions.md`, which is binding.
//!
//! Each group owns one module and follows the same shape as [`crate::api`] and [`crate::raw`]:
//! a `run` that is synchronous on the outside and enters `runtime::block_on` internally, so no
//! caller has to care that the client is async.
//!
//! Plumbing that is genuinely common to every group — field tables, the
//! `--json`/`--jq`/`--template` triad, pagination caps, prompting, the stderr note — lives in
//! [`support`]. It exists because six groups each grew a private copy while this file was
//! frozen; see that module's docs. A helper that needs an `Issue`, a `PullRequest` or a `Label`
//! is domain code and stays with its group.
//!
//! Groups whose module still holds a stub answer with a "not implemented yet" that names the
//! `fjo raw` command doing the same job. That is deliberate: every endpoint already works, so
//! an unimplemented porcelain command is a missing convenience, never a missing capability.

pub mod activity;
pub mod admin;
pub mod alias;
pub mod auth;
pub(crate) mod avatar;
pub mod block;
pub mod branch;
pub mod browse;
pub mod ci;
pub mod commit;
pub mod completion;
pub mod config;
pub mod conversation;
pub mod deploy_key;
pub mod diff_view;
pub mod doctor;
#[cfg(test)]
mod dry_run_tests;
#[cfg(test)]
mod exact_name_tests;
pub mod git_hook;
pub mod help;
pub mod issue;
pub mod label;
#[cfg(test)]
mod left_undone_tests;
#[cfg(test)]
mod long_help_tests;
pub mod man;
pub mod milestone;
pub mod mirror;
pub mod nodeinfo;
#[cfg(test)]
mod not_found_tests;
pub mod notification;
pub mod org;
pub mod package;
pub mod policy;
pub mod pr;
pub mod project;
pub mod protection;
pub mod quota;
pub mod reaction;
pub mod release;
pub(crate) mod renamed;
pub mod repo;
pub mod run;
pub mod runner;
pub(crate) use run::run_ref;
pub mod schema;
pub mod search;
pub mod secret;
pub mod status;
pub mod status_checks;
pub mod stopwatch;
pub mod support;
pub mod tag;
pub mod team;
pub mod times;
pub mod topic;
pub mod transfer;
pub mod upgrade;
pub mod user;
pub mod variable;
pub mod webhook;
pub mod wiki;
pub mod workflow;

use clap::Subcommand;
use forgejo_core::Result;

use crate::global::GlobalOpts;

/// Every layer-3 group.
///
/// A doc comment here or on any other variant hides the `long_about` of the arguments it holds, so
/// a group with one says its line with `about`. `long_help_tests` checks the whole tree.
#[derive(Debug, Subcommand)]
pub enum Porcelain {
    /// Authenticate with a Forgejo instance
    #[command(name = "auth")]
    Auth(auth::Args),
    /// Read and write fjo's configuration
    #[command(name = "config")]
    Config(config::Args),
    /// Shortcuts for commands you run often
    #[command(name = "alias")]
    Alias(alias::Args),
    /// Generate a shell completion script
    #[command(name = "completion")]
    Completion(completion::Args),
    /// Check that fjo is set up to work here
    #[command(name = "doctor")]
    Doctor(doctor::Args),
    /// Replace this fjo with the newest release
    #[command(name = "upgrade", long_about = upgrade::LONG_HELP)]
    Upgrade(upgrade::Args),
    /// What needs your attention across your repositories
    #[command(name = "status")]
    Status(status::Args),
    /// Repositories: create, clone, fork, view, transfer
    #[command(name = "repo")]
    Repo(repo::Args),
    /// Pull requests, including AGit
    #[command(name = "pr")]
    Pr(pr::Args),
    #[command(name = "issue", about = "Issues")]
    Issue(issue::Args),
    #[command(name = "label", about = "Labels")]
    Label(label::Args),
    #[command(name = "milestone", about = "Milestones")]
    Milestone(milestone::Args),
    #[command(name = "project", about = "Project boards (kanban)")]
    Project(project::Args),
    #[command(name = "release", about = "Releases and their assets")]
    Release(release::Args),
    #[command(name = "branch", about = "Branches on the server, and the rules that protect them")]
    Branch(branch::Args),
    #[command(
        name = "tag",
        about = "Tags on the server, and the rules that say who may create them"
    )]
    Tag(tag::Args),
    #[command(name = "commit", about = "Commits: list, view, diff, compare, CI status")]
    Commit(commit::Args),
    /// Forgejo Actions runs
    #[command(name = "run")]
    Run(run::Args),
    /// Actions runners at repository, org, user and global scope
    #[command(name = "runner")]
    Runner(runner::Args),
    /// CI status and logs for a pull request, branch or commit
    #[command(name = "ci", long_about = ci::LONG_ABOUT)]
    Ci(ci::Args),
    /// Forgejo Actions workflows
    #[command(name = "workflow")]
    Workflow(workflow::Args),
    /// Actions secrets
    #[command(name = "secret")]
    Secret(secret::Args),
    /// Actions variables
    #[command(name = "variable")]
    Variable(variable::Args),
    /// Organizations
    #[command(name = "org")]
    Org(org::Args),
    /// Teams
    #[command(name = "team")]
    Team(team::Args),
    /// Users, keys and tokens
    #[command(name = "user")]
    User(user::Args),
    /// Notification threads
    #[command(name = "notification")]
    Notification(notification::Args),
    /// Search repositories, issues and users
    #[command(name = "search")]
    Search(search::Args),
    #[command(name = "browse", about = "Open a repository or resource in a browser")]
    Browse(browse::Args),
    #[command(
        name = "activity",
        about = "What happened around you, a user, an organization or a team"
    )]
    Activity(activity::Args),
    #[command(name = "times", about = "Tracked time on issues")]
    Times(times::Args),
    #[command(name = "stopwatch", about = "A running timer on an issue")]
    Stopwatch(stopwatch::Args),
    #[command(name = "wiki", about = "Wiki pages and revisions")]
    Wiki(wiki::Args),
    #[command(name = "mirror", about = "Push and pull mirrors")]
    Mirror(mirror::Args),
    #[command(name = "quota", about = "Storage quotas")]
    Quota(quota::Args),
    #[command(name = "package", about = "The package registry")]
    Package(package::Args),
    #[command(name = "nodeinfo", about = "What kind of instance this is")]
    Nodeinfo(nodeinfo::Args),
    /// Webhooks at repository, org, user and global scope
    #[command(name = "webhook")]
    Webhook(webhook::Args),
    /// Deploy keys
    #[command(name = "deploy-key")]
    DeployKey(deploy_key::Args),
    /// Server-side Git hooks
    #[command(name = "git-hook")]
    GitHook(git_hook::Args),
    /// Repository topics
    #[command(name = "topic")]
    Topic(topic::Args),
    /// Reactions on issues and comments
    #[command(name = "reaction")]
    Reaction(reaction::Args),
    /// Blocking users
    #[command(name = "block")]
    Block(block::Args),
    /// Repository transfer offers
    #[command(name = "transfer")]
    Transfer(transfer::Args),
    /// Instance administration
    #[command(name = "admin")]
    Admin(admin::Args),
    /// Help for a command, or a topic: environment, exit-codes, formatting
    #[command(name = "help")]
    Help(help::Args),
    /// The fields --json and --csv select, for every command, as JSON
    #[command(name = "schema")]
    Schema(schema::Args),
    /// Manual pages, as roff
    #[command(name = "man")]
    Man(man::Args),
}

impl Porcelain {
    pub fn run(&self, globals: &GlobalOpts) -> Result<()> {
        support::interact::rescue(self.group(globals))
    }

    fn group(&self, globals: &GlobalOpts) -> Result<()> {
        match self {
            Self::Auth(a) => auth::run(globals, a),
            Self::Config(a) => config::run(globals, a),
            Self::Alias(a) => alias::run(globals, a),
            Self::Completion(a) => completion::run(globals, a),
            Self::Doctor(a) => doctor::run(globals, a),
            Self::Upgrade(a) => upgrade::run(globals, a),
            Self::Status(a) => status::run(globals, a),
            Self::Repo(a) => repo::run(globals, a),
            Self::Pr(a) => pr::run(globals, a),
            Self::Issue(a) => issue::run(globals, a),
            Self::Label(a) => label::run(globals, a),
            Self::Milestone(a) => milestone::run(globals, a),
            Self::Project(a) => project::run(globals, a),
            Self::Release(a) => release::run(globals, a),
            Self::Branch(a) => branch::run(globals, a),
            Self::Tag(a) => tag::run(globals, a),
            Self::Commit(a) => commit::run(globals, a),
            Self::Run(a) => run::run(globals, a),
            Self::Runner(a) => runner::run(globals, a),
            Self::Ci(a) => ci::run(globals, a),
            Self::Workflow(a) => workflow::run(globals, a),
            Self::Secret(a) => secret::run(globals, a),
            Self::Variable(a) => variable::run(globals, a),
            Self::Org(a) => org::run(globals, a),
            Self::Team(a) => team::run(globals, a),
            Self::User(a) => user::run(globals, a),
            Self::Notification(a) => notification::run(globals, a),
            Self::Search(a) => search::run(globals, a),
            Self::Browse(a) => browse::run(globals, a),
            Self::Activity(a) => activity::run(globals, a),
            Self::Times(a) => times::run(globals, a),
            Self::Stopwatch(a) => stopwatch::run(globals, a),
            Self::Wiki(a) => wiki::run(globals, a),
            Self::Mirror(a) => mirror::run(globals, a),
            Self::Quota(a) => quota::run(globals, a),
            Self::Package(a) => package::run(globals, a),
            Self::Nodeinfo(a) => nodeinfo::run(globals, a),
            Self::Webhook(a) => webhook::run(globals, a),
            Self::DeployKey(a) => deploy_key::run(globals, a),
            Self::GitHook(a) => git_hook::run(globals, a),
            Self::Topic(a) => topic::run(globals, a),
            Self::Reaction(a) => reaction::run(globals, a),
            Self::Block(a) => block::run(globals, a),
            Self::Transfer(a) => transfer::run(globals, a),
            Self::Admin(a) => admin::run(globals, a),
            Self::Help(a) => help::run(globals, a),
            Self::Schema(a) => schema::run(globals, a),
            Self::Man(a) => man::run(globals, a),
        }
    }
}
