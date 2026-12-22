//! `fjo issue` — issues.
//!
//! Every subcommand here earns its place under `docs/porcelain-conventions.md`: the repository
//! is inferred, `@me` is resolved, labels and milestones are named rather than numbered, and
//! `create`/`edit` orchestrate several calls. What layer 2 cannot do is the point — `fjo raw
//! issue create-issue` needs a milestone *id* and label *ids*, which nobody has memorised.
//!
//! # What Forgejo's API cannot do, and so neither can this
//!
//! `gh issue` has two verbs with no Forgejo endpoint behind them: `transfer` and `develop`. They
//! are deliberately absent rather than present-and-failing: a subcommand that exists and
//! always errors is worse than one that was never offered, because it survives into scripts.
//! The group's `--help` says so, so the absence is discoverable without reading this file.
//!
//! # What Forgejo can do that GitHub cannot
//!
//! Issue **dependencies** and **pinning with a position**, both exposed here:
//!
//! ```text
//! fjo issue depends list 42            # what blocks #42, and what #42 blocks
//! fjo issue depends add 42 --blocked-by 7
//! fjo issue pin 42 --position 1
//! ```
//!
//! The two directions are separate endpoints and they are easy to confuse:
//! `/issues/42/dependencies` is *what blocks 42*, `/issues/42/blocks` is *what 42 blocks*.
//! `--blocked-by` and `--blocks` name the direction the way a human says it out loud.

pub mod attachment;
pub mod board;
pub mod comment;
mod form;
pub mod label_edit;
pub mod list;
pub mod lock;
pub mod meta;
pub mod ops;
pub mod shared;
pub mod state;
pub mod template;
pub mod timeline;

use clap::{Args as ClapArgs, Subcommand};
use forgejo_core::Result;
use forgejo_core::types::ids::IssueIndex;

use crate::global::GlobalOpts;

use crate::args::{DueDay, EndBound, IssueKind, StateFilter, TimeBound, UserArg, YesArg};

#[derive(Debug, ClapArgs)]
#[command(long_about = LONG_ABOUT)]
pub struct Args {
    #[command(subcommand)]
    pub command: Cmd,
}

const LONG_ABOUT: &str = "\
Manage issues, including dependencies and pinned issues.

The API does not support moving issues between repositories, or creating branches
from issues.

  fjo issue list -s all -l bug
  fjo issue list --no-assignee --since 7d
  fjo issue create --title 'It broke' -b 'here is how' -a @me -m 1.0
  fjo issue create --title 'Then this' --deadline 2026-12-31 --blocked-by 41
  fjo issue view 42 --comments
  fjo issue edit 42 --add-label bug --remove-assignee @me
  fjo issue close 42 43 44 -c 'duplicate of #41'
  fjo issue lock 42 -r resolved
  fjo issue depends add 42 --blocked-by 7";

#[derive(Debug, Subcommand)]
pub enum Cmd {
    /// Create an issue
    Create(CreateArgs),
    /// List issues in a repository
    List(ListArgs),
    /// Show one issue
    View(ViewArgs),
    /// Close one or more issues
    Close(CloseArgs),
    /// Reopen one or more closed issues
    Reopen(TargetsArgs),
    /// Add a comment to an issue, or edit or delete one
    #[command(long_about = "\
Add a comment to an issue, or edit or delete one that is there.

Use -b for text, -F for a file (- for stdin), or -e to open an editor. A comment
to edit or delete is named by its id, as `fjo issue view --comments` prints it,
or is your last one. --attachment adds files to the comment that is written.

  fjo issue comment 42 -b 'fixed on main'
  fjo issue comment 42 -b 'it looks like this' --attachment shot.png
  fjo issue comment 42 --edit-last -e
  fjo issue comment 42 --delete 1234")]
    Comment(CommentArgs),
    /// Change an issue: its text, labels, assignees, milestone, due date, dependencies or board
    Edit(EditArgs),
    /// Delete one or more issues permanently
    Delete(DeleteArgs),
    /// Pin an issue, optionally at a position
    Pin(PinArgs),
    /// Unpin an issue
    Unpin(TargetArgs),
    /// The templates a repository has for new issues
    #[command(
        subcommand,
        long_about = "\
The templates a repository has for new issues, for `fjo issue create -T`.

A YAML template is a form. `view` prints it as text to fill in, which
`fjo issue create -F` takes.

  fjo issue template list
  fjo issue template view 'Bug report' > bug.md
  fjo issue create --title 'It broke' -T 'Bug report' -F bug.md"
    )]
    Template(template::TemplateCmd),
    #[command(about = "Show what happened on an issue, oldest first")]
    Timeline(TimelineArgs),
    /// Lock the conversation on one or more issues, so only collaborators can comment
    Lock(LockArgs),
    /// Unlock the conversation on one or more issues
    Unlock(TargetsArgs),
    /// Issue dependencies
    #[command(subcommand)]
    Depends(DependsCmd),
    /// Files attached to an issue, or to a comment on it
    #[command(
        subcommand,
        long_about = "\
Files attached to an issue, or with --comment to a comment on it.

  fjo issue attachment upload 42 crash.log screenshot.png
  fjo issue attachment upload 42 crash.log --clobber
  fjo issue attachment download 42 '*.log' -D logs
  fjo issue attachment edit 42 crash.log --name crash-17.log
  fjo issue attachment delete 42 --comment 1234 crash.log"
    )]
    Attachment(attachment::AttachmentCmd<TargetArgs>),
}

/// Just an issue number, for the verbs that need nothing else.
#[derive(Debug, ClapArgs)]
pub struct TargetArgs {
    /// Issue number, as you would write it: 42 or '#42'
    #[arg(value_name = "NUMBER", value_parser = crate::args::refusing::<IssueIndex>)]
    pub number: IssueIndex,
}

/// Issue numbers, for the verbs that act on each.
#[derive(Debug, ClapArgs)]
pub struct TargetsArgs {
    /// Issue numbers, as you would write them: 42 or '#42'. All are checked before any is changed
    #[arg(
        value_name = "NUMBER",
        required = true,
        num_args = 1..,
        value_parser = crate::args::refusing::<IssueIndex>
    )]
    pub numbers: Vec<IssueIndex>,
}

#[derive(Debug, ClapArgs)]
pub struct CreateArgs {
    /// Issue title. Prompted for when omitted and both streams are terminals
    #[arg(long, value_name = "TITLE")]
    pub title: Option<String>,

    /// Issue body
    #[arg(short = 'b', long, value_name = "TEXT")]
    pub body: Option<String>,

    /// Read the body from a file; '-' reads stdin
    #[arg(short = 'F', long = "body-file", value_name = "FILE")]
    pub body_file: Option<String>,

    /// Compose in the editor; the first line is the title
    #[arg(short = 'e', long)]
    pub editor: bool,

    /// Open the browser's new-issue form instead of creating one
    #[arg(short = 'w', long)]
    pub web: bool,

    /// Assign a user; '@me' is you. Repeatable
    #[arg(short = 'a', long, value_name = "USER")]
    pub assignee: Vec<UserArg>,

    /// Add a label by name. Repeatable
    #[arg(short = 'l', long, value_name = "NAME")]
    pub label: Vec<String>,

    /// Milestone, by title
    #[arg(short = 'm', long, value_name = "TITLE")]
    pub milestone: Option<String>,

    /// Due date: YYYY-MM-DD, or an RFC 3339 timestamp, of which the date is kept
    #[arg(long, value_name = "DATE")]
    pub deadline: Option<DueDay>,

    /// Branch, or commit by its full SHA, the issue refers to; a tag is refs/tags/NAME
    #[arg(long = "ref", value_name = "BRANCH")]
    pub refers_to: Option<meta::IssueRef>,

    #[command(flatten)]
    pub links: meta::LinksArg,

    /// Put it on this project board, by title: the repository's, or else its owner's
    #[arg(short = 'p', long, value_name = "TITLE")]
    pub project: Option<String>,

    #[command(flatten)]
    pub attach: attachment::AttachArg,

    /// Start from a repository issue template, by name or file name
    ///
    /// The fields of a YAML form are asked one by one on a terminal. Elsewhere, write the form out
    /// with `fjo issue template view`, fill it in and pass it with -F, or use -e.
    #[arg(short = 'T', value_name = "NAME")]
    pub template: Option<String>,

    /// Restore a draft written by an earlier failed run
    #[arg(long, value_name = "FILE")]
    pub recover: Option<std::path::PathBuf>,
}

#[derive(Debug, ClapArgs)]
pub struct ListArgs {
    /// Which issues to show
    #[arg(short = 's', long, value_enum, default_value_t = StateFilter::Open)]
    pub state: StateFilter,

    /// Issues, pull requests, or both
    #[arg(long, value_enum, default_value_t = IssueKind::Issues)]
    pub kind: IssueKind,

    /// Only issues assigned to this user; '@me' is you
    #[arg(short = 'a', long, value_name = "USER")]
    pub assignee: Option<UserArg>,

    /// Only issues nobody is assigned to
    #[arg(long, conflicts_with = "assignee")]
    pub no_assignee: bool,

    /// Only issues opened by this user; '@me' is you
    #[arg(short = 'A', long, value_name = "USER")]
    pub author: Option<UserArg>,

    /// Only issues that mention this user; '@me' is you
    #[arg(long, value_name = "USER")]
    pub mention: Option<UserArg>,

    /// Only issues with this label, upper and lower case as it is written. Repeatable
    #[arg(short = 'l', long, value_name = "NAME")]
    pub label: Vec<String>,

    /// Only issues in this milestone, by title. Repeatable: in any of them
    #[arg(short = 'm', long, value_name = "TITLE")]
    pub milestone: Vec<String>,

    /// Only issues updated since: a date, an RFC 3339 instant, or a duration ago (7d)
    #[arg(long, value_name = "WHEN")]
    pub since: Option<TimeBound>,

    /// Only issues last updated up to this point, as --since takes; a date includes that day
    #[arg(long, value_name = "WHEN")]
    pub until: Option<EndBound>,

    /// Search issue titles and bodies
    #[arg(short = 'S', long, value_name = "QUERY")]
    pub search: Option<String>,

    /// Open the issue list in a browser
    #[arg(short = 'w', long)]
    pub web: bool,
}

#[derive(Debug, ClapArgs)]
pub struct ViewArgs {
    #[command(flatten)]
    pub target: TargetArgs,

    /// Also show the issue's comments
    #[arg(short = 'c', long)]
    pub comments: bool,

    /// Open the issue in a browser
    #[arg(short = 'w', long)]
    pub web: bool,
}

#[derive(Debug, ClapArgs)]
pub struct CloseArgs {
    #[command(flatten)]
    pub targets: TargetsArgs,

    /// Leave a comment on each before closing it
    #[arg(short = 'c', long, value_name = "TEXT")]
    pub comment: Option<String>,
}

#[derive(Debug, ClapArgs)]
pub struct CommentArgs {
    #[command(flatten)]
    pub target: TargetArgs,

    #[command(flatten)]
    pub opts: comment::CommentOpts,

    /// Open the issue in a browser to comment there
    #[arg(short = 'w', long)]
    pub web: bool,
}

#[derive(Debug, ClapArgs)]
pub struct EditArgs {
    #[command(flatten)]
    pub target: TargetArgs,

    /// New title
    #[arg(long, value_name = "TITLE")]
    pub title: Option<String>,

    /// New body
    #[arg(short = 'b', long, value_name = "TEXT")]
    pub body: Option<String>,

    /// Read the new body from a file; '-' reads stdin
    #[arg(short = 'F', long = "body-file", value_name = "FILE")]
    pub body_file: Option<String>,

    /// Edit title and body in the editor, prefilled with the current ones
    #[arg(short = 'e', long)]
    pub editor: bool,

    /// Add a label. Repeatable
    #[arg(long, value_name = "NAME")]
    pub add_label: Vec<String>,

    /// Remove a label. Repeatable
    #[arg(long, value_name = "NAME")]
    pub remove_label: Vec<String>,

    /// Add an assignee; '@me' is you. Repeatable
    #[arg(long, value_name = "USER")]
    pub add_assignee: Vec<UserArg>,

    /// Remove an assignee; '@me' is you. Repeatable
    #[arg(long, value_name = "USER")]
    pub remove_assignee: Vec<UserArg>,

    /// Set the milestone, by title
    #[arg(short = 'm', long, value_name = "TITLE")]
    pub milestone: Option<String>,

    /// Clear the milestone
    #[arg(long, conflicts_with = "milestone")]
    pub remove_milestone: bool,

    #[command(flatten)]
    pub due: meta::DueEdit,

    #[command(flatten)]
    pub refers_to: meta::RefEdit,

    #[command(flatten)]
    pub links: meta::LinksEdit,

    #[command(flatten)]
    pub board: board::BoardEdit,
}

#[derive(Debug, ClapArgs)]
pub struct DeleteArgs {
    #[command(flatten)]
    pub targets: TargetsArgs,

    #[command(flatten)]
    pub yes: YesArg,
}

#[derive(Debug, ClapArgs)]
#[command(long_about = "\
Show what happened on an issue, oldest first: comments, labels, assignments,
state changes, references and the rest.

--json has the text of the comments as well.

  fjo issue timeline 42
  fjo issue timeline 42 --since 7d")]
pub struct TimelineArgs {
    #[command(flatten)]
    pub target: TargetArgs,

    #[command(flatten)]
    pub opts: timeline::Opts,
}

#[derive(Debug, ClapArgs)]
pub struct LockArgs {
    #[command(flatten)]
    pub targets: TargetsArgs,

    #[command(flatten)]
    pub reason: lock::ReasonArg,
}

#[derive(Debug, ClapArgs)]
pub struct PinArgs {
    #[command(flatten)]
    pub target: TargetArgs,

    /// Move the pin to this position, 1 being first. Forgejo-only
    #[arg(long, value_name = "N")]
    pub position: Option<i64>,
}

#[derive(Debug, Subcommand)]
pub enum DependsCmd {
    /// List what blocks an issue and what it blocks
    List(TargetArgs),
    /// Record a dependency
    Add(DependsArgs),
    /// Remove a dependency
    Remove(DependsArgs),
}

#[derive(Debug, ClapArgs)]
#[command(group(clap::ArgGroup::new("direction").required(true).args(["blocked_by", "blocks"])))]
pub struct DependsArgs {
    #[command(flatten)]
    pub target: TargetArgs,

    /// The other issue must be finished first
    #[arg(long, value_name = "NUMBER", value_parser = crate::args::refusing::<IssueIndex>)]
    pub blocked_by: Option<IssueIndex>,

    /// This issue must be finished before the other one
    #[arg(long, value_name = "NUMBER", value_parser = crate::args::refusing::<IssueIndex>)]
    pub blocks: Option<IssueIndex>,
}

pub fn run(globals: &GlobalOpts, args: &Args) -> Result<()> {
    ops::run(globals, args)
}
