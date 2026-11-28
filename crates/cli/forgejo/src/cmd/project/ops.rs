//! The operations behind `fjo project`, and the title→id resolution they all need.
//!
//! # Why every verb resolves a title
//!
//! The project routes are `/projects/{id}` and, below that, a column id. Nobody knows that
//! `Roadmap` is 3 or that its `Done` column is 12, and a command that demanded those numbers
//! would be the raw routes with extra steps. So each verb reads the listing (or the board) and
//! maps the name the user typed onto the id the route wants.
//!
//! An **ambiguous** name is refused with the matches listed, never guessed. The forge is
//! perfectly willing to hold two boards called `Roadmap`, exactly as it holds two milestones
//! called `1.0` — which real testing found, and which is why `fjo milestone` established this
//! rule first.
//!
//! # Two transports
//!
//! Forgejo has no REST API for projects, so its operations drive the web routes behind the
//! board UI with a session cookie and scrape the board's HTML (`super::parse`). Gitea had none
//! before 28 either and this module did the same there; Gitea 28 added the API and its
//! operations moved onto it, as `docs/layers.md` planned: they need only a token, and build
//! what they print from the REST types (`super::model`).
//!
//! The operations of the two are separate functions with the same names. What they share —
//! finding a column by title, and computing a new column order — is at the end.

#[cfg(feature = "gitea")]
use forge_client::Api;
use forge_core::error::{Error, ErrorKind, Result};
#[cfg(feature = "forgejo")]
use forge_core::http::Method;
#[cfg(feature = "forgejo")]
use forge_core::web::WebBody;
#[cfg(feature = "gitea")]
use forge_model::{
    CreateProjectColumnOption, CreateProjectOption, EditProjectColumnOption, EditProjectOption,
    EditProjectOptionState, MoveProjectColumnsOption, MoveProjectIssueOption,
};
#[cfg(feature = "gitea")]
use futures::{StreamExt, TryStreamExt};

#[cfg(feature = "gitea")]
use super::Card;
use super::{Board, Column, ProjectRef};
#[cfg(feature = "forgejo")]
use super::{parse_board, parse_index};
use crate::global::GlobalOpts;
use crate::runtime::Runtime;

// ------------------------------------------------------------------ Forgejo: the web routes

/// Which board tree to talk to: a repository's, or an owner's.
///
/// Forgejo exposes the same verbs under both `/{owner}/{repo}/projects` and
/// `/{owner}/-/projects`, so this is the only thing that differs between them.
#[cfg(feature = "forgejo")]
pub struct Scope {
    base: String,
}

#[cfg(feature = "forgejo")]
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

    pub fn board(&self, id: i64) -> String {
        format!("{}/{id}", self.base)
    }

    pub fn column(&self, project: i64, column: i64) -> String {
        format!("{}/{project}/{column}", self.base)
    }
}

/// Every board on the index, for one state.
#[cfg(feature = "forgejo")]
pub async fn list(rt: &mut Runtime, scope: &Scope, state: &str) -> Result<Vec<ProjectRef>> {
    // `all` is two requests rather than a `state=all` guess: the template offers only open and
    // closed, and a query value Forgejo does not understand would silently return one of them.
    let states: &[&str] = if state == "all" { &["open", "closed"] } else { &[state] };
    let mut out = Vec::new();
    for s in states {
        let path = format!("{}?state={s}", scope.index());
        let resp = crate::web::request(rt, Method::GET, &path, WebBody::None).await?;
        out.extend(parse_index(&resp.text())?);
    }
    Ok(out)
}

/// The board a user named, by title or by `--id`.
#[cfg(feature = "forgejo")]
pub async fn find(
    rt: &mut Runtime,
    scope: &Scope,
    name: &str,
    id: Option<i64>,
) -> Result<ProjectRef> {
    if let Some(id) = id {
        let all = list(rt, scope, "all").await?;
        return all
            .into_iter()
            .find(|p| p.id == id)
            .ok_or_else(|| not_found(&format!("no board with id {id}")));
    }

    // Closed boards are searched too: closing one must not make it unreachable, which is the
    // rule `fjo milestone list -s all` already follows.
    let all = list(rt, scope, "all").await?;
    let mut hits: Vec<ProjectRef> = all.into_iter().filter(|p| p.title == name).collect();
    match hits.len() {
        1 => Ok(hits.remove(0)),
        0 => Err(not_found(&format!("no board called {name:?}"))),
        _ => {
            let ids: Vec<String> = hits.iter().map(|p| p.id.to_string()).collect();
            Err(Error::new(ErrorKind::Usage(format!(
                "{} boards are called {name:?} (ids {}). Name one with --id <ID>.",
                hits.len(),
                ids.join(", ")
            ))))
        }
    }
}

/// A board's full contents.
#[cfg(feature = "forgejo")]
pub async fn view(rt: &mut Runtime, scope: &Scope, id: i64) -> Result<Board> {
    let resp = crate::web::request(rt, Method::GET, &scope.board(id), WebBody::None).await?;
    parse_board(&resp.text())
}

#[cfg(feature = "forgejo")]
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

#[cfg(feature = "forgejo")]
pub async fn set_state(rt: &mut Runtime, scope: &Scope, id: i64, action: &str) -> Result<()> {
    let path = format!("{}/{action}", scope.board(id));
    expect_ok(rt, Method::POST, &path, WebBody::None).await
}

#[cfg(feature = "forgejo")]
pub async fn add_column(
    rt: &mut Runtime,
    scope: &Scope,
    id: i64,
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

#[cfg(feature = "forgejo")]
pub async fn edit_column(
    rt: &mut Runtime,
    scope: &Scope,
    id: i64,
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
#[cfg(feature = "forgejo")]
pub async fn reorder_columns(
    rt: &mut Runtime,
    scope: &Scope,
    id: i64,
    ordered: &[i64],
) -> Result<()> {
    let columns: Vec<serde_json::Value> = ordered
        .iter()
        .enumerate()
        .map(|(i, cid)| serde_json::json!({ "columnID": cid, "sorting": i }))
        .collect();
    let body = serde_json::to_vec(&serde_json::json!({ "columns": columns }))
        .map_err(|e| Error::new(ErrorKind::Usage(format!("could not build the reorder: {e}"))))?;
    let path = format!("{}/move", scope.board(id));
    expect_ok(rt, Method::POST, &path, WebBody::Json(body)).await
}

#[cfg(feature = "forgejo")]
pub async fn delete_column(
    rt: &mut Runtime,
    scope: &Scope,
    id: i64,
    column: &Column,
) -> Result<()> {
    // Checked here rather than left to the server. Forgejo refuses this with a bare
    // `errors.New`, which `ctx.ServerError` renders as a 500 with no message -- so a user who
    // tried it got "500 Internal Server Error" for a mistake they could have fixed instantly.
    if column.default {
        return Err(Error::new(ErrorKind::Usage(format!(
            "{:?} is the board's default column, where issues land when no column is given, and \
             Forgejo will not delete it. Make another column the default first.",
            column.title
        ))));
    }
    let sent = expect_ok(rt, Method::DELETE, &scope.column(id, column.id), WebBody::None).await;
    // Forgejo answers this refusal with a 500 carrying no message, so if one arrives anyway --
    // the `default` flag above is read from an absence in the template and may not survive every
    // layout -- say what it almost certainly means rather than relaying "500".
    sent.map_err(|e| {
        if e.to_string().contains("500") {
            return Error::new(ErrorKind::Usage(format!(
                "Forgejo refused to delete {:?} and gave no reason (it answers a 500 here). The \
                 usual cause is that this is the board's default column, which it will not \
                 delete; make another column the default first.",
                column.title
            )));
        }
        e
    })
}

/// Put issues on a board. They land in its default column.
#[cfg(feature = "forgejo")]
pub async fn add_cards(
    rt: &mut Runtime,
    scope: &Scope,
    project: i64,
    issues: &[i64],
) -> Result<()> {
    // A single comma-joined field, not repeated parameters -- verified against a real instance.
    let joined = issues.iter().map(i64::to_string).collect::<Vec<_>>().join(",");
    let base = scope.index().trim_end_matches("/projects");
    let path = format!("{base}/issues/projects?id={project}");
    expect_ok(rt, Method::POST, &path, WebBody::Form(vec![("issue_ids".to_owned(), joined)])).await
}

/// Move issues into a column.
///
/// `ids` are **internal database ids**, not per-repo issue numbers. They are equal in a
/// repository whose issues were all created in it and diverge as soon as one is transferred, and
/// a move posted with the wrong one silently targets a different issue.
#[cfg(feature = "forgejo")]
pub async fn move_cards(
    rt: &mut Runtime,
    scope: &Scope,
    project: i64,
    column: i64,
    ids: &[i64],
) -> Result<()> {
    let issues: Vec<serde_json::Value> = ids
        .iter()
        .enumerate()
        .map(|(i, id)| serde_json::json!({ "issueID": id, "sorting": i }))
        .collect();
    let body = serde_json::to_vec(&serde_json::json!({ "issues": issues }))
        .map_err(|e| Error::new(ErrorKind::Usage(format!("could not build the move: {e}"))))?;
    let path = format!("{}/move", scope.column(project, column));
    expect_ok(rt, Method::POST, &path, WebBody::Json(body)).await
}

/// Send, and turn anything that is not a success into an error.
///
/// Web routes answer a refused write with a JSON `{"message": …}` and a 4xx, or with a redirect
/// back to the page. Neither is an `Err` from the transport's point of view, so without this a
/// failed write would look exactly like a successful one.
#[cfg(feature = "forgejo")]
async fn expect_ok(rt: &mut Runtime, method: Method, path: &str, body: WebBody) -> Result<()> {
    let resp = crate::web::request(rt, method, path, body).await?;
    if resp.status.is_success() || resp.status.is_redirection() {
        return Ok(());
    }
    let said = serde_json::from_slice::<serde_json::Value>(&resp.body)
        .ok()
        .and_then(|v| v["message"].as_str().map(str::to_owned));
    Err(Error::new(ErrorKind::Usage(match said {
        Some(m) => format!("Forgejo refused that: {m}"),
        None => format!("Forgejo answered {} to {path}", resp.status),
    })))
}

// --------------------------------------------------------------------- Gitea: the REST API

/// The most boards, columns or cards one listing is drained to. A board with more than this is
/// not something a terminal table serves, and an unbounded walk is a hang waiting to happen.
#[cfg(feature = "gitea")]
const RESOLVE_CAP: usize = 1000;

/// Whose boards: a repository's, an organization's, the signed-in user's, or — read-only —
/// another user's.
///
/// Gitea serves the same API under `/repos/{o}/{r}/projects`, `/orgs/{org}/projects` and
/// `/user/projects`. A user's boards can be *managed* only by that user, through `/user`;
/// anyone else gets the public listing at `/users/{u}/projects` and nothing more.
#[cfg(feature = "gitea")]
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Scope {
    Repo { owner: String, repo: String },
    Org(String),
    Me,
    User(String),
}

#[cfg(feature = "gitea")]
impl Scope {
    /// `--owner` names an organization or a user, and the API addresses the two differently,
    /// so which one it is gets asked rather than assumed.
    pub async fn resolve(
        rt: &Runtime,
        globals: &GlobalOpts,
        api: &Api,
        owner: Option<&str>,
    ) -> Result<Self> {
        let Some(owner) = owner else {
            let repo = rt.repo(globals)?;
            return Ok(Self::Repo { owner: repo.slug.owner.clone(), repo: repo.slug.name.clone() });
        };
        match api.org().get(owner).await {
            Ok(_) => return Ok(Self::Org(owner.to_owned())),
            Err(e) if is_not_found(&e) => {}
            Err(e) => return Err(e),
        }
        let me = api.user().get_current().await?;
        if me.login.eq_ignore_ascii_case(owner) {
            Ok(Self::Me)
        } else {
            Ok(Self::User(owner.to_owned()))
        }
    }
}

/// Run one project operation at whichever owner the scope names.
///
/// The three route families take the same arguments after their owner prefix, and the
/// generated user methods are the repository ones with a `current_` prefix, so one macro keeps
/// each operation written once rather than three times.
#[cfg(feature = "gitea")]
macro_rules! at {
    ($api:expr, $scope:expr, $repo_fn:ident / $user_fn:ident ( $($arg:expr),* $(,)? )) => {
        match $scope {
            Scope::Repo { owner, repo } => $api.repo().$repo_fn(owner, repo, $($arg),*).await,
            Scope::Org(org) => $api.org().$repo_fn(org, $($arg),*).await,
            Scope::Me => $api.user().$user_fn($($arg),*).await,
            Scope::User(name) => Err(read_only(name)),
        }
    };
}

/// The same, for the streaming listings, which are collected rather than awaited.
#[cfg(feature = "gitea")]
macro_rules! all {
    ($api:expr, $scope:expr, $repo_fn:ident / $user_fn:ident ( $($arg:expr),* $(,)? )) => {
        match $scope {
            Scope::Repo { owner, repo } => {
                $api.repo().$repo_fn(owner, repo, $($arg,)* &Default::default())
                    .take(RESOLVE_CAP).try_collect().await
            }
            Scope::Org(org) => {
                $api.org().$repo_fn(org, $($arg,)* &Default::default())
                    .take(RESOLVE_CAP).try_collect().await
            }
            Scope::Me => {
                $api.user().$user_fn($($arg,)* &Default::default())
                    .take(RESOLVE_CAP).try_collect().await
            }
            Scope::User(name) => Err(read_only(name)),
        }
    };
}

/// Every board in one state.
#[cfg(feature = "gitea")]
pub async fn list(api: &Api, scope: &Scope, state: &str) -> Result<Vec<ProjectRef>> {
    let state = Some(state.to_owned());
    let boards: Vec<forge_model::Project> = match scope {
        Scope::Repo { owner, repo } => {
            let q = forge_client::query::RepoListProjectsQuery { state, ..Default::default() };
            api.repo().list_projects(owner, repo, &q).take(RESOLVE_CAP).try_collect().await?
        }
        Scope::Org(org) => {
            let q = forge_client::query::OrgListProjectsQuery { state, ..Default::default() };
            api.org().list_projects(org, &q).take(RESOLVE_CAP).try_collect().await?
        }
        Scope::Me => {
            let q =
                forge_client::query::UserCurrentListProjectsQuery { state, ..Default::default() };
            api.user().current_list_projects(&q).take(RESOLVE_CAP).try_collect().await?
        }
        Scope::User(name) => {
            let q = forge_client::query::UserListProjectsQuery { state, ..Default::default() };
            api.user().list_projects(name, &q).take(RESOLVE_CAP).try_collect().await?
        }
    };
    Ok(boards.into_iter().map(ProjectRef::from).collect())
}

/// The board a user named, by title or by `--id`.
#[cfg(feature = "gitea")]
pub async fn find(api: &Api, scope: &Scope, name: &str, id: Option<i64>) -> Result<ProjectRef> {
    // Closed boards are searched too: closing one must not make it unreachable, which is the
    // rule `gea milestone list -s all` already follows.
    let all = list(api, scope, "all").await?;
    if let Some(id) = id {
        return all
            .into_iter()
            .find(|p| p.id == id)
            .ok_or_else(|| not_found(&format!("no board with id {id}")));
    }
    let mut hits: Vec<ProjectRef> = all.into_iter().filter(|p| p.title == name).collect();
    match hits.len() {
        1 => Ok(hits.remove(0)),
        0 => Err(not_found(&format!("no board called {name:?}"))),
        _ => {
            let ids: Vec<String> = hits.iter().map(|p| p.id.to_string()).collect();
            Err(Error::new(ErrorKind::Usage(format!(
                "{} boards are called {name:?} (ids {}). Name one with --id <ID>.",
                hits.len(),
                ids.join(", ")
            ))))
        }
    }
}

/// A board's full contents: its columns in order, and each column's cards.
#[cfg(feature = "gitea")]
pub async fn view(api: &Api, scope: &Scope, board: &ProjectRef) -> Result<Board> {
    let mut columns: Vec<forge_model::ProjectColumn> =
        all!(api, scope, list_project_columns / current_list_project_columns(board.id))?;
    columns.sort_by_key(|c| (c.sorting, c.id));
    let mut out = Vec::with_capacity(columns.len());
    for column in columns {
        let issues: Vec<forge_model::Issue> = all!(
            api,
            scope,
            list_project_column_issues / current_list_project_column_issues(board.id, column.id)
        )?;
        out.push(Column::new(column, issues.into_iter().map(Card::from).collect()));
    }
    Ok(Board { id: board.id, title: board.title.clone(), columns: out })
}

#[cfg(feature = "gitea")]
pub async fn create(
    api: &Api,
    scope: &Scope,
    title: &str,
    description: &str,
    template: &str,
) -> Result<ProjectRef> {
    // `images_and_text` matches what the web UI creates, so a board made here looks the same as
    // one made by hand.
    let body = CreateProjectOption {
        title: title.to_owned(),
        description: Some(description.to_owned()),
        template_type: Some(template.to_owned()),
        card_type: Some("images_and_text".to_owned()),
    };
    let made: forge_model::Project =
        at!(api, scope, create_project / current_create_project(&body))?;
    Ok(made.into())
}

#[cfg(feature = "gitea")]
pub async fn set_state(api: &Api, scope: &Scope, id: i64, closed: bool) -> Result<()> {
    let state = if closed { EditProjectOptionState::Closed } else { EditProjectOptionState::Open };
    let body = EditProjectOption { state: Some(state), ..Default::default() };
    let _: forge_model::Project = at!(api, scope, edit_project / current_edit_project(id, &body))?;
    Ok(())
}

#[cfg(feature = "gitea")]
pub async fn delete(api: &Api, scope: &Scope, id: i64) -> Result<()> {
    at!(api, scope, delete_project / current_delete_project(id))
}

#[cfg(feature = "gitea")]
pub async fn add_column(api: &Api, scope: &Scope, id: i64, title: &str, color: &str) -> Result<()> {
    let body = CreateProjectColumnOption {
        title: title.to_owned(),
        color: Some(color.to_owned()).filter(|c| !c.is_empty()),
    };
    let _: forge_model::ProjectColumn =
        at!(api, scope, create_project_column / current_create_project_column(id, &body))?;
    Ok(())
}

/// Rename or recolour a column. The body is a partial update, so only what changes is sent and
/// the column's position is left alone.
#[cfg(feature = "gitea")]
pub async fn edit_column(
    api: &Api,
    scope: &Scope,
    id: i64,
    column: i64,
    title: Option<&str>,
    color: Option<&str>,
) -> Result<()> {
    let body = EditProjectColumnOption {
        title: title.map(str::to_owned),
        color: color.map(str::to_owned),
        sorting: None,
    };
    let _: forge_model::ProjectColumn =
        at!(api, scope, edit_project_column / current_edit_project_column(id, column, &body))?;
    Ok(())
}

/// Write a new column order for a whole board.
#[cfg(feature = "gitea")]
pub async fn reorder_columns(api: &Api, scope: &Scope, id: i64, ordered: &[i64]) -> Result<()> {
    let body = MoveProjectColumnsOption { column_ids: ordered.to_vec() };
    at!(api, scope, move_project_columns / current_move_project_columns(id, &body))
}

#[cfg(feature = "gitea")]
pub async fn delete_column(api: &Api, scope: &Scope, id: i64, column: &Column) -> Result<()> {
    // Checked here rather than left to the server, so the refusal says what to do about it.
    if column.default {
        return Err(Error::new(ErrorKind::Usage(format!(
            "{:?} is the board's default column, where issues land when no column is given, and \
             Gitea will not delete it. Make another column the default first.",
            column.title
        ))));
    }
    at!(api, scope, delete_project_column / current_delete_project_column(id, column.id))
}

/// Put an issue on a board, in `column`.
///
/// Unlike the web route this replaced, which *set* an issue's whole collection of boards and so
/// had to be sent the ones it was already on, the API adds one placement and leaves the issue's
/// other boards alone.
#[cfg(feature = "gitea")]
pub async fn add_card(api: &Api, scope: &Scope, id: i64, column: i64, issue: i64) -> Result<()> {
    at!(
        api,
        scope,
        add_issue_to_project_column / current_add_issue_to_project_column(id, column, issue)
    )
}

/// Move an issue that is already on a board into another of its columns.
#[cfg(feature = "gitea")]
pub async fn move_card(api: &Api, scope: &Scope, id: i64, column: i64, issue: i64) -> Result<()> {
    let body = MoveProjectIssueOption { column_id: column, sorting: None };
    at!(api, scope, move_project_issue / current_move_project_issue(id, issue, &body))
}

/// The column an issue lands in when none is named: the board's default, as in the web UI.
#[cfg(feature = "gitea")]
pub fn default_column(board: &Board) -> Result<i64> {
    board
        .columns
        .iter()
        .find(|c| c.default)
        .or_else(|| board.columns.first())
        .map(|c| c.id)
        .ok_or_else(|| {
            Error::new(ErrorKind::Usage(format!(
                "{:?} has no columns to put the issue in; add one with `gea project column add`",
                board.title
            )))
        })
}

#[cfg(feature = "gitea")]
fn read_only(user: &str) -> Error {
    Error::new(ErrorKind::Usage(format!(
        "{user} is another user, and Gitea lets only a user manage their own boards. Their boards \
         can be listed (`gea project list --owner {user}`); to change one, sign in as {user}."
    )))
}

#[cfg(feature = "gitea")]
fn is_not_found(e: &Error) -> bool {
    matches!(e.kind(), ErrorKind::ResourceNotFound { .. } | ErrorKind::RouteNotFound { .. })
}

// ----------------------------------------------------------------------------------- shared

/// A column on a board, by title.
pub fn column_of(board: &Board, name: &str) -> Result<i64> {
    let hits: Vec<&Column> = board.columns.iter().filter(|c| c.title == name).collect();
    match hits.len() {
        1 => Ok(hits[0].id),
        0 => {
            let have: Vec<&str> = board.columns.iter().map(|c| c.title.as_str()).collect();
            Err(not_found(&format!(
                "no column called {name:?} on {:?}. It has: {}",
                board.title,
                have.join(", ")
            )))
        }
        _ => Err(Error::new(ErrorKind::Usage(format!(
            "{} columns on {:?} are called {name:?}; rename one",
            hits.len(),
            board.title
        )))),
    }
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
pub fn reordered(columns: &[Column], moving: i64, to: Move<'_>) -> Result<Vec<i64>> {
    let mut ids: Vec<i64> = columns.iter().map(|c| c.id).collect();
    let Some(from) = ids.iter().position(|id| *id == moving) else {
        return Err(not_found("that column is not on this board"));
    };
    ids.remove(from);

    let index_of = |name: &str| -> Result<usize> {
        let target = columns
            .iter()
            .find(|c| c.title == name)
            .ok_or_else(|| not_found(&format!("no column called {name:?} on this board")))?;
        if target.id == moving {
            return Err(Error::new(ErrorKind::Usage(
                "a column cannot be moved relative to itself".to_owned(),
            )));
        }
        // Positions are looked up in the list with the moving column ALREADY REMOVED, so the
        // anchor's index is the one that matters after the removal, not before it. Computing it
        // against the original list is off by one whenever the column moves rightwards.
        ids.iter()
            .position(|id| *id == target.id)
            .ok_or_else(|| not_found("the anchor column vanished from the board"))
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

fn not_found(msg: &str) -> Error {
    Error::new(ErrorKind::Usage(msg.to_owned()))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::cmd::project::Column;

    fn board() -> Vec<Column> {
        ["Backlog", "To Do", "Doing", "Done"]
            .iter()
            .enumerate()
            .map(|(i, t)| Column {
                id: i as i64 + 1,
                title: (*t).to_owned(),
                color: None,
                sorting: i as i64,
                default: i == 0,
                cards: Vec::new(),
            })
            .collect()
    }

    fn order(moving: i64, to: Move<'_>) -> Vec<i64> {
        reordered(&board(), moving, to).expect("reorders")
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
                        board().iter().find(|c| c.title == n).map(|c| c.id)
                    }
                    _ => None,
                };
                if anchor == Some(moving) {
                    continue;
                }
                let got = reordered(&board(), moving, to).expect("reorders");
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
        let err = reordered(&board(), 2, Move::Before("To Do")).expect_err("refuses");
        assert!(err.to_string().contains("itself"), "{err}");
    }

    #[test]
    fn an_unknown_column_or_anchor_is_named_in_the_error() {
        let err = reordered(&board(), 99, Move::First).expect_err("refuses");
        assert!(err.to_string().contains("not on this board"), "{err}");
        let err = reordered(&board(), 1, Move::Before("Nope")).expect_err("refuses");
        assert!(err.to_string().contains("Nope"), "{err}");
    }
}
