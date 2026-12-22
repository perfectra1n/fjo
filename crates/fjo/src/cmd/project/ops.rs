//! The web operations behind `fjo project`, and the title→id resolution they all need.
//!
//! # Why every verb resolves a title
//!
//! Forgejo's project routes are `/projects/{id}` and `/projects/{id}/{columnID}`. Nobody knows
//! that `Roadmap` is 3 or that its `Done` column is 12, and a command that demanded those
//! numbers would be `fjo web` with extra steps. So each verb reads the index (or the board) and
//! maps the name the user typed onto the id the route wants.
//!
//! An **ambiguous** name is refused with the matches listed, never guessed. Forgejo is perfectly
//! willing to hold two boards called `Roadmap`, exactly as it holds two milestones called `1.0`
//! — which real testing found, and which is why `fjo milestone` established this rule first.

use forgejo_core::dry_run::withheld;
use forgejo_core::error::render::Command;
use forgejo_core::error::{Error, ErrorKind, Result, WebAnswer, usage};
use forgejo_core::http::Method;
use forgejo_core::types::RepoSlug;
use forgejo_core::types::ids::{ColumnId, IssueId, ProjectId};
use forgejo_core::web::WebBody;

use super::parse::{Board, Column, Form, ProjectRef, parse_board, parse_form, parse_index};
use super::{CardType, Template};
use crate::args::{OpenClosed, StateFilter};
use crate::cmd::support::Reach;
use crate::cmd::support::resolve::{Matching, Miss, did_you_mean, pick, same_name_ci};
use crate::cmd::support::steps::Steps;
use crate::global::GlobalOpts;
use crate::runtime::Runtime;

/// Which board tree to talk to: a repository's, or an owner's.
///
/// Forgejo exposes the same verbs under both `/{owner}/{repo}/projects` and
/// `/{owner}/-/projects`, so this is the only thing that differs between them.
pub struct Scope<'a> {
    base: String,
    whose: Whose<'a>,
    reach: Reach<'a>,
}

/// Whose boards a [`Scope`] is.
enum Whose<'a> {
    Repo(RepoSlug),
    Owner(&'a str),
}

impl<'a> Scope<'a> {
    pub fn resolve(rt: &Runtime, globals: &'a GlobalOpts, owner: Option<&'a str>) -> Result<Self> {
        let (base, whose) = match owner {
            // The `-` is Forgejo's own placeholder for "this owner, not a repository".
            Some(o) => (index_of_owner(o), Whose::Owner(o)),
            None => {
                let slug = rt.repo(globals)?.slug.clone();
                (index_of_repo(&slug), Whose::Repo(slug))
            }
        };
        Ok(Self { base, whose, reach: Reach::of(globals) })
    }

    /// `fjo <words> <title>` on this scope's boards, wherever it is pasted.
    pub fn command(&self, words: &str, title: &str) -> Command {
        match &self.whose {
            Whose::Repo(slug) => self.reach.in_repo(words, slug).operand(title),
            Whose::Owner(owner) => {
                self.reach.command(words).operand(title).flag_value("--owner", owner)
            }
        }
    }

    /// Refuse a board that no issue of `slug` can be on: Forgejo puts one only on its own
    /// repository's boards and those of that repository's owner.
    pub fn takes_issues_of(&self, slug: &RepoSlug) -> Result<()> {
        match self.whose {
            Whose::Owner(owner) if !same_name_ci(owner, &slug.owner) => Err(usage(format!(
                "an issue of {slug} can be on a board of {slug} or of {}, not on one of {owner}",
                slug.owner
            ))),
            _ => Ok(()),
        }
    }

    pub fn index(&self) -> &str {
        &self.base
    }

    pub fn board(&self, id: ProjectId) -> String {
        format!("{}/{id}", self.base)
    }

    pub fn column(&self, project: ProjectId, column: ColumnId) -> String {
        format!("{}/{project}/{column}", self.base)
    }
}

/// The page that lists the boards of `slug`.
pub fn index_of_repo(slug: &RepoSlug) -> String {
    format!("{slug}/projects")
}

/// The page that lists the boards of `owner`.
pub fn index_of_owner(owner: &str) -> String {
    format!("{owner}/-/projects")
}

/// Every board on the index, for one state.
pub async fn list(
    rt: &mut Runtime,
    scope: &Scope<'_>,
    state: StateFilter,
) -> Result<Vec<ProjectRef>> {
    list_at(rt, scope.index(), state).await
}

/// The same, of the page `index`.
pub async fn list_at(rt: &mut Runtime, index: &str, state: StateFilter) -> Result<Vec<ProjectRef>> {
    // `all` is two requests rather than a `state=all` guess: the template offers only open and
    // closed, and a query value Forgejo does not understand would silently return one of them.
    let states: &[OpenClosed] = match state {
        StateFilter::Open => &[OpenClosed::Open],
        StateFilter::Closed => &[OpenClosed::Closed],
        StateFilter::All => &[OpenClosed::Open, OpenClosed::Closed],
    };
    let mut out: Vec<ProjectRef> = Vec::new();
    for s in states {
        // The index is paged by the instance's `ISSUE_PAGING_NUM`, and says nothing usable about
        // how many pages there are: Forgejo builds the pager from the length of the page it is
        // showing (`routers/web/repo/projects.go`), so it never draws one. Pages are therefore
        // read until one is empty, or is the page before it again: a server that ignores `page`.
        // A page that merely brings no new board is not the end, since a board created during the
        // walk pushes the ones already read onto the next page.
        let mut previous: Vec<ProjectId> = Vec::new();
        for page in 1.. {
            let path = format!("{}?state={s}&page={page}", index);
            let resp = crate::web::page(rt, &path).await?;
            let boards = parse_index(&resp.text())?;
            let ids: Vec<ProjectId> = boards.iter().map(|b| b.id).collect();
            if ids.is_empty() || ids == previous {
                break;
            }
            previous = ids;
            for board in boards {
                if !out.iter().any(|b| b.id == board.id) {
                    out.push(board);
                }
            }
        }
    }
    Ok(out)
}

/// How a command lets the user name a board.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum By {
    /// By title: the command has no `--id`.
    Title,
    /// By title, and by `--id` too when one was given.
    TitleOrId(Option<ProjectId>),
}

/// The board a user named.
pub async fn find(rt: &mut Runtime, scope: &Scope<'_>, name: &str, by: By) -> Result<ProjectRef> {
    // Closed boards are searched too: closing one must not make it unreachable, which is the
    // rule `fjo milestone list -s all` already follows.
    let all = list(rt, scope, StateFilter::All).await?;
    find_in(&all, scope, name, by, Matching::IgnoreCase).cloned()
}

/// [`find`] in a list already read, by `rule`: [`Matching::Exact`] for a command that renames or
/// deletes the board, since a second run would otherwise take the one that differs only in case.
pub fn find_in<'b>(
    all: &'b [ProjectRef],
    scope: &Scope<'_>,
    name: &str,
    by: By,
    rule: Matching,
) -> Result<&'b ProjectRef> {
    if let By::TitleOrId(Some(id)) = by {
        let board = all
            .iter()
            .find(|p| p.id == id)
            .ok_or_else(|| usage(format!("no board with id {id}")))?;
        // `--id` tells apart boards of one title. With the title of another board it is a
        // mistake, and following the id alone could delete the wrong one.
        if !same_name_ci(&board.title, name) {
            return Err(usage(format!(
                "board {id} is called {:?}, not {name:?}; give its own title with --id",
                board.title
            )));
        }
        return Ok(board);
    }
    pick(all, name, |p| p.title.as_str(), rule).map_err(|miss| match miss {
        Miss::None { known } => {
            usage(format!("no board called {name:?}{}", did_you_mean(name, &known)))
        }
        Miss::Ambiguous { hits } => {
            let several = several(name, &hits);
            usage(match by {
                By::TitleOrId(_) => format!("{several}. Name one with --id <ID>."),
                By::Title => format!("{several}. {}", rename_one(scope, &hits)),
            })
        }
    })
}

/// The board called `title` that an issue of `slug` can be on, and whose it is: one of the
/// repository's, or of its owner's. The rule is [`find_in`]'s over both: closed boards are searched
/// too, a title that matches exactly wins over one that differs in case, wherever it is, and
/// several that nothing tells apart are refused.
pub async fn for_issues_of(
    rt: &mut Runtime,
    slug: &RepoSlug,
    title: &str,
) -> Result<(ProjectRef, String)> {
    let mut read: Vec<(String, Vec<ProjectRef>)> = Vec::new();
    let mut unread = String::new();
    for (whose, index) in
        [(slug.to_string(), index_of_repo(slug)), (slug.owner.clone(), index_of_owner(&slug.owner))]
    {
        match list_at(rt, &index, StateFilter::All).await {
            Ok(boards) => {
                let exact = boards.iter().any(|b| b.title == title);
                read.push((whose, boards));
                if exact {
                    break;
                }
            }
            // Boards can be switched off for a repository and for an owner, and either may be
            // closed to the caller.
            Err(e) if matches!(e.kind(), ErrorKind::WebRefused { status: 403 | 404, .. }) => {
                unread = format!(". The boards of {whose} could not be read: {e}");
            }
            Err(e) => return Err(e),
        }
    }
    for rule in [Matching::Exact, Matching::IgnoreCase] {
        for (whose, boards) in &read {
            match pick(boards, title, |b| b.title.as_str(), rule) {
                Ok(board) => return Ok((board.clone(), whose.clone())),
                Err(Miss::None { .. }) => {}
                Err(Miss::Ambiguous { hits }) => {
                    let several = several(title, &hits);
                    return Err(usage(format!("in {whose}, {several}. Rename one of them")));
                }
            }
        }
    }
    Err(usage(format!("no board of {slug} or of {} is called {title:?}{unread}", slug.owner)))
}

/// The board that answers to `title`, before one is given it: a second would leave both
/// reachable only by id. When several do already, that is refused here.
pub fn taken<'b>(
    all: impl IntoIterator<Item = &'b ProjectRef>,
    scope: &Scope<'_>,
    title: &str,
) -> Result<Option<ProjectRef>> {
    let all: Vec<ProjectRef> = all.into_iter().cloned().collect();
    match pick(&all, title, |p| p.title.as_str(), Matching::IgnoreCase) {
        Ok(board) => Ok(Some(board.clone())),
        Err(Miss::None { .. }) => Ok(None),
        Err(Miss::Ambiguous { hits }) => Err(usage(format!(
            "{}. Pick another title. {}",
            several(title, &hits),
            rename_one(scope, &hits)
        ))),
    }
}

/// `2 boards are called "x", ignoring case (ids 1, 2)`: true of two titles that differ in case and
/// of two that do not.
fn several(name: &str, hits: &[&ProjectRef]) -> String {
    format!(
        "{} boards are called {name:?}, ignoring case (ids {})",
        hits.len(),
        hits.iter().map(|p| p.id.to_string()).collect::<Vec<_>>().join(", ")
    )
}

/// How to rename the first of `hits`, so the rest can be named again.
fn rename_one(scope: &Scope<'_>, hits: &[&ProjectRef]) -> String {
    let Some(first) = hits.first() else { return String::new() };
    let rename = scope
        .command("project edit", &first.title)
        .flag_value("--id", &first.id.to_string())
        .flag_value("--title", "NEW TITLE");
    format!("Rename one, as in: `{rename}`")
}

/// A board's full contents.
pub async fn view(rt: &mut Runtime, scope: &Scope<'_>, id: ProjectId) -> Result<Board> {
    let resp = crate::web::page(rt, &scope.board(id)).await?;
    parse_board(id, &resp.text())
}

/// A column on a board, by title.
pub fn column_of<'b>(board: &'b Board, name: &str) -> Result<&'b Column> {
    column_named(&board.columns, name, &format!("{:?}", board.title))
}

/// The column of `columns` titled `name`, on the board a refusal calls `board`.
fn column_named<'b>(columns: &'b [Column], name: &str, board: &str) -> Result<&'b Column> {
    pick(columns, name, |c| c.title.as_str(), Matching::Exact).map_err(|miss| match miss {
        Miss::None { known } => {
            usage(format!("no column called {name:?} on {board}. It has: {}", known.join(", ")))
        }
        Miss::Ambiguous { hits } => {
            usage(format!("{} columns on {board} are called {name:?}; rename one", hits.len()))
        }
    })
}

pub async fn create(
    rt: &mut Runtime,
    scope: &Scope<'_>,
    title: &str,
    description: &str,
    template: Template,
    card_type: CardType,
) -> Result<()> {
    // Lowercase field names: the names established by driving a real instance, not by reading the Go structs, whose
    // field names are NOT what the form binding reads. Since Forgejo 17 both types are strings
    // the project service validates (`text_only`/`images_and_text`, and the template names in
    // `Template::wire`); an absent or numeric card type fails that validation as a 500.
    let form = vec![
        ("title".to_owned(), title.to_owned()),
        ("content".to_owned(), description.to_owned()),
        ("template_type".to_owned(), template.wire().to_owned()),
        ("card_type".to_owned(), card_type.wire().to_owned()),
    ];
    let path = format!("{}/new", scope.index());
    crate::web::submit_form(rt, &path, form, scope.index()).await
}

/// The fields of a board to change; the rest stay as they are.
#[derive(Debug, Clone, Default)]
pub struct Patch {
    pub title: Option<String>,
    pub description: Option<String>,
    pub card_type: Option<CardType>,
}

impl Patch {
    pub fn is_empty(&self) -> bool {
        self.title.is_none() && self.description.is_none() && self.card_type.is_none()
    }

    /// Refuse what Forgejo does not take. An empty title is turned away by the form, and an empty
    /// description is ignored: the board keeps the one it has, and the answer is a success
    /// (`services/project/project.go`, `UpdateProject`).
    pub fn check(&self) -> Result<()> {
        if self.title.as_deref().is_some_and(|t| t.trim().is_empty()) {
            return Err(usage("--title cannot be empty"));
        }
        if self.description.as_deref().is_some_and(str::is_empty) {
            return Err(usage(
                "--description cannot be empty: Forgejo keeps the description a board has when \
                 an edit gives none",
            ));
        }
        Ok(())
    }
}

/// Change `board`. Its form replaces every field, so the ones `patch` leaves are read from it
/// first and sent back.
pub async fn edit(
    rt: &mut Runtime,
    scope: &Scope<'_>,
    board: &ProjectRef,
    patch: &Patch,
) -> Result<()> {
    let path = format!("{}/edit", scope.board(board.id));
    let now = parse_form(&crate::web::page(rt, &path).await?.text())?;
    let wanted = Form {
        title: patch.title.clone().unwrap_or_else(|| now.title.clone()),
        description: patch.description.clone().unwrap_or_else(|| now.description.clone()),
        card_type: patch.card_type.map_or_else(|| now.card_type.clone(), |t| t.wire().to_owned()),
    };
    let form = vec![
        ("title".to_owned(), wanted.title.clone()),
        ("content".to_owned(), wanted.description.clone()),
        ("card_type".to_owned(), wanted.card_type.clone()),
    ];
    let sent = crate::web::submit_form(rt, &path, form, scope.index()).await;
    // An edit of an owner's board opens it: `EditProjectPost` in `routers/web/org/projects.go`
    // always sends the status "open" along. The repository's does not.
    if !board.closed || matches!(scope.whose, Whose::Repo(_)) {
        return sent;
    }
    let id = board.id.to_string();
    let close = |title: &str| scope.command("project close", title).flag_value("--id", &id);
    let preview: Option<Error> = match sent {
        Err(e) if withheld(&e) => Some(e),
        // No answer. Whether the board is open says nothing of this edit: somebody else may have
        // opened it, and an edit that is still on its way opens it later. What it holds does.
        Err(e) if e.may_have_arrived() => {
            let after = crate::web::page(rt, &path).await.and_then(|p| parse_form(&p.text()));
            // An edit that changes nothing cannot be told from one that did not arrive.
            if wanted == now || !after.is_ok_and(|after| after == wanted) {
                // By its new title, which it has once the edit has arrived.
                return Err(e.with_arrival(format!(
                    "the board was closed, and the edit opens it when it arrives, which it may \
                     still do; `{}` then closes it again",
                    close(&wanted.title)
                )));
            }
            None
        }
        other => other.map(|()| None)?,
    };
    let closed = set_state(rt, scope, board.id, "close").await.map_err(|e| {
        let mut steps = Steps::default();
        let title = &wanted.title;
        steps.done(format!("board {title:?} was updated, which opened it"));
        steps.failed(format!("close board {title:?} again"), e, [close(title).into()])
    });
    preview.map_or(closed, Err)
}

pub async fn set_state(
    rt: &mut Runtime,
    scope: &Scope<'_>,
    id: ProjectId,
    action: &str,
) -> Result<()> {
    let path = format!("{}/{action}", scope.board(id));
    crate::web::submit(rt, Method::POST, &path, WebBody::None).await
}

pub async fn add_column(
    rt: &mut Runtime,
    scope: &Scope<'_>,
    id: ProjectId,
    title: &str,
    color: &str,
) -> Result<()> {
    let form = vec![
        ("title".to_owned(), title.to_owned()),
        ("sorting".to_owned(), "0".to_owned()),
        ("color".to_owned(), color.to_owned()),
    ];
    crate::web::submit(rt, Method::POST, &scope.board(id), WebBody::Form(form)).await
}

pub async fn edit_column(
    rt: &mut Runtime,
    scope: &Scope<'_>,
    id: ProjectId,
    column: &Column,
    title: &str,
    color: &str,
) -> Result<()> {
    // `sorting` is sent back as it was. The form takes all three fields, so omitting it would
    // renumber the column to 0 and silently move it to the front -- an edit of the title
    // quietly reordering the board is the kind of surprise that erodes trust in a tool.
    let form = vec![
        ("title".to_owned(), title.to_owned()),
        ("sorting".to_owned(), column.sorting.to_string()),
        ("color".to_owned(), color.to_owned()),
    ];
    crate::web::submit(rt, Method::PUT, &scope.column(id, column.id), WebBody::Form(form)).await
}

/// Write a new column order for a whole board.
pub async fn reorder_columns(
    rt: &mut Runtime,
    scope: &Scope<'_>,
    id: ProjectId,
    ordered: &[ColumnId],
) -> Result<()> {
    let columns: Vec<serde_json::Value> = ordered
        .iter()
        .enumerate()
        .map(|(i, cid)| serde_json::json!({ "columnID": cid, "sorting": i }))
        .collect();
    let body = serde_json::to_vec(&serde_json::json!({ "columns": columns }))
        .map_err(|e| usage(format!("could not build the reorder: {e}")))?;
    let path = format!("{}/move", scope.board(id));
    crate::web::submit(rt, Method::POST, &path, WebBody::Json(body)).await
}

/// Where a column should end up.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Move<'a> {
    First,
    Last,
    Before(&'a str),
    After(&'a str),
}

/// The new column order, as ids.
///
/// Pure, and separated from the request for exactly that reason: off-by-one is the entire risk
/// in a reorder, and this is the part a test can pin without a server. Every case below was a
/// wrong answer in a first draft.
pub fn reordered(columns: &[Column], moving: ColumnId, to: Move<'_>) -> Result<Vec<ColumnId>> {
    let mut ids: Vec<ColumnId> = columns.iter().map(|c| c.id).collect();
    let Some(from) = ids.iter().position(|id| *id == moving) else {
        return Err(usage("that column is not on this board"));
    };
    ids.remove(from);

    let index_of = |name: &str| -> Result<usize> {
        let target = column_named(columns, name, "this board")?;
        if target.id == moving {
            return Err(usage("a column cannot be moved relative to itself"));
        }
        // Positions are looked up in the list with the moving column ALREADY REMOVED, so the
        // anchor's index is the one that matters after the removal, not before it. Computing it
        // against the original list is off by one whenever the column moves rightwards.
        ids.iter()
            .position(|id| *id == target.id)
            .ok_or_else(|| usage("the anchor column vanished from the board"))
    };

    let at = match to {
        Move::First => 0,
        Move::Last => ids.len(),
        Move::Before(name) => index_of(name)?,
        Move::After(name) => index_of(name)? + 1,
    };
    ids.insert(at, moving);
    Ok(ids)
}

pub async fn delete_column(
    rt: &mut Runtime,
    scope: &Scope<'_>,
    id: ProjectId,
    column: &Column,
) -> Result<()> {
    // Checked here rather than left to the server. Forgejo refuses this with a bare
    // `errors.New`, which `ctx.ServerError` renders as a 500 with no message -- so a user who
    // tried it got "500 Internal Server Error" for a mistake they could have fixed instantly.
    if column.default {
        return Err(usage(format!(
            "{:?} is the board's default column, where issues land when no column is given, and \
             Forgejo will not delete it. Make another column the default first.",
            column.title
        )));
    }
    let sent =
        crate::web::submit(rt, Method::DELETE, &scope.column(id, column.id), WebBody::None).await;
    // Forgejo answers this refusal with a 500 carrying no message, so if one arrives anyway --
    // the `default` flag above is read from an absence in the template and may not survive every
    // layout -- say what it most likely means beside the error.
    sent.map_err(|e| match e.kind() {
        ErrorKind::WebRefused { status: 500, answer: WebAnswer::Silent, .. } => {
            e.with_hint(format!(
                "Forgejo gives no reason when {:?} is the board's default column, which it will \
                 not delete; make another column the default first",
                column.title
            ))
        }
        _ => e,
    })
}

/// Put issues of `slug` on a board, where they land in its default column, or take them off the
/// one they are on (`None`). An issue is on one board at most, so putting it on one takes it off
/// another.
pub async fn assign_cards(
    rt: &mut Runtime,
    slug: &RepoSlug,
    project: Option<ProjectId>,
    issues: &[IssueId],
) -> Result<()> {
    // A single comma-joined field, not repeated parameters -- verified against a real instance.
    let joined = issues.iter().map(IssueId::to_string).collect::<Vec<_>>().join(",");
    // The route is the repository's, whosever the board is, and 0 is its "no board".
    let project = project.map_or(0, ProjectId::get);
    let path = format!("{slug}/issues/projects?id={project}");
    crate::web::submit(
        rt,
        Method::POST,
        &path,
        WebBody::Form(vec![("issue_ids".to_owned(), joined)]),
    )
    .await
}

/// Move issues into a column.
///
/// `ids` are **internal database ids**, not per-repo issue numbers. They are equal in a
/// repository whose issues were all created in it and diverge as soon as one is transferred, and
/// a move posted with the wrong one silently targets a different issue.
pub async fn move_cards(
    rt: &mut Runtime,
    scope: &Scope<'_>,
    project: ProjectId,
    column: ColumnId,
    ids: &[IssueId],
) -> Result<()> {
    let issues: Vec<serde_json::Value> = ids
        .iter()
        .enumerate()
        .map(|(i, id)| serde_json::json!({ "issueID": id, "sorting": i }))
        .collect();
    let body = serde_json::to_vec(&serde_json::json!({ "issues": issues }))
        .map_err(|e| usage(format!("could not build the move: {e}")))?;
    let path = format!("{}/move", scope.column(project, column));
    crate::web::submit(rt, Method::POST, &path, WebBody::Json(body)).await
}

#[cfg(test)]
mod tests {
    use super::*;

    fn board() -> Vec<Column> {
        ["Backlog", "To Do", "Doing", "Done"]
            .iter()
            .enumerate()
            .map(|(i, t)| Column {
                id: ColumnId::new(i as i64 + 1),
                title: (*t).to_owned(),
                color: None,
                sorting: i as i64,
                default: i == 0,
                cards: Vec::new(),
            })
            .collect()
    }

    fn order(moving: i64, to: Move<'_>) -> Vec<i64> {
        let ids = reordered(&board(), ColumnId::new(moving), to).expect("reorders");
        ids.into_iter().map(ColumnId::get).collect()
    }

    #[test]
    fn a_column_can_be_sent_to_either_end() {
        assert_eq!(order(3, Move::First), [3, 1, 2, 4]);
        assert_eq!(order(2, Move::Last), [1, 3, 4, 2]);
        // A no-op move is still a valid order, not an error.
        assert_eq!(order(1, Move::First), [1, 2, 3, 4]);
        assert_eq!(order(4, Move::Last), [1, 2, 3, 4]);
    }

    /// Bug this prevents: computing the anchor's index against the ORIGINAL list. The moving
    /// column is removed first, so every anchor to its right shifts left by one — which makes a
    /// rightward move land one place short, and only for rightward moves, which is exactly the
    /// kind of asymmetry that survives a casual test.
    #[test]
    fn a_rightward_move_accounts_for_the_gap_the_column_left_behind() {
        // Backlog(1) after Doing(3): remove 1 -> [2,3,4]; 3 is at index 1; insert at 2.
        assert_eq!(order(1, Move::After("Doing")), [2, 3, 1, 4]);
        // And the leftward direction, where the naive answer happens to be right.
        assert_eq!(order(4, Move::After("Backlog")), [1, 4, 2, 3]);
    }

    #[test]
    fn before_and_after_the_same_anchor_differ_by_exactly_one_place() {
        assert_eq!(order(1, Move::Before("Done")), [2, 3, 1, 4]);
        assert_eq!(order(1, Move::After("Done")), [2, 3, 4, 1]);
    }

    #[test]
    fn every_order_is_a_permutation_of_the_board() {
        for to in [Move::First, Move::Last, Move::Before("Doing"), Move::After("To Do")] {
            for moving in 1..=4 {
                // Anchoring a column against itself is refused on purpose, and is covered by
                // its own test; a sweep over every pair necessarily produces those combinations.
                let anchor = match to {
                    Move::Before(n) | Move::After(n) => {
                        board().iter().find(|c| c.title == n).map(|c| c.id.get())
                    }
                    _ => None,
                };
                if anchor == Some(moving) {
                    continue;
                }
                let got = order(moving, to);
                let mut sorted = got.clone();
                sorted.sort_unstable();
                assert_eq!(sorted, [1, 2, 3, 4], "{to:?} of {moving} lost or duplicated a column");
                assert_eq!(got.len(), 4);
            }
        }
    }

    /// Moving a column relative to itself has no meaningful answer, so it is refused rather than
    /// silently treated as a no-op — the user meant something, and it was not this.
    #[test]
    fn a_column_cannot_anchor_against_itself() {
        let err =
            reordered(&board(), ColumnId::new(2), Move::Before("To Do")).expect_err("refuses");
        assert!(err.to_string().contains("itself"), "{err}");
    }

    #[test]
    fn an_unknown_column_or_anchor_is_named_in_the_error() {
        let err = reordered(&board(), ColumnId::new(99), Move::First).expect_err("refuses");
        assert!(err.to_string().contains("not on this board"), "{err}");
        let err = reordered(&board(), ColumnId::new(1), Move::Before("Nope")).expect_err("refuses");
        assert!(err.to_string().contains("Nope"), "{err}");
    }

    /// Bug this prevents: a board past the first page of the index being unlistable, and so
    /// unreachable by title. The page itself never says there is another, so the walk goes on
    /// until a page is empty, or repeats the one before it on a server that ignores `page`. A page
    /// of boards already seen is not the end: new boards push old ones onto the next page.
    #[test]
    fn every_page_of_the_index_is_read() {
        use crate::runtime::testing;
        use forgejo_core::http::FakeTransport;
        use forgejo_core::http::transport::Canned;

        fn page_of(ids: &[i64]) -> Canned {
            let cards: String = ids
                .iter()
                .map(|id| {
                    format!(
                        "<li class=\"milestone-card\"><a class=\"muted tw-break-anywhere\" \
                         href=\"/o/r/projects/{id}\">B{id}</a></li>"
                    )
                })
                .collect();
            Canned::html(200, format!("<div class=\"milestone-list\">{cards}</div>"))
        }
        type Answer = fn(Option<&str>) -> Canned;
        let paged: Answer = |page| match page {
            Some("1") => page_of(&[1, 2]),
            Some("2") => page_of(&[3]),
            _ => page_of(&[]),
        };
        let ignores_page: Answer = |_| page_of(&[1, 2]);
        // Two boards were created between the first request and the second.
        let shifted: Answer = |page| match page {
            Some("1") => page_of(&[5, 4, 3]),
            Some("2") => page_of(&[4, 3]),
            Some("3") => page_of(&[2, 1]),
            _ => page_of(&[]),
        };
        for (answer, ids, requests) in [
            (paged, vec![1, 2, 3], 3),
            (ignores_page, vec![1, 2], 2),
            (shifted, vec![5, 4, 3, 2, 1], 4),
        ] {
            let fake = std::sync::Arc::new(FakeTransport::new().on_fn(
                Method::GET,
                "/o/r/projects",
                move |call| answer(call.query_param("page")),
            ));
            testing::install(testing::Seam {
                transport: fake.clone(),
                git: forgejo_core::context::git::FakeGit::repo,
            });
            let globals = GlobalOpts { repo: "o/r".parse().ok(), ..GlobalOpts::default() };
            let mut listed: Vec<i64> = Vec::new();
            let done = crate::runtime::block_on(async {
                let mut rt = Runtime::new(&globals)?;
                let scope = Scope::resolve(&rt, &globals, None)?;
                listed = list(&mut rt, &scope, StateFilter::Open)
                    .await?
                    .iter()
                    .map(|b| b.id.get())
                    .collect();
                Ok(())
            });
            testing::clear();
            done.expect("lists");
            assert_eq!(listed, ids);
            assert_eq!(fake.call_count(), requests);
        }
    }
}
