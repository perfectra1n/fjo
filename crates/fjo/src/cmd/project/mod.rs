//! `fjo project` — Forgejo's kanban boards.
//!
//! These are layer 0 commands: Projects has no REST API, so every one of them speaks to
//! Forgejo's web routes with a session cookie. See `docs/layers.md`.
//!
//! What this adds over `fjo web`, which can reach the same routes: **everything is named by
//! title.** Forgejo's project routes are all `/projects/{id}/{columnID}`, and nobody knows that
//! a board called `Roadmap` is id 3 or that its `Done` column is id 12. The same reasoning put
//! `milestone_by_title` behind `fjo milestone`, and the same corollary applies — an ambiguous
//! title is refused with the matches listed, never guessed, because Forgejo is perfectly happy
//! to hold two boards called `Roadmap`.
//!
//! All markup knowledge lives in [`parse`]. Nothing here names a tag, a class or an attribute.

pub mod ops;
pub mod parse;

use clap::{Args as ClapArgs, Subcommand, ValueEnum};

use forgejo_core::error::render::Command;
use forgejo_core::error::{Result, usage};
use forgejo_core::types::ids::{IssueId, IssueIndex, ProjectId};

pub use parse::{Board, Card, Column, ProjectRef, parse_board, parse_index, parse_issue_id};

use crate::args::{ColorEdit, StateFilter, YesArg};
use crate::cmd::support::resolve::Matching;
use crate::cmd::support::steps::Steps;
use crate::cmd::support::targets::Plan;
use crate::cmd::support::{self, Emit, FieldTable, Prepared, Shown, Window};
use crate::global::GlobalOpts;
use crate::output::project::{FieldKind, FieldSpec};
use crate::runtime::Runtime;
use ops::{By, Scope};

#[derive(Debug, ClapArgs)]
#[command(long_about = LONG_ABOUT)]
pub struct Args {
    #[command(subcommand)]
    pub command: Cmd,
}

const LONG_ABOUT: &str = "\
Manage project boards (kanban).

Boards are named by title, not by id. Titles match ignoring case, an exact
match wins, and an ambiguous title is refused rather than guessed. `edit` and
`delete` take the exact title. Closed boards are searched too, so closing one
does not make it unreachable.

These are web-only routes: Forgejo has no REST API for projects, so they
need a session rather than a token. Sign in with
`fjo auth login --with-password`.

  fjo project list
  fjo project view Roadmap
  fjo project edit Roadmap --title 'Roadmap 2027' --card-type text-only
  fjo project card move 42 --to Done
  fjo project card remove 42
  fjo project close Q1 Q2";

#[derive(Debug, Subcommand)]
pub enum Cmd {
    /// List boards
    List(ListArgs),
    /// Show a board's columns and cards
    View(ViewArgs),
    /// Create a board
    Create(CreateArgs),
    /// Change a board's title, description or card type
    Edit(EditArgs),
    /// Close boards
    Close(TargetsArgs),
    /// Reopen closed boards
    Reopen(TargetsArgs),
    /// Delete boards
    Delete(DeleteArgs),
    /// Columns on a board
    #[command(subcommand)]
    Column(ColumnCmd),
    /// Cards (issues) on a board
    #[command(subcommand)]
    Card(CardCmd),
}

/// Which starter columns a new board gets.
#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum)]
pub enum Template {
    /// No columns
    None,
    /// Backlog, To Do, In Progress, Done
    BasicKanban,
    /// Forgejo's bug-triage layout
    BugTriage,
}

impl Template {
    /// The `template_type` form value. Forgejo 17 reads it as a string, validated against these
    /// three names (`modules/project` `APITemplateType`); 16 read the bare enum number, and a
    /// number sent to 17 fails validation and comes back as a 500.
    fn wire(self) -> &'static str {
        match self {
            Self::None => "none",
            Self::BasicKanban => "basic_kanban",
            Self::BugTriage => "bug_triage",
        }
    }
}

/// How a board shows its cards.
#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum)]
pub enum CardType {
    /// Titles only
    TextOnly,
    /// Titles, with the images attached to each issue
    ImagesAndText,
}

impl CardType {
    /// The `card_type` form value, of which [`Template::wire`] says the same.
    fn wire(self) -> &'static str {
        match self {
            Self::TextOnly => "text_only",
            Self::ImagesAndText => "images_and_text",
        }
    }
}

/// Where the boards live: a repository (the default) or an owner.
#[derive(Debug, ClapArgs)]
pub struct ScopeArgs {
    /// An organisation or user's boards instead of the repository's
    #[arg(long, value_name = "ORG", value_parser = crate::args::account_name)]
    pub owner: Option<String>,
}

#[derive(Debug, ClapArgs)]
pub struct ListArgs {
    /// Which boards to show
    #[arg(short = 's', long, value_enum, default_value_t = StateFilter::Open)]
    pub state: StateFilter,
    #[command(flatten)]
    pub scope: ScopeArgs,
}

/// A board, by title — or by id when two share a title.
#[derive(Debug, ClapArgs)]
pub struct NameArgs {
    /// Board title
    #[arg(value_name = "TITLE")]
    pub title: String,
    /// Pick by id, when a title is ambiguous
    #[arg(value_parser = crate::args::refusing::<ProjectId>, long, value_name = "ID")]
    pub id: Option<ProjectId>,
    #[command(flatten)]
    pub scope: ScopeArgs,
}

/// Boards, by title — or one by id when two share a title.
#[derive(Debug, ClapArgs)]
pub struct TargetsArgs {
    /// Board titles. All are checked before any is changed
    #[arg(value_name = "TITLE", required = true)]
    pub titles: Vec<String>,
    /// Pick by id, when a title is ambiguous. Only with one title
    #[arg(value_parser = crate::args::refusing::<ProjectId>, long, value_name = "ID")]
    pub id: Option<ProjectId>,
    #[command(flatten)]
    pub scope: ScopeArgs,
}

#[derive(Debug, ClapArgs)]
pub struct EditArgs {
    #[command(flatten)]
    pub name: NameArgs,
    /// New title
    // Not `title`, which is the id of the positional flattened in above.
    #[arg(long = "title", value_name = "TITLE")]
    pub new_title: Option<String>,
    /// New description
    #[arg(long, value_name = "TEXT")]
    pub description: Option<String>,
    /// How the board shows its cards
    #[arg(long, value_enum, value_name = "TYPE")]
    pub card_type: Option<CardType>,
}

#[derive(Debug, ClapArgs)]
pub struct ViewArgs {
    #[command(flatten)]
    pub name: NameArgs,
    /// Open the board in a browser instead
    #[arg(short = 'w', long)]
    pub web: bool,
}

#[derive(Debug, ClapArgs)]
pub struct CreateArgs {
    /// Board title
    #[arg(value_name = "TITLE")]
    pub title: String,
    /// Description
    #[arg(long, value_name = "TEXT")]
    pub description: Option<String>,
    /// Starter columns
    ///
    /// Named `--from-template` and not `--template` because the global `-t/--template` already
    /// owns that name, and clap answers a duplicate long name with a **panic** rather than an
    /// error — so the collision crashes on an ordinary command line instead of printing usage.
    /// `repo create --from-template` exists for exactly this reason; see
    /// docs/porcelain-conventions.md.
    #[arg(long = "from-template", value_enum, default_value_t = Template::None)]
    pub template: Template,
    /// How the board shows its cards; images-and-text when omitted, as in the web UI
    #[arg(long, value_enum, value_name = "TYPE")]
    pub card_type: Option<CardType>,
    /// If there is a board of this title, change its description and card type to the ones given
    /// here instead of failing
    #[arg(long)]
    pub update_existing: bool,
    #[command(flatten)]
    pub scope: ScopeArgs,
}

#[derive(Debug, ClapArgs)]
pub struct DeleteArgs {
    #[command(flatten)]
    pub targets: TargetsArgs,
    #[command(flatten)]
    pub yes: YesArg,
}

#[derive(Debug, Subcommand)]
pub enum ColumnCmd {
    /// Add a column
    Add(ColumnAddArgs),
    /// Rename a column or change its colour
    Edit(ColumnEditArgs),
    /// Reorder a column
    Move(ColumnMoveArgs),
    /// Delete a column
    Delete(ColumnRefArgs),
}

#[derive(Debug, ClapArgs)]
pub struct ColumnEditArgs {
    /// Board title
    #[arg(value_name = "PROJECT")]
    pub project: String,
    /// Column to change
    #[arg(value_name = "COLUMN")]
    pub column: String,
    /// New title
    #[arg(long, value_name = "TITLE")]
    pub title: Option<String>,
    /// New colour, as `#rrggbb`; an empty value clears it (see `column add --hex` for why it is
    /// not `--color`)
    #[arg(long = "hex", value_name = "RRGGBB")]
    pub color: Option<ColorEdit>,
    #[command(flatten)]
    pub scope: ScopeArgs,
}

#[derive(Debug, ClapArgs)]
#[command(group = clap::ArgGroup::new("where").required(true).multiple(false))]
pub struct ColumnMoveArgs {
    /// Board title
    #[arg(value_name = "PROJECT")]
    pub project: String,
    /// Column to move
    #[arg(value_name = "COLUMN")]
    pub column: String,
    /// Put it before this column
    #[arg(long, value_name = "COLUMN", group = "where")]
    pub before: Option<String>,
    /// Put it after this column
    #[arg(long, value_name = "COLUMN", group = "where")]
    pub after: Option<String>,
    /// Put it first
    #[arg(long, group = "where")]
    pub first: bool,
    /// Put it last
    #[arg(long, group = "where")]
    pub last: bool,
    #[command(flatten)]
    pub scope: ScopeArgs,
}

#[derive(Debug, ClapArgs)]
pub struct ColumnAddArgs {
    /// Board title
    #[arg(value_name = "PROJECT")]
    pub project: String,
    /// New column's title
    #[arg(value_name = "TITLE")]
    pub title: String,
    /// The column's colour, as `#rrggbb`
    ///
    /// Named `--hex` and not `--color` because the global `--color` (when to colourise output)
    /// already owns that name, and a duplicate long name makes clap **panic** rather than error.
    /// `quota rules create --bytes` names the value type for the same reason; see
    /// docs/porcelain-conventions.md.
    // An empty value means no colour, as it does on `column edit`.
    #[arg(long = "hex", value_name = "RRGGBB")]
    pub color: Option<ColorEdit>,
    #[command(flatten)]
    pub scope: ScopeArgs,
}

#[derive(Debug, ClapArgs)]
pub struct ColumnRefArgs {
    /// Board title
    #[arg(value_name = "PROJECT")]
    pub project: String,
    /// Column title
    #[arg(value_name = "COLUMN")]
    pub column: String,
    #[command(flatten)]
    pub yes: YesArg,
    #[command(flatten)]
    pub scope: ScopeArgs,
}

#[derive(Debug, Subcommand)]
pub enum CardCmd {
    /// Put an issue on a board
    Add(CardAddArgs),
    /// Move an issue into a column
    Move(CardMoveArgs),
    /// Take an issue off the board it is on
    Remove(CardRemoveArgs),
}

#[derive(Debug, ClapArgs)]
pub struct CardAddArgs {
    /// Issue number
    #[arg(value_parser = crate::args::refusing::<IssueIndex>, value_name = "ISSUE")]
    pub issue: IssueIndex,
    /// Board title
    #[arg(long, value_name = "TITLE")]
    pub project: String,
    /// Column to place it in; defaults to the board's own default column
    #[arg(long, value_name = "COLUMN")]
    pub column: Option<String>,
    #[command(flatten)]
    pub scope: ScopeArgs,
}

#[derive(Debug, ClapArgs)]
pub struct CardMoveArgs {
    /// Issue number
    #[arg(value_parser = crate::args::refusing::<IssueIndex>, value_name = "ISSUE")]
    pub issue: IssueIndex,
    /// Column to move it into
    #[arg(long, value_name = "COLUMN")]
    pub to: String,
    /// Board title; inferred from the issue when omitted
    #[arg(long, value_name = "TITLE")]
    pub project: Option<String>,
    #[command(flatten)]
    pub scope: ScopeArgs,
}

#[derive(Debug, ClapArgs)]
pub struct CardRemoveArgs {
    /// Issue number
    #[arg(value_parser = crate::args::refusing::<IssueIndex>, value_name = "ISSUE")]
    pub issue: IssueIndex,
    /// Only if it is on this board
    #[arg(long, value_name = "TITLE")]
    pub project: Option<String>,
    /// Look for that board among an organisation or user's, not the repository's
    #[arg(long, value_name = "ORG", requires = "project", value_parser = crate::args::account_name)]
    pub owner: Option<String>,
}

/// The `--json` fields of `project list`: [`ProjectRef`]'s keys.
///
/// Declared here because the boards are read out of web pages, so there is no API operation to
/// take names from. A test holds both tables to what the types serialise.
pub const LIST_FIELDS: &[FieldSpec] = &[
    FieldSpec { name: "id", kind: FieldKind::Int, doc: "the board's id, as in its URL" },
    FieldSpec { name: "title", kind: FieldKind::Str, doc: "the board's title" },
    FieldSpec { name: "closed", kind: FieldKind::Bool, doc: "whether the board is closed" },
];

/// The `--json` fields of `project view`: [`Board`]'s keys.
pub const BOARD_FIELDS: &[FieldSpec] = &[
    FieldSpec { name: "id", kind: FieldKind::Int, doc: "the board's id, as in its URL" },
    FieldSpec { name: "title", kind: FieldKind::Str, doc: "the board's title" },
    FieldSpec {
        name: "columns",
        kind: FieldKind::Array(&FieldKind::Json),
        doc: "the columns in order, each with its id, title, color, sorting, default and cards",
    },
];

/// The field table `--json` resolves against.
fn fields_for(cmd: &Cmd) -> FieldTable {
    match cmd {
        Cmd::List(_) => FieldTable::Local(LIST_FIELDS),
        Cmd::View(_) => FieldTable::Local(BOARD_FIELDS),
        Cmd::Create(_)
        | Cmd::Edit(_)
        | Cmd::Close(_)
        | Cmd::Reopen(_)
        | Cmd::Delete(_)
        | Cmd::Column(_)
        | Cmd::Card(_) => FieldTable::Prose("this command prints a confirmation, not a document"),
    }
}

pub fn run(globals: &GlobalOpts, args: &Args) -> Result<()> {
    // Before the runtime, so a bare `fjo project list --json` lists the fields with no host,
    // no session and no request.
    let Prepared::Ready(emit) = Emit::prepare(globals, fields_for(&args.command))? else {
        return Ok(());
    };
    support::in_runtime(globals, emit, async |rt, emit| dispatch(rt, globals, args, emit).await)
}

async fn dispatch(
    rt: &mut Runtime,
    globals: &GlobalOpts,
    args: &Args,
    emit: &mut Emit,
) -> Result<()> {
    match &args.command {
        Cmd::List(a) => cmd_list(rt, globals, a, emit).await,
        Cmd::View(a) => cmd_view(rt, globals, a, emit).await,
        Cmd::Create(a) => cmd_create(rt, globals, a, emit).await,
        Cmd::Edit(a) => cmd_edit(rt, globals, a, emit).await,
        Cmd::Close(a) => set_state(rt, globals, a, "close", "closed", emit).await,
        Cmd::Reopen(a) => set_state(rt, globals, a, "open", "reopened", emit).await,
        Cmd::Delete(a) => cmd_delete(rt, globals, a, emit).await,
        Cmd::Column(c) => cmd_column(rt, globals, c, emit).await,
        Cmd::Card(c) => cmd_card(rt, globals, c, emit).await,
    }
}

async fn cmd_list(
    rt: &mut Runtime,
    globals: &GlobalOpts,
    a: &ListArgs,
    emit: &mut Emit,
) -> Result<()> {
    let scope = Scope::resolve(rt, globals, a.scope.owner.as_deref())?;
    let boards = Window::whole(globals).of_whole(ops::list(rt, &scope, a.state).await?);
    let shown = Shown::truncated("boards").total(boards.total).window(boards.window);
    let boards = boards.items;
    emit.list(&boards, shown, |table| {
        table.headers(["TITLE", "STATE", "ID"]);
        for b in &boards {
            table.row([
                b.title.clone(),
                if b.closed { "closed" } else { "open" }.to_owned(),
                b.id.to_string(),
            ]);
        }
    })
}

async fn cmd_view(
    rt: &mut Runtime,
    globals: &GlobalOpts,
    a: &ViewArgs,
    emit: &mut Emit,
) -> Result<()> {
    let scope = Scope::resolve(rt, globals, a.name.scope.owner.as_deref())?;
    let found = ops::find(rt, &scope, &a.name.title, By::TitleOrId(a.name.id)).await?;

    if a.web {
        // The WebClient already knows the instance's web root and has validated it; asking it
        // avoids a second way to build the same URL, which is a second way to get it wrong.
        let url = rt.web_client()?.url_for(&scope.board(found.id))?;
        return support::Interact::of(rt).open(&support::WebUrl::from_server(&url));
    }

    let board = ops::view(rt, &scope, found.id).await?;
    emit.one(&board, |table| {
        table.headers(["COLUMN", "ISSUE", "TITLE"]);
        for column in &board.columns {
            if column.cards.is_empty() {
                table.row([column.title.clone(), "-".to_owned(), "(empty)".to_owned()]);
                continue;
            }
            for card in &column.cards {
                table.row([column.title.clone(), format!("#{}", card.number), card.title.clone()]);
            }
        }
        table.banner(format!("{} — {} columns", board.title, board.columns.len()));
    })
}

async fn cmd_create(
    rt: &mut Runtime,
    globals: &GlobalOpts,
    a: &CreateArgs,
    emit: &mut Emit,
) -> Result<()> {
    let scope = Scope::resolve(rt, globals, a.scope.owner.as_deref())?;
    // Forgejo would make a second board of the same title, which only `--id` tells apart.
    let all = ops::list(rt, &scope, StateFilter::All).await?;
    let Some(board) = ops::taken(&all, &scope, &a.title)? else {
        let description = a.description.as_deref().unwrap_or_default();
        let card_type = a.card_type.unwrap_or(CardType::ImagesAndText);
        ops::create(rt, &scope, &a.title, description, a.template, card_type).await?;
        return emit.line(&format!("✓ created board {:?}", a.title));
    };
    if !a.update_existing {
        return Err(usage(format!(
            "there is already a board called {:?} (id {}); pass --update-existing to change its \
             description or card type",
            board.title, board.id
        )));
    }
    if a.template != Template::None {
        return Err(usage(format!(
            "there is already a board called {:?}, and --from-template is only for the columns of \
             a new one",
            board.title
        )));
    }
    let patch =
        ops::Patch { title: None, description: a.description.clone(), card_type: a.card_type };
    if patch.is_empty() {
        return Err(usage(format!(
            "nothing to change on board {:?}: with --update-existing, pass --description or \
             --card-type",
            board.title
        )));
    }
    patch.check()?;
    ops::edit(rt, &scope, &board, &patch).await?;
    emit.line(&format!("✓ updated board {:?}", board.title))
}

async fn cmd_edit(
    rt: &mut Runtime,
    globals: &GlobalOpts,
    a: &EditArgs,
    emit: &mut Emit,
) -> Result<()> {
    let patch = ops::Patch {
        title: a.new_title.clone(),
        description: a.description.clone(),
        card_type: a.card_type,
    };
    if patch.is_empty() {
        return Err(usage("nothing to change: pass --title, --description or --card-type"));
    }
    patch.check()?;
    let scope = Scope::resolve(rt, globals, a.name.scope.owner.as_deref())?;
    let all = ops::list(rt, &scope, StateFilter::All).await?;
    let board =
        ops::find_in(&all, &scope, &a.name.title, By::TitleOrId(a.name.id), Matching::Exact)?;
    if let Some(title) = &a.new_title {
        let others = all.iter().filter(|other| other.id != board.id);
        if let Some(other) = ops::taken(others, &scope, title)? {
            return Err(usage(format!(
                "there is already a board called {:?} (id {}); pick another title",
                other.title, other.id
            )));
        }
    }
    ops::edit(rt, &scope, board, &patch).await?;
    emit.line(&format!("✓ updated board {:?}", a.new_title.as_ref().unwrap_or(&board.title)))
}

async fn set_state(
    rt: &mut Runtime,
    globals: &GlobalOpts,
    a: &TargetsArgs,
    action: &str,
    said: &str,
    emit: &mut Emit,
) -> Result<()> {
    let scope = Scope::resolve(rt, globals, a.scope.owner.as_deref())?;
    let plan = boards(rt, &scope, a, Matching::IgnoreCase).await?;
    plan.run(async |found| {
        ops::set_state(rt, &scope, found.id, action).await?;
        emit.line(&format!("✓ {said} board {:?}", found.title))
    })
    .await
}

async fn cmd_delete(
    rt: &mut Runtime,
    globals: &GlobalOpts,
    a: &DeleteArgs,
    emit: &mut Emit,
) -> Result<()> {
    let scope = Scope::resolve(rt, globals, a.targets.scope.owner.as_deref())?;
    let plan = boards(rt, &scope, &a.targets, Matching::Exact).await?;
    // Deleting a board destroys its columns and its cards' placement. Confirming is the house
    // rule for a destructive verb, and `--yes` is how a script says it meant it.
    plan.confirm(a.yes, |found| format!("delete board {:?} and its columns", found.title))?;
    plan.run(async |found| {
        ops::set_state(rt, &scope, found.id, "delete").await?;
        emit.line(&format!("✓ deleted board {:?}", found.title))
    })
    .await
}

/// Every board named, found by `rule` before any is changed.
async fn boards(
    rt: &mut Runtime,
    scope: &Scope<'_>,
    a: &TargetsArgs,
    rule: Matching,
) -> Result<Plan<ProjectRef>> {
    if a.id.is_some() && a.titles.len() > 1 {
        return Err(usage("--id picks one board, so it takes one title"));
    }
    let all = ops::list(rt, scope, StateFilter::All).await?;
    Plan::resolve(
        &a.titles,
        async |title: &String| ops::find_in(&all, scope, title, By::TitleOrId(a.id), rule).cloned(),
        |board| board.id,
    )
    .await
}

async fn cmd_column(
    rt: &mut Runtime,
    globals: &GlobalOpts,
    c: &ColumnCmd,
    emit: &mut Emit,
) -> Result<()> {
    match c {
        ColumnCmd::Add(a) => {
            let scope = Scope::resolve(rt, globals, a.scope.owner.as_deref())?;
            let found = ops::find(rt, &scope, &a.project, By::Title).await?;
            let color = a.color.as_ref().map_or("", ColorEdit::as_api);
            ops::add_column(rt, &scope, found.id, &a.title, color).await?;
            emit.line(&format!("✓ added column {:?} to {:?}", a.title, found.title))
        }
        ColumnCmd::Edit(a) => {
            // Nothing to change is a usage error before any request, the rule every other edit
            // command here follows (see `fjo milestone edit`).
            if a.title.is_none() && a.color.is_none() {
                return Err(usage("nothing to change: pass --title, --hex, or both"));
            }
            let scope = Scope::resolve(rt, globals, a.scope.owner.as_deref())?;
            let found = ops::find(rt, &scope, &a.project, By::Title).await?;
            let board = ops::view(rt, &scope, found.id).await?;
            let column = ops::column_of(&board, &a.column)?;
            // Unchanged fields are sent back as they are: the form takes all three, so omitting
            // one clears it.
            let title = a.title.clone().unwrap_or_else(|| column.title.clone());
            let color = match &a.color {
                Some(edit) => edit.as_api(),
                None => column.color.as_deref().unwrap_or_default(),
            };
            ops::edit_column(rt, &scope, found.id, column, &title, color).await?;
            emit.line(&format!("✓ updated column {:?} on {:?}", a.column, board.title))
        }
        ColumnCmd::Move(a) => {
            let scope = Scope::resolve(rt, globals, a.scope.owner.as_deref())?;
            let found = ops::find(rt, &scope, &a.project, By::Title).await?;
            let board = ops::view(rt, &scope, found.id).await?;
            let moving = ops::column_of(&board, &a.column)?.id;
            let to = match (&a.before, &a.after, a.first, a.last) {
                (Some(x), _, _, _) => ops::Move::Before(x),
                (_, Some(x), _, _) => ops::Move::After(x),
                (_, _, true, _) => ops::Move::First,
                (_, _, _, true) => ops::Move::Last,
                // clap's ArgGroup is `required`, so this cannot be reached; an error beats a
                // panic for a shape clap has not thought of.
                _ => return Err(usage("say where: --before, --after, --first or --last")),
            };
            let ordered = ops::reordered(&board.columns, moving, to)?;
            ops::reorder_columns(rt, &scope, found.id, &ordered).await?;
            emit.line(&format!("✓ moved column {:?} on {:?}", a.column, board.title))
        }
        ColumnCmd::Delete(a) => {
            let scope = Scope::resolve(rt, globals, a.scope.owner.as_deref())?;
            let found = ops::find(rt, &scope, &a.project, By::Title).await?;
            let board = ops::view(rt, &scope, found.id).await?;
            let column = ops::column_of(&board, &a.column)?;
            support::confirm(
                a.yes,
                support::Action::Fragment(&format!(
                    "delete column {:?} from {:?}",
                    a.column, board.title
                )),
            )?;
            ops::delete_column(rt, &scope, found.id, column).await?;
            emit.line(&format!("✓ deleted column {:?}", a.column))
        }
    }
}

async fn cmd_card(
    rt: &mut Runtime,
    globals: &GlobalOpts,
    c: &CardCmd,
    emit: &mut Emit,
) -> Result<()> {
    match c {
        CardCmd::Add(a) => {
            let scope = Scope::resolve(rt, globals, a.scope.owner.as_deref())?;
            let slug = rt.repo(globals)?.slug.clone();
            scope.takes_issues_of(&slug)?;
            let found = ops::find(rt, &scope, &a.project, By::Title).await?;
            let internal = internal_id(rt, globals, a.issue).await?;
            // Found before the issue is put on the board, so a mistyped column changes nothing.
            let column = match &a.column {
                Some(col) => {
                    let board = ops::view(rt, &scope, found.id).await?;
                    Some((col, ops::column_of(&board, col)?.id))
                }
                None => None,
            };
            ops::assign_cards(rt, &slug, Some(found.id), &[internal]).await?;
            if let Some((col, id)) = column {
                ops::move_cards(rt, &scope, found.id, id, &[internal]).await.map_err(|e| {
                    let mut steps = Steps::default();
                    steps.done(format!("#{} was put on {:?}", a.issue, found.title));
                    let retry = support::Reach::of(globals)
                        .typed("project card move")
                        .operand(&a.issue.to_string())
                        .flag_value("--project", &a.project)
                        .flag_value("--to", col);
                    let retry = match a.scope.owner.as_deref() {
                        Some(owner) => retry.flag_value("--owner", owner),
                        None => retry,
                    };
                    steps.failed(format!("move it to column {col:?}"), e, [retry.into()])
                })?;
            }
            emit.line(&format!("✓ put #{} on {:?}", a.issue, found.title))
        }
        CardCmd::Move(a) => {
            let scope = Scope::resolve(rt, globals, a.scope.owner.as_deref())?;
            let internal = internal_id(rt, globals, a.issue).await?;
            // An issue sits on at most one board per repository, so naming the board is
            // unnecessary when it can be found -- which is what makes
            // `fjo project card move 42 --to Done` a one-liner in CI.
            let add = support::Reach::of(globals)
                .typed("project card add")
                .operand(&a.issue.to_string())
                .flag_value("--project", "TITLE");
            let add = match a.scope.owner.as_deref() {
                Some(owner) => add.flag_value("--owner", owner),
                None => add,
            };
            let (found, board) = locate(rt, &scope, a.project.as_deref(), internal, &add).await?;
            let column = ops::column_of(&board, &a.to)?.id;
            ops::move_cards(rt, &scope, found.id, column, &[internal]).await?;
            emit.line(&format!("✓ moved #{} to {:?} on {:?}", a.issue, a.to, board.title))
        }
        CardCmd::Remove(a) => {
            let named = match &a.project {
                Some(title) => {
                    let scope = Scope::resolve(rt, globals, a.owner.as_deref())?;
                    Some(ops::find(rt, &scope, title, By::Title).await?)
                }
                None => None,
            };
            let slug = rt.repo(globals)?.slug.clone();
            let page = crate::web::issue_page(rt, &slug, a.issue).await?;
            let page = page.text();
            let internal = parse::parse_issue_id(&page)?;
            let Some((id, title)) = parse::parse_issue_board(&page)? else {
                return Err(usage(format!("#{} is not on a board", a.issue)));
            };
            if let Some(named) = named.filter(|named| named.id != id) {
                return Err(usage(format!(
                    "#{} is on board {title:?}, not on {:?}",
                    a.issue, named.title
                )));
            }
            ops::assign_cards(rt, &slug, None, &[internal]).await?;
            emit.line(&format!("✓ took #{} off {title:?}", a.issue))
        }
    }
}

/// The board an issue is already on, or the one the user named. `add` is how to put it on one.
async fn locate(
    rt: &mut Runtime,
    scope: &Scope<'_>,
    named: Option<&str>,
    internal: IssueId,
    add: &Command,
) -> Result<(ProjectRef, Board)> {
    if let Some(title) = named {
        let found = ops::find(rt, scope, title, By::Title).await?;
        let board = ops::view(rt, scope, found.id).await?;
        return Ok((found, board));
    }
    for found in ops::list(rt, scope, StateFilter::Open).await? {
        let board = ops::view(rt, scope, found.id).await?;
        if board.columns.iter().any(|c| c.cards.iter().any(|card| card.id == internal)) {
            return Ok((found, board));
        }
    }
    Err(usage(format!(
        "that issue is not on any open board. Put it on one with `{add}`, or name the board with \
         --project."
    )))
}

/// The issue's internal database id, which the move endpoint wants and the user never sees.
///
/// Read over the web session rather than the API, so a card command needs one credential and not
/// two. See `parse::parse_issue_id`.
async fn internal_id(
    rt: &mut Runtime,
    globals: &GlobalOpts,
    number: IssueIndex,
) -> Result<IssueId> {
    let slug = rt.repo(globals)?.slug.clone();
    let resp = crate::web::issue_page(rt, &slug, number).await?;
    parse::parse_issue_id(&resp.text())
}

#[cfg(test)]
mod command_tests;

#[cfg(test)]
mod tests {
    use super::*;

    /// Bug this prevents: a hand-written field table that lists a key the output does not have,
    /// so `--json` on it selects nothing, or misses one it has.
    #[test]
    fn the_field_tables_are_the_keys_the_types_serialise() {
        let board = ProjectRef { id: ProjectId::new(1), title: "t".to_owned(), closed: false };
        let view = Board { id: ProjectId::new(1), title: "t".to_owned(), columns: Vec::new() };
        for (table, value) in [
            (LIST_FIELDS, support::to_value(&board).expect("serialises")),
            (BOARD_FIELDS, support::to_value(&view).expect("serialises")),
        ] {
            let mut names: Vec<&str> = table.iter().map(|f| f.name).collect();
            names.sort_unstable();
            let mut keys: Vec<&str> =
                value.as_object().expect("an object").keys().map(String::as_str).collect();
            keys.sort_unstable();
            assert_eq!(names, keys);
        }
    }

    /// Bug this prevents: an empty `project list` printing nothing where `secret list` and the
    /// rest print their header, so the two look like different answers.
    #[test]
    fn an_empty_list_on_a_terminal_still_shows_its_header() {
        use forgejo_core::http::transport::Canned;

        use crate::cmd::support::testing as t;

        let page = Canned::html(200, r#"<div class="milestone-list"></div>"#);
        let fake = t::on(t::transport(), "GET", "/o/r/projects", page);
        let fake = t::on(fake, "GET", "/api/v1/repos/o/r/actions/secrets", t::one_page("[]"));
        let fake = std::sync::Arc::new(fake);
        let on_terminal = |argv: &[&str]| {
            crate::runtime::testing::draw_for(crate::output::Term::tty(80));
            let (result, printed) = t::run_captured(argv, fake.clone(), t::checkout);
            result.unwrap_or_else(|e| panic!("{argv:?}: {e}"));
            printed
        };
        assert_eq!(on_terminal(&["project", "list"]), "TITLE  STATE  ID\n");
        assert_eq!(on_terminal(&["secret", "list"]), "NAME  UPDATED\n");
    }
}
