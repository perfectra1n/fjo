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

use forgejo_core::error::{Result, usage};
use forgejo_core::http::Method;
use forgejo_core::types::ids::{ColumnId, IssueId, ProjectId};
use forgejo_core::web::WebBody;

use super::parse::{Board, Column, ProjectRef, parse_board, parse_index};
use crate::args::{OpenClosed, StateFilter};
use crate::cmd::support::resolve::{Matching, Miss, pick};
use crate::global::GlobalOpts;
use crate::runtime::Runtime;

/// Which board tree to talk to: a repository's, or an owner's.
///
/// Forgejo exposes the same verbs under both `/{owner}/{repo}/projects` and
/// `/{owner}/-/projects`, so this is the only thing that differs between them.
pub struct Scope {
    base: String,
}

impl Scope {
    pub fn resolve(rt: &Runtime, globals: &GlobalOpts, owner: Option<&str>) -> Result<Self> {
        match owner {
            // The `-` is Forgejo's own placeholder for "this owner, not a repository".
            Some(o) => Ok(Self { base: format!("{o}/-/projects") }),
            None => {
                let repo = rt.repo(globals)?;
                Ok(Self { base: format!("{}/{}/projects", repo.slug.owner, repo.slug.name) })
            }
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

/// Every board on the index, for one state.
pub async fn list(rt: &mut Runtime, scope: &Scope, state: StateFilter) -> Result<Vec<ProjectRef>> {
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
            let path = format!("{}?state={s}&page={page}", scope.index());
            let resp = crate::web::request(rt, Method::GET, &path, WebBody::None).await?;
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

/// The board a user named, by title or by `--id`.
pub async fn find(
    rt: &mut Runtime,
    scope: &Scope,
    name: &str,
    id: Option<ProjectId>,
) -> Result<ProjectRef> {
    // Closed boards are searched too: closing one must not make it unreachable, which is the
    // rule `fjo milestone list -s all` already follows.
    let all = list(rt, scope, StateFilter::All).await?;
    if let Some(id) = id {
        return all
            .into_iter()
            .find(|p| p.id == id)
            .ok_or_else(|| usage(format!("no board with id {id}")));
    }
    pick(&all, name, |p| p.title.as_str(), Matching::Exact).cloned().map_err(|miss| match miss {
        Miss::None { .. } => usage(format!("no board called {name:?}")),
        Miss::Ambiguous { hits } => usage(format!(
            "{} boards are called {name:?} (ids {}). Name one with --id <ID>.",
            hits.len(),
            hits.iter().map(|p| p.id.to_string()).collect::<Vec<_>>().join(", ")
        )),
    })
}

/// A board's full contents.
pub async fn view(rt: &mut Runtime, scope: &Scope, id: ProjectId) -> Result<Board> {
    let resp = crate::web::request(rt, Method::GET, &scope.board(id), WebBody::None).await?;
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
    scope: &Scope,
    title: &str,
    description: &str,
    template: &str,
) -> Result<()> {
    // Lowercase field names, and `card_type` "images_and_text" to match what the web UI creates
    // -- the names established by driving a real instance, not by reading the Go structs, whose
    // field names are NOT what the form binding reads. Since Forgejo 17 both types are strings
    // the project service validates (`text_only`/`images_and_text`, and the template names in
    // `Template::wire`); an absent or numeric card type fails that validation as a 500.
    let form = vec![
        ("title".to_owned(), title.to_owned()),
        ("content".to_owned(), description.to_owned()),
        ("template_type".to_owned(), template.to_owned()),
        ("card_type".to_owned(), "images_and_text".to_owned()),
    ];
    let path = format!("{}/new", scope.index());
    expect_ok(rt, Method::POST, &path, WebBody::Form(form)).await
}

pub async fn set_state(rt: &mut Runtime, scope: &Scope, id: ProjectId, action: &str) -> Result<()> {
    let path = format!("{}/{action}", scope.board(id));
    expect_ok(rt, Method::POST, &path, WebBody::None).await
}

pub async fn add_column(
    rt: &mut Runtime,
    scope: &Scope,
    id: ProjectId,
    title: &str,
    color: &str,
) -> Result<()> {
    let form = vec![
        ("title".to_owned(), title.to_owned()),
        ("sorting".to_owned(), "0".to_owned()),
        ("color".to_owned(), color.to_owned()),
    ];
    expect_ok(rt, Method::POST, &scope.board(id), WebBody::Form(form)).await
}

pub async fn edit_column(
    rt: &mut Runtime,
    scope: &Scope,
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
    expect_ok(rt, Method::PUT, &scope.column(id, column.id), WebBody::Form(form)).await
}

/// Write a new column order for a whole board.
pub async fn reorder_columns(
    rt: &mut Runtime,
    scope: &Scope,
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
    expect_ok(rt, Method::POST, &path, WebBody::Json(body)).await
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
    scope: &Scope,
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
    let sent = expect_ok(rt, Method::DELETE, &scope.column(id, column.id), WebBody::None).await;
    // Forgejo answers this refusal with a 500 carrying no message, so if one arrives anyway --
    // the `default` flag above is read from an absence in the template and may not survive every
    // layout -- say what it almost certainly means rather than relaying "500".
    sent.map_err(|e| {
        // A dry run's withheld request quotes a URL, whose ids may well contain "500".
        if !forgejo_core::dry_run::withheld(&e) && e.to_string().contains("500") {
            return usage(format!(
                "Forgejo refused to delete {:?} and gave no reason (it answers a 500 here). The \
                 usual cause is that this is the board's default column, which it will not \
                 delete; make another column the default first.",
                column.title
            ));
        }
        e
    })
}

/// Put issues on a board. They land in its default column.
pub async fn add_cards(
    rt: &mut Runtime,
    scope: &Scope,
    project: ProjectId,
    issues: &[IssueId],
) -> Result<()> {
    // A single comma-joined field, not repeated parameters -- verified against a real instance.
    let joined = issues.iter().map(IssueId::to_string).collect::<Vec<_>>().join(",");
    let base = scope.index().trim_end_matches("/projects");
    let path = format!("{base}/issues/projects?id={project}");
    expect_ok(rt, Method::POST, &path, WebBody::Form(vec![("issue_ids".to_owned(), joined)])).await
}

/// Move issues into a column.
///
/// `ids` are **internal database ids**, not per-repo issue numbers. They are equal in a
/// repository whose issues were all created in it and diverge as soon as one is transferred, and
/// a move posted with the wrong one silently targets a different issue.
pub async fn move_cards(
    rt: &mut Runtime,
    scope: &Scope,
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
    expect_ok(rt, Method::POST, &path, WebBody::Json(body)).await
}

/// Send, and turn anything that is not a success into an error.
///
/// Web routes answer a refused write with a JSON `{"message": …}` and a 4xx, or with a redirect
/// back to the page. Neither is an `Err` from the transport's point of view, so without this a
/// failed write would look exactly like a successful one.
async fn expect_ok(rt: &mut Runtime, method: Method, path: &str, body: WebBody) -> Result<()> {
    let resp = crate::web::request(rt, method, path, body).await?;
    if resp.status.is_success() || resp.status.is_redirection() {
        return Ok(());
    }
    let said = serde_json::from_slice::<serde_json::Value>(&resp.body)
        .ok()
        .and_then(|v| v["message"].as_str().map(str::to_owned));
    Err(usage(match said {
        Some(m) => format!("Forgejo refused that: {m}"),
        None => format!("Forgejo answered {} to {path}", resp.status),
    }))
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
            Canned::html(200, cards)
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
