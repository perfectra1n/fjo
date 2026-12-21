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

use std::io::Write as _;

use clap::{Args as ClapArgs, Subcommand, ValueEnum};

use forgejo_core::error::{Error, ErrorKind, Result};

pub use parse::{Board, Card, Column, ProjectRef, parse_board, parse_index, parse_issue_id};

use crate::cmd::support::machine::{self, Triad};
use crate::cmd::support::{self, Window};
use crate::global::GlobalOpts;
use crate::output::Table;
use crate::output::project::{FieldKind, FieldSpec};
use crate::runtime::Runtime;
use ops::Scope;

#[derive(Debug, ClapArgs)]
#[command(long_about = LONG_ABOUT)]
pub struct Args {
    #[command(subcommand)]
    pub cmd: Cmd,
}

const LONG_ABOUT: &str = "\
Manage project boards (kanban).

Boards are named by title, not by id, and an ambiguous title is refused
rather than guessed. Closed boards are searched too, so closing one does
not make it unreachable.

These are web-only routes: Forgejo has no REST API for projects, so they
need a session rather than a token. Sign in with
`fjo auth login --with-password`.

  fjo project list
  fjo project view Roadmap
  fjo project card move 42 --to Done";

#[derive(Debug, Subcommand)]
pub enum Cmd {
    /// List boards
    List(ListArgs),
    /// Show a board's columns and cards
    View(ViewArgs),
    /// Create a board
    Create(CreateArgs),
    /// Close a board
    Close(NameArgs),
    /// Reopen a closed board
    Reopen(NameArgs),
    /// Delete a board
    Delete(DeleteArgs),
    /// Columns on a board
    #[command(subcommand)]
    Column(ColumnCmd),
    /// Cards (issues) on a board
    #[command(subcommand)]
    Card(CardCmd),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum)]
pub enum State {
    Open,
    Closed,
    All,
}

impl State {
    fn as_str(self) -> &'static str {
        match self {
            Self::Open => "open",
            Self::Closed => "closed",
            Self::All => "all",
        }
    }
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

/// Where the boards live: a repository (the default) or an owner.
#[derive(Debug, ClapArgs)]
pub struct ScopeArgs {
    /// An organisation or user's boards instead of the repository's
    #[arg(long, value_name = "ORG")]
    pub owner: Option<String>,
}

#[derive(Debug, ClapArgs)]
pub struct ListArgs {
    /// Which boards to show
    #[arg(short = 's', long, value_enum, default_value_t = State::Open)]
    pub state: State,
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
    #[arg(long, value_name = "ID")]
    pub id: Option<i64>,
    #[command(flatten)]
    pub scope: ScopeArgs,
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
    #[arg(long, default_value = "")]
    pub description: String,
    /// Starter columns
    ///
    /// Named `--from-template` and not `--template` because the global `-t/--template` already
    /// owns that name, and clap answers a duplicate long name with a **panic** rather than an
    /// error — so the collision crashes on an ordinary command line instead of printing usage.
    /// `repo create --from-template` exists for exactly this reason; see
    /// docs/porcelain-conventions.md.
    #[arg(long = "from-template", value_enum, default_value_t = Template::None)]
    pub template: Template,
    #[command(flatten)]
    pub scope: ScopeArgs,
}

#[derive(Debug, ClapArgs)]
pub struct DeleteArgs {
    #[command(flatten)]
    pub name: NameArgs,
    /// Do not ask for confirmation
    #[arg(long)]
    pub yes: bool,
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
    /// New colour, as `#rrggbb` (see `column add --hex` for why it is not `--color`)
    #[arg(long = "hex", value_name = "RRGGBB")]
    pub color: Option<String>,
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
    #[arg(long = "hex", value_name = "RRGGBB", default_value = "")]
    pub color: String,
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
    /// Do not ask for confirmation
    #[arg(long)]
    pub yes: bool,
    #[command(flatten)]
    pub scope: ScopeArgs,
}

#[derive(Debug, Subcommand)]
pub enum CardCmd {
    /// Put an issue on a board
    Add(CardAddArgs),
    /// Move an issue into a column
    Move(CardMoveArgs),
}

#[derive(Debug, ClapArgs)]
pub struct CardAddArgs {
    /// Issue number
    #[arg(value_name = "ISSUE")]
    pub issue: i64,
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
    #[arg(value_name = "ISSUE")]
    pub issue: i64,
    /// Column to move it into
    #[arg(long, value_name = "COLUMN")]
    pub to: String,
    /// Board title; inferred from the issue when omitted
    #[arg(long, value_name = "TITLE")]
    pub project: Option<String>,
    #[command(flatten)]
    pub scope: ScopeArgs,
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

pub fn run(globals: &GlobalOpts, args: &Args) -> Result<()> {
    // The output flags are checked before anything is sent, and a bare `--json` is answered
    // here: listing fields needs neither a session nor a network.
    let triad = match &args.cmd {
        Cmd::List(_) => Triad::for_local_table(globals, LIST_FIELDS)?,
        Cmd::View(_) => Triad::for_local_table(globals, BOARD_FIELDS)?,
        Cmd::Create(_)
        | Cmd::Close(_)
        | Cmd::Reopen(_)
        | Cmd::Delete(_)
        | Cmd::Column(_)
        | Cmd::Card(_) => Some(Triad::untabled(globals)?),
    };
    let Some(triad) = triad else { return Ok(()) };
    let mut rt = Runtime::new(globals)?;
    crate::runtime::block_on(dispatch(&mut rt, globals, &triad, args))
}

async fn dispatch(
    rt: &mut Runtime,
    globals: &GlobalOpts,
    triad: &Triad,
    args: &Args,
) -> Result<()> {
    match &args.cmd {
        Cmd::List(a) => cmd_list(rt, globals, triad, a).await,
        Cmd::View(a) => cmd_view(rt, globals, triad, a).await,
        Cmd::Create(a) => {
            let scope = Scope::resolve(rt, globals, a.scope.owner.as_deref())?;
            ops::create(rt, &scope, &a.title, &a.description, a.template.wire()).await?;
            println!("✓ created board {:?}", a.title);
            Ok(())
        }
        Cmd::Close(a) => set_state(rt, globals, a, "close", "closed").await,
        Cmd::Reopen(a) => set_state(rt, globals, a, "open", "reopened").await,
        Cmd::Delete(a) => cmd_delete(rt, globals, a).await,
        Cmd::Column(c) => cmd_column(rt, globals, c).await,
        Cmd::Card(c) => cmd_card(rt, globals, c).await,
    }
}

async fn cmd_list(
    rt: &mut Runtime,
    globals: &GlobalOpts,
    triad: &Triad,
    a: &ListArgs,
) -> Result<()> {
    let scope = Scope::resolve(rt, globals, a.scope.owner.as_deref())?;
    let mut boards = ops::list(rt, &scope, a.state.as_str()).await?;
    let total = boards.len();
    let window = Window::whole(globals);
    window.apply_vec(&mut boards);

    if triad.is_explicit() {
        return machine::emit(rt, globals, triad, support::to_value(&boards)?);
    }
    let term = *rt.term();
    let mut table = Table::new(&term);
    table.headers(["TITLE", "STATE", "ID"]);
    for b in &boards {
        table.row([
            b.title.clone(),
            if b.closed { "closed" } else { "open" }.to_owned(),
            b.id.to_string(),
        ]);
    }
    if boards.is_empty() {
        support::note(&term, &window.empty_note(Some(total as u64), "no boards".to_owned()));
    }
    if let Some(banner) = support::truncation_banner(boards.len(), Some(total), "boards") {
        table.banner(banner);
    }
    print_table(globals, &table)
}

async fn cmd_view(
    rt: &mut Runtime,
    globals: &GlobalOpts,
    triad: &Triad,
    a: &ViewArgs,
) -> Result<()> {
    let scope = Scope::resolve(rt, globals, a.name.scope.owner.as_deref())?;
    let found = ops::find(rt, &scope, &a.name.title, a.name.id).await?;

    if a.web {
        // The WebClient already knows the instance's web root and has validated it; asking it
        // avoids a second way to build the same URL, which is a second way to get it wrong.
        let url = rt.web_client()?.url_for(&scope.board(found.id))?;
        return open::that(&url).map_err(|e| usage(format!("could not open a browser: {e}")));
    }

    let board = ops::view(rt, &scope, found.id).await?;
    if triad.is_explicit() {
        return machine::emit(rt, globals, triad, support::to_value(&board)?);
    }

    let term = *rt.term();
    let mut table = Table::new(&term);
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
    print_table(globals, &table)
}

/// Write a table to wherever `--output` points.
fn print_table(globals: &GlobalOpts, table: &Table) -> Result<()> {
    let mut out = support::writer(globals)?;
    table.render(&mut out)?;
    out.flush()?;
    Ok(())
}

async fn set_state(
    rt: &mut Runtime,
    globals: &GlobalOpts,
    a: &NameArgs,
    action: &str,
    said: &str,
) -> Result<()> {
    let scope = Scope::resolve(rt, globals, a.scope.owner.as_deref())?;
    let found = ops::find(rt, &scope, &a.title, a.id).await?;
    ops::set_state(rt, &scope, found.id, action).await?;
    println!("✓ {said} board {:?}", found.title);
    Ok(())
}

async fn cmd_delete(rt: &mut Runtime, globals: &GlobalOpts, a: &DeleteArgs) -> Result<()> {
    let scope = Scope::resolve(rt, globals, a.name.scope.owner.as_deref())?;
    let found = ops::find(rt, &scope, &a.name.title, a.name.id).await?;
    // Deleting a board destroys its columns and its cards' placement. Confirming is the house
    // rule for a destructive verb, and `--yes` is how a script says it meant it.
    crate::cmd::support::confirm_runtime(
        rt,
        a.yes,
        &format!("delete board {:?} and its columns", found.title),
    )?;
    ops::set_state(rt, &scope, found.id, "delete").await?;
    println!("✓ deleted board {:?}", found.title);
    Ok(())
}

async fn cmd_column(rt: &mut Runtime, globals: &GlobalOpts, c: &ColumnCmd) -> Result<()> {
    match c {
        ColumnCmd::Add(a) => {
            let scope = Scope::resolve(rt, globals, a.scope.owner.as_deref())?;
            let found = ops::find(rt, &scope, &a.project, None).await?;
            ops::add_column(rt, &scope, found.id, &a.title, &a.color).await?;
            println!("✓ added column {:?} to {:?}", a.title, found.title);
            Ok(())
        }
        ColumnCmd::Edit(a) => {
            // Nothing to change is a usage error before any request, the rule every other edit
            // command here follows (see `fjo milestone edit`).
            if a.title.is_none() && a.color.is_none() {
                return Err(usage("nothing to change: pass --title, --hex, or both"));
            }
            let scope = Scope::resolve(rt, globals, a.scope.owner.as_deref())?;
            let found = ops::find(rt, &scope, &a.project, None).await?;
            let board = ops::view(rt, &scope, found.id).await?;
            // Resolve the id first: `column_of` is the one place ambiguity is refused, and
            // calling it inside the closure would both re-run it per column and swallow that.
            let column_id = ops::column_of(&board, &a.column)?;
            let column = board
                .columns
                .iter()
                .find(|c| c.id == column_id)
                .ok_or_else(|| usage("that column vanished from the board"))?;
            // Unchanged fields are sent back as they are: the form takes all three, so omitting
            // one clears it.
            let title = a.title.clone().unwrap_or_else(|| column.title.clone());
            let color = a.color.clone().or_else(|| column.color.clone()).unwrap_or_default();
            ops::edit_column(rt, &scope, found.id, column, &title, &color).await?;
            println!("✓ updated column {:?} on {:?}", a.column, board.title);
            Ok(())
        }
        ColumnCmd::Move(a) => {
            let scope = Scope::resolve(rt, globals, a.scope.owner.as_deref())?;
            let found = ops::find(rt, &scope, &a.project, None).await?;
            let board = ops::view(rt, &scope, found.id).await?;
            let moving = ops::column_of(&board, &a.column)?;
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
            println!("✓ moved column {:?} on {:?}", a.column, board.title);
            Ok(())
        }
        ColumnCmd::Delete(a) => {
            let scope = Scope::resolve(rt, globals, a.scope.owner.as_deref())?;
            let found = ops::find(rt, &scope, &a.project, None).await?;
            let board = ops::view(rt, &scope, found.id).await?;
            let column_id = ops::column_of(&board, &a.column)?;
            let column = board
                .columns
                .iter()
                .find(|c| c.id == column_id)
                .ok_or_else(|| usage("that column vanished from the board"))?
                .clone();
            crate::cmd::support::confirm_runtime(
                rt,
                a.yes,
                &format!("delete column {:?} from {:?}", a.column, board.title),
            )?;
            ops::delete_column(rt, &scope, found.id, &column).await?;
            println!("✓ deleted column {:?}", a.column);
            Ok(())
        }
    }
}

async fn cmd_card(rt: &mut Runtime, globals: &GlobalOpts, c: &CardCmd) -> Result<()> {
    match c {
        CardCmd::Add(a) => {
            let scope = Scope::resolve(rt, globals, a.scope.owner.as_deref())?;
            let found = ops::find(rt, &scope, &a.project, None).await?;
            let internal = internal_id(rt, globals, a.issue).await?;
            ops::add_cards(rt, &scope, found.id, &[internal]).await?;
            if let Some(col) = &a.column {
                let board = ops::view(rt, &scope, found.id).await?;
                let column = ops::column_of(&board, col)?;
                ops::move_cards(rt, &scope, found.id, column, &[internal]).await?;
            }
            println!("✓ put #{} on {:?}", a.issue, found.title);
            Ok(())
        }
        CardCmd::Move(a) => {
            let scope = Scope::resolve(rt, globals, a.scope.owner.as_deref())?;
            let internal = internal_id(rt, globals, a.issue).await?;
            // An issue sits on at most one board per repository, so naming the board is
            // unnecessary when it can be found -- which is what makes
            // `fjo project card move 42 --to Done` a one-liner in CI.
            let (found, board) = locate(rt, &scope, a.project.as_deref(), internal).await?;
            let column = ops::column_of(&board, &a.to)?;
            ops::move_cards(rt, &scope, found.id, column, &[internal]).await?;
            println!("✓ moved #{} to {:?} on {:?}", a.issue, a.to, board.title);
            Ok(())
        }
    }
}

/// The board an issue is already on, or the one the user named.
async fn locate(
    rt: &mut Runtime,
    scope: &Scope,
    named: Option<&str>,
    internal: i64,
) -> Result<(ProjectRef, Board)> {
    if let Some(title) = named {
        let found = ops::find(rt, scope, title, None).await?;
        let board = ops::view(rt, scope, found.id).await?;
        return Ok((found, board));
    }
    for found in ops::list(rt, scope, "open").await? {
        let board = ops::view(rt, scope, found.id).await?;
        if board.columns.iter().any(|c| c.cards.iter().any(|card| card.id == internal)) {
            return Ok((found, board));
        }
    }
    Err(usage(
        "that issue is not on any open board. Put it on one with `fjo project card add`, or \
         name the board with --project.",
    ))
}

/// The issue's internal database id, which the move endpoint wants and the user never sees.
///
/// Read over the web session rather than the API, so a card command needs one credential and not
/// two. See `parse::parse_issue_id`.
async fn internal_id(rt: &mut Runtime, globals: &GlobalOpts, number: i64) -> Result<i64> {
    let (owner, name) = {
        let repo = rt.repo(globals)?;
        (repo.slug.owner.clone(), repo.slug.name.clone())
    };
    let path = format!("{owner}/{name}/issues/{number}");
    let resp = crate::web::request(
        rt,
        forgejo_core::http::Method::GET,
        &path,
        forgejo_core::web::WebBody::None,
    )
    .await?;
    parse::parse_issue_id(&resp.text())
}

fn usage(msg: impl Into<String>) -> Error {
    Error::new(ErrorKind::Usage(msg.into()))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Bug this prevents: a hand-written field table that lists a key the output does not have,
    /// so `--json` on it selects nothing, or misses one it has.
    #[test]
    fn the_field_tables_are_the_keys_the_types_serialise() {
        let board = ProjectRef { id: 1, title: "t".to_owned(), closed: false };
        let view = Board { id: 1, title: "t".to_owned(), columns: Vec::new() };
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
}
