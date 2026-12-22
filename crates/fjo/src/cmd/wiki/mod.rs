//! `fjo wiki` — wiki pages and their history.
//!
//! # Why this group exists at all
//!
//! **GitHub has no wiki REST API.** None. `gh` can only open the wiki in a browser, and every
//! GitHub wiki automation in the wild is a `git clone` of the `.wiki` repository followed by
//! text munging. Forgejo exposes the whole thing over REST, so `fjo wiki` is not a
//! reimplementation of something `gh` does — it is a capability `gh` does not have.
//!
//! # The three things that make this more than `fjo raw`
//!
//! 1. **Content is base64.** `WikiPage.content_base64` says so; `sidebar` and `footer` are
//!    encoded too and the specification does *not* say so. They are read with
//!    [`base64::decode_lossy`], which is lenient for exactly that reason.
//! 2. **A partial edit must not blank the page.** `PATCH …/wiki/page/{name}` takes a whole
//!    `CreateWikiPageOptions`, so renaming a page with `--title` and no body would send an empty
//!    `content_base64` and commit an empty page. [`edit`] reads the page first and resends its
//!    content. That is the single most destructive thing in this group and the reason it is not
//!    left to layer 2.
//! 3. **Markdown is for reading.** On a terminal the page is rendered ([`markdown`]); piped, it
//!    is the raw bytes that were committed, so `fjo wiki view Home > Home.md` produces the file.

pub mod clone;
pub(crate) mod markdown;

use clap::{Args as ClapArgs, Subcommand};
use forgejo_client::Api;
use forgejo_core::context::RepoContext;
use forgejo_core::error::{Error, Resource, Result};
use forgejo_core::http::base64;
use forgejo_core::types::RepoSlug;
use forgejo_core::types::sha::abbreviate;
use forgejo_model::{CreateWikiPageOptions, WikiPage, WikiPageMetaData};
use futures::StreamExt;

use crate::args::YesArg;
use crate::cmd::support::{self, BodyOpts, Emit, FieldTable, Prepared, Shown, Window};
use crate::global::GlobalOpts;
use crate::output::{Table, Term, escape};
use crate::runtime::Runtime;

const PAGE_FIELDS: FieldTable = FieldTable::Model(forgejo_client::fields::FIELDS_WIKI_PAGE);
const META_FIELDS: FieldTable =
    FieldTable::Model(forgejo_client::fields::FIELDS_WIKI_PAGE_META_DATA);
const COMMIT_FIELDS: FieldTable = FieldTable::Model(forgejo_client::fields::FIELDS_WIKI_COMMIT);

const LONG_ABOUT: &str = "\
Manage wiki pages and revisions.

Pages use Markdown. In a terminal, page content is formatted; piped output
preserves the original bytes. Select pages by title; spaces and dashes are accepted.

  fjo wiki list
  fjo wiki view Home
  fjo wiki create 'Release Process' -F notes.md
  fjo wiki edit Home -e
  fjo wiki revisions Home
  fjo wiki clone";

#[derive(Debug, ClapArgs)]
#[command(long_about = LONG_ABOUT)]
pub struct Args {
    #[command(subcommand)]
    pub command: Cmd,
}

#[derive(Debug, Subcommand)]
pub enum Cmd {
    /// List the pages
    List,
    #[command(about = "Show one page")]
    View(ViewArgs),
    #[command(about = "Create a page")]
    Create(CreateArgs),
    #[command(about = "Change a page's content or title")]
    Edit(EditArgs),
    /// Delete a page
    Delete(DeleteArgs),
    #[command(about = "A page's commit history")]
    Revisions(RevisionsArgs),
    #[command(about = "Clone the wiki's git repository")]
    Clone(clone::Args),
}

#[derive(Debug, ClapArgs)]
#[command(long_about = "\
Show a wiki page.

Terminal output is formatted and paged. Piped output is the original Markdown
without a header or added newline.

  fjo wiki view Home
  fjo wiki view Home > Home.md
  fjo wiki view Home --sidebar
  fjo wiki view 'Release Process' --web")]
pub struct ViewArgs {
    /// Page title, or its dashed form
    #[arg(value_name = "PAGE")]
    pub page: String,

    /// Show the wiki's _Sidebar instead of the page
    #[arg(long)]
    pub sidebar: bool,

    /// Show the wiki's _Footer instead of the page
    #[arg(long, conflicts_with = "sidebar")]
    pub footer: bool,

    /// Print the page's metadata rather than its content
    #[arg(long, conflicts_with_all = ["sidebar", "footer"])]
    pub meta: bool,

    /// Open the page in the browser instead (prints the address when piped)
    #[arg(short = 'w', long, conflicts_with = "meta")]
    pub web: bool,
}

/// `-b`'s help on the wiki's leaves.
const BODY_HELP: &str = "Body text, inline";
/// `-e`'s help on the wiki's leaves.
const EDITOR_HELP: &str = "Compose the body in the editor (see `fjo help environment`)";

#[derive(Debug, ClapArgs)]
#[command(long_about = "\
Create a wiki page.

Supply the body with -b, -F (file or - for stdin), or -e (the editor).
With -e and no title argument, the editor's first line becomes the title.

  fjo wiki create Home -b 'Welcome.'
  fjo wiki create 'Release Process' -F release.md
  cat notes.md | fjo wiki create Notes -F -")]
// The page is the whole editor buffer here, not a title and a body, so the shared flags keep the
// wording this group has always shown.
#[command(
    mut_arg("body", |a| a.help(BODY_HELP)),
    mut_arg("body_file", |a| a.value_name("PATH")),
    mut_arg("editor", |a| a.help(EDITOR_HELP))
)]
pub struct CreateArgs {
    /// Page title
    #[arg(value_name = "TITLE")]
    pub title: Option<String>,

    #[command(flatten)]
    pub body: BodyOpts,

    /// Commit message; defaults to one naming the page
    #[arg(long, value_name = "TEXT")]
    pub message: Option<String>,
}

#[derive(Debug, ClapArgs)]
#[command(long_about = "\
Edit a wiki page's content or title.

Renaming without a body option preserves the existing content.

  fjo wiki edit Home -b 'Rewritten.'
  fjo wiki edit Home -e
  fjo wiki edit Home --title 'Start Here'")]
// The page is the whole editor buffer here, not a title and a body, so the shared flags keep the
// wording this group has always shown.
#[command(
    mut_arg("body", |a| a.help(BODY_HELP)),
    mut_arg("body_file", |a| a.value_name("PATH")),
    mut_arg("editor", |a| a.help(EDITOR_HELP))
)]
pub struct EditArgs {
    /// Page to change
    #[arg(value_name = "PAGE")]
    pub page: String,

    #[command(flatten)]
    pub body: BodyOpts,

    /// Rename the page
    #[arg(long, value_name = "TITLE")]
    pub title: Option<String>,

    /// Commit message; defaults to one naming the page
    #[arg(long, value_name = "TEXT")]
    pub message: Option<String>,
}

#[derive(Debug, ClapArgs)]
pub struct DeleteArgs {
    /// Page to delete
    #[arg(value_name = "PAGE")]
    pub page: String,

    #[command(flatten)]
    pub yes: YesArg,
}

#[derive(Debug, ClapArgs)]
#[command(long_about = "\
Show a wiki page's commit history.

--limit caps displayed results; the endpoint only supports page-number pagination.")]
pub struct RevisionsArgs {
    /// Page whose history to show
    #[arg(value_name = "PAGE")]
    pub page: String,

    /// Which page of history (1-based)
    #[arg(long, value_name = "N", default_value = "1")]
    pub page_number: i32,
}

impl Cmd {
    fn fields(&self) -> FieldTable {
        match self {
            Self::List => META_FIELDS,
            Self::View(a) if a.meta => PAGE_FIELDS,
            // The point of `view` is the markdown; there is no document to select from or filter,
            // and saying so is more useful than listing WikiPage's fields for a command that will
            // not print them, or than a `--jq` that silently does nothing.
            Self::View(_) => {
                FieldTable::Prose("`wiki view` prints the page's markdown, not a JSON document")
            }
            Self::Create(_) | Self::Edit(_) => PAGE_FIELDS,
            Self::Revisions(_) => COMMIT_FIELDS,
            Self::Delete(_) | Self::Clone(_) => FieldTable::REPORTS,
        }
    }
}

pub fn run(globals: &GlobalOpts, args: &Args) -> Result<()> {
    let Prepared::Ready(emit) = Emit::prepare(globals, args.command.fields())? else {
        return Ok(());
    };
    if let Cmd::Clone(a) = &args.command {
        clone::check(a)?;
    }
    support::in_runtime(globals, emit, async |rt, emit| {
        let api = support::api(rt);
        let slug = wiki_of(&rt.repo(globals)?.slug);
        match &args.command {
            Cmd::List => list(&api, globals, &slug, emit).await,
            Cmd::View(a) if a.web => view_web(rt, &slug, a),
            Cmd::View(a) => view(rt, &api, globals, &slug, a, emit).await,
            Cmd::Create(a) => create(rt, globals, &api, &slug, a, emit).await,
            Cmd::Edit(a) => edit(rt, &api, &slug, a, emit).await,
            Cmd::Delete(a) => delete(rt, &api, &slug, a).await,
            Cmd::Revisions(a) => revisions(&api, globals, &slug, a, emit).await,
            Cmd::Clone(a) => clone::run(rt, &api, &slug, a).await,
        }
    })
}

/// The repository whose wiki `slug` is, when it is the git repository of one: the address of a
/// wiki's clone, and what the checkout it makes resolves to. No repository can be called
/// `NAME.wiki`; Forgejo reserves the ending for this.
fn wiki_of(slug: &RepoSlug) -> RepoSlug {
    match slug.name.strip_suffix(".wiki") {
        Some(name) if !name.is_empty() => RepoSlug::new(slug.owner.clone(), name),
        _ => slug.clone(),
    }
}

// -------------------------------------------------------------------------------------- list

async fn list(api: &Api, globals: &GlobalOpts, slug: &RepoSlug, emit: &mut Emit) -> Result<()> {
    let query = forgejo_client::query::RepoGetWikiPagesQuery::default();
    let window = Window::new(globals);
    let pages: Vec<WikiPageMetaData> = window
        .drain(api.repo().get_wiki_pages(&slug.owner, &slug.name, &query))
        .await
        .map_err(|e| explain(e, slug, None))?;

    let shown = Shown::counted("wiki pages")
        .when_empty(format!(
            "{slug} has no wiki pages. `{}` makes the first one; if the wiki is switched off \
             entirely, enable it in Settings ▸ Units.",
            support::Reach::of(globals).in_repo("wiki create TITLE -b TEXT", slug)
        ))
        .window(window);
    emit.list(&pages, shown, |t| fill_list(t, &pages))
}

/// The `list` table.
pub(crate) fn fill_list(t: &mut Table, pages: &[WikiPageMetaData]) {
    t.headers(["TITLE", "UPDATED", "AUTHOR", "MESSAGE"]);
    for p in pages {
        let (author, when, message) = match &p.last_commit {
            Some(c) => (
                c.author.as_ref().map(|a| a.name.clone()).unwrap_or_default(),
                c.author.as_ref().map(|a| a.date.clone()).unwrap_or_default(),
                first_line(&c.message),
            ),
            None => (String::new(), String::new(), String::new()),
        };
        t.row([
            p.title.clone(),
            support::render::dash(&short_date(&when)),
            support::render::dash(&author),
            support::render::dash(&message),
        ]);
    }
}

// -------------------------------------------------------------------------------------- view

async fn view(
    rt: &Runtime,
    api: &Api,
    globals: &GlobalOpts,
    slug: &RepoSlug,
    args: &ViewArgs,
    emit: &mut Emit,
) -> Result<()> {
    let page = fetch(api, slug, &args.page).await?;

    if args.meta {
        // The metadata view is the one place `--json` makes sense on `view`, and it deliberately
        // does *not* include the decoded content: a 400 KB page inside a table cell is not a
        // view, and `fjo wiki view <page>` already prints it.
        return emit.one_text(&page, |term| render_meta(term, slug, &page));
    }

    let (what, raw) = match (args.sidebar, args.footer) {
        (true, _) => ("sidebar", page.sidebar.as_str()),
        (_, true) => ("footer", page.footer.as_str()),
        _ => ("page", page.content_base64.as_str()),
    };
    let content = base64::decode_lossy(raw);
    if content.trim().is_empty() {
        return emit.empty(&format!("{} has no {what} content", page.title));
    }

    // Piped: the committed bytes, verbatim, with nothing added. This is the contract that makes
    // `fjo wiki view Home > Home.md` produce the file that is in the wiki's git history.
    if !rt.term().tty || globals.output.is_some() {
        return emit.text(&content);
    }

    let body = render_page(
        rt.term(),
        &escape::visible(&page.title),
        &escape::visible(&content),
        page.commit_count,
        !args.sidebar && !args.footer,
        rt.repo(globals)?,
    );

    // A wiki page is the one thing in this wave long enough to want a pager.
    let pager = crate::output::pager::Pager::start(
        rt.term(),
        rt.config().pager(Some(rt.host().as_str())).as_deref(),
    );
    pager.finish(|out| out.write_all(body.as_bytes()))?;
    Ok(())
}

/// `wiki view --web`: the page's address, built locally, so it costs no request. The sidebar and
/// footer are pages of their own, `_Sidebar` and `_Footer`.
fn view_web(rt: &Runtime, slug: &RepoSlug, args: &ViewArgs) -> Result<()> {
    let page = match (args.sidebar, args.footer) {
        (true, _) => "_Sidebar".to_owned(),
        (_, true) => "_Footer".to_owned(),
        (false, false) => wire_name(&args.page),
    };
    let url = support::WebUrl::root(rt).repo(slug)?.segment("wiki")?.segment(&page)?;
    support::Interact::of(rt).open(&url)
}

/// The rendered page, for a terminal: an underlined title, the markdown, and a pointer at the
/// history, which names the wiki of `here` on its instance. Never used when output is piped —
/// that path writes the committed bytes verbatim.
pub(crate) fn render_page(
    term: &Term,
    title: &str,
    content: &str,
    commit_count: i64,
    with_title: bool,
    here: &RepoContext,
) -> String {
    let mut body = String::new();
    if with_title {
        body.push_str(&markdown::title(title, term));
        body.push('\n');
    }
    body.push_str(&markdown::render(content, term));
    if commit_count > 0 {
        body.push_str(&format!(
            "\n{commit_count} revision{} — `{}`\n",
            if commit_count == 1 { "" } else { "s" },
            here.command_with("wiki revisions", &[title])
        ));
    }
    body
}

pub(crate) fn render_meta(term: &Term, slug: &RepoSlug, page: &WikiPage) -> String {
    use std::fmt::Write as _;
    let mut o = String::new();
    let commit = page.last_commit.as_ref();
    let author = commit.and_then(|c| c.author.as_ref());
    let date = author.map(|a| a.date.clone()).unwrap_or_default();
    let name = author.map(|a| a.name.clone()).unwrap_or_default();
    let sha = commit.map(|c| c.sha.clone()).unwrap_or_default();
    if term.tty {
        let _ = writeln!(o, "title      {}", page.title);
        let _ = writeln!(o, "repository {slug}");
        let _ = writeln!(o, "revisions  {}", page.commit_count);
        let _ = writeln!(o, "last       {}", support::render::dash(&date));
        let _ = writeln!(o, "author     {}", support::render::dash(&name));
        let _ = writeln!(o, "commit     {}", support::render::dash(&sha));
        let _ = writeln!(o, "url        {}", support::render::dash(&page.html_url));
        // The decoded length, not the base64 one: `content_base64.len()` is a third larger and
        // would not match what `fjo wiki view Home | wc -c` reports.
        let _ = writeln!(o, "bytes      {}", base64::decode_lossy(&page.content_base64).len());
    } else {
        let _ = writeln!(o, "{}\t{}\t{}\t{}", page.title, page.commit_count, sha, page.html_url);
    }
    o
}

// ------------------------------------------------------------------------------ create / edit

async fn create(
    rt: &Runtime,
    globals: &GlobalOpts,
    api: &Api,
    slug: &RepoSlug,
    args: &CreateArgs,
    emit: &mut Emit,
) -> Result<()> {
    // `-e` with no title: the first line is the title and the rest is the body, which is the
    // fixed meaning of `-e` in `docs/porcelain-conventions.md`. With a title argument the whole
    // buffer is the body, because the title is already known and stealing its first line would
    // silently delete a heading.
    let (title, content) = match (&args.title, args.body.editor) {
        (None, true) => {
            let holds = support::interact::Holds::NameAndPage;
            let buffer = support::Interact::of(rt).edit("", support::Ext::Page, holds)?;
            split_title(&buffer)?
        }
        (Some(t), _) => {
            let content = args.body.read(rt, "", support::Ext::Page)?.ok_or_else(|| {
                support::usage(
                    "a new page needs content; pass -b TEXT, -F FILE (or -F - for stdin), \
                     or -e to write it in your editor",
                )
            })?;
            (t.clone(), content)
        }
        (None, false) => {
            return Err(support::usage(format!(
                "name the page: `{}`, or use -e and make the first line of the buffer the title",
                support::Reach::of(globals).in_repo("wiki create", slug).operand("TITLE")
            )));
        }
    };

    let body = CreateWikiPageOptions {
        content_base64: Some(base64::encode(&content)),
        message: Some(args.message.clone().unwrap_or_else(|| format!("Create {title}"))),
        title: Some(title.clone()),
    };
    let page = api
        .repo()
        .create_wiki_page(&slug.owner, &slug.name, &body)
        .await
        .map_err(|e| explain(e, slug, Some(&title)))?;
    support::interact::delivered();
    report(emit, &page, &format!("Created {} in {slug}'s wiki", page.title))
}

async fn edit(
    rt: &Runtime,
    api: &Api,
    slug: &RepoSlug,
    args: &EditArgs,
    emit: &mut Emit,
) -> Result<()> {
    if !args.body.given() && args.title.is_none() {
        return Err(support::usage(
            "nothing to change; pass -b/-F/-e for new content or --title to rename the page",
        ));
    }

    // Read before writing, always. `PATCH …/wiki/page/{name}` replaces the whole page, so a
    // rename with no body would commit an empty one — and `-e` needs the current text to edit.
    let current = fetch(api, slug, &args.page).await?;
    if current.content_base64.is_empty() && (args.body.editor || !args.body.given()) {
        check_empty(api, slug, &args.page).await?;
    }
    let seed = if args.body.editor { editable(&current)? } else { String::new() };
    let content = match args.body.read(rt, &seed, support::Ext::Page)? {
        Some(content) => base64::encode(content),
        // As the server sent it: decoding it to text would change a page that is not UTF-8.
        None => current.content_base64.clone(),
    };
    let title = args.title.as_deref().unwrap_or(&current.title);

    let body = CreateWikiPageOptions {
        content_base64: Some(content),
        message: Some(args.message.clone().unwrap_or_else(|| format!("Update {title}"))),
        // Never omitted, though the spec marks it optional and calls an absent one "unchanged":
        // Forgejo turns an absent title into the page name `unnamed`, so a content edit renamed
        // the page. Not renaming means resending the title the page already has.
        title: Some(title.to_owned()),
    };
    let page = api
        .repo()
        .edit_wiki_page(&slug.owner, &slug.name, &wire_name(&args.page), &body)
        .await
        .map_err(|e| explain(e, slug, Some(&args.page)))?;
    support::interact::delivered();

    let what = match &args.title {
        Some(t) => format!("Renamed {} to {t}", current.title),
        None => format!("Updated {}", page.title),
    };
    report(emit, &page, &what)
}

async fn delete(rt: &Runtime, api: &Api, slug: &RepoSlug, args: &DeleteArgs) -> Result<()> {
    support::confirm(
        args.yes,
        support::Action::Question(&format!("Delete the wiki page {:?} from {slug}?", args.page)),
    )?;
    api.repo()
        .delete_wiki_page(&slug.owner, &slug.name, &wire_name(&args.page))
        .await
        .map_err(|e| explain(e, slug, Some(&args.page)))?;
    support::note(rt.term(), &format!("Deleted {}", args.page));
    Ok(())
}

// --------------------------------------------------------------------------------- revisions

async fn revisions(
    api: &Api,
    globals: &GlobalOpts,
    slug: &RepoSlug,
    args: &RevisionsArgs,
    emit: &mut Emit,
) -> Result<()> {
    // The server's pages are of its own size here, with no way to ask for another.
    let window = Window::new(globals);
    let name = wire_name(&args.page);
    let (commits, total) = window
        .pages(api.client(), async |page, _| {
            let page = args.page_number.saturating_add(page - 1);
            let query =
                forgejo_client::query::RepoGetWikiPageRevisionsQuery::default().with_page(page);
            let list = api
                .repo()
                .get_wiki_page_revisions(&slug.owner, &slug.name, &name, &query)
                .await
                .map_err(|e| explain(e, slug, Some(&args.page)))?;
            Ok((list.commits, u64::try_from(list.count).ok()))
        })
        .await?;
    // The wiki's own `count`, so this is one of the few tables that can honestly say "N of M"
    // rather than only counting what it printed.
    let shown = Shown::counted("revisions")
        .total(total)
        .when_empty(format!("No revisions on page {} of {}'s history", args.page_number, args.page))
        .window(window);
    emit.list(&commits, shown, |t| fill_revisions(t, &commits))
}

/// The `revisions` table.
pub(crate) fn fill_revisions(t: &mut Table, commits: &[forgejo_model::WikiCommit]) {
    t.headers(["SHA", "WHEN", "AUTHOR", "MESSAGE"]);
    for c in commits {
        let author = c.author.as_ref();
        t.row([
            abbreviate(&c.sha, WIKI_SHA_WIDTH).to_owned(),
            support::render::dash(&short_date(&author.map(|a| a.date.clone()).unwrap_or_default())),
            support::render::dash(&author.map(|a| a.name.clone()).unwrap_or_default()),
            support::render::dash(&first_line(&c.message)),
        ]);
    }
}

// ------------------------------------------------------------------------------------ shared

async fn fetch(api: &Api, slug: &RepoSlug, page: &str) -> Result<WikiPage> {
    api.repo()
        .get_wiki_page(&slug.owner, &slug.name, &wire_name(page))
        .await
        .map_err(|e| explain(e, slug, Some(page)))
}

/// Refuse to take a page the API sent no content for as an empty one, unless it is.
///
/// The API answers a page over its size limit (`[api] DEFAULT_MAX_BLOB_SIZE`) as an empty one, and
/// sending that back would empty it. Only the web page has the content. It takes no token, so a
/// wiki that cannot be read without a login is refused too.
async fn check_empty(api: &Api, slug: &RepoSlug, page: &str) -> Result<()> {
    let client = api.client();
    let url = support::WebUrl::from_server(client.web_base())
        .repo(slug)?
        .path("wiki/raw")
        .segment(&wire_name(page))?;
    let first = async {
        let (_, mut body) = client.web_bytes(url.as_str()).await?;
        while let Some(chunk) = body.next().await {
            if !chunk?.is_empty() {
                return Ok(false);
            }
        }
        Ok::<_, Error>(true)
    };
    let why = match first.await {
        Ok(true) => return Ok(()),
        Ok(false) => "it is not empty".to_owned(),
        Err(e) => format!(
            "fjo could not check that it is empty ({})",
            forgejo_core::error::render::error_line(&e)
        ),
    };
    Err(support::usage(format!(
        "the server sent no content for the wiki page {:?}, and {why}. The API leaves out the \
         content of a page over its size limit. Pass the whole new content with -F <file>, or \
         change the page in a clone of the wiki",
        forgejo_core::http::redact::name(page)
    )))
}

/// The path segment Forgejo wants for a page title.
///
/// Forgejo stores a page as a file whose name has spaces replaced by dashes, and the API's
/// `{pageName}` is that file name. A user who reads `Release Process` off `fjo wiki list` and
/// pastes it back must not get a 404, so the substitution happens here rather than in their head.
/// A title that already uses dashes is unaffected, which is why this is safe to apply always.
fn wire_name(title: &str) -> String {
    title.trim().replace(' ', "-")
}

/// The title and the page of an editor buffer ([`support::editor::split_page`]).
fn split_title(buffer: &str) -> Result<(String, String)> {
    let (title, page) = support::editor::split_page(buffer);
    if title.is_empty() {
        return Err(support::usage(
            "the editor buffer's first line is the page title, and it was empty; nothing was sent",
        ));
    }
    Ok((title.to_owned(), page.to_owned()))
}

/// The text of a page as an editor session starts from it. One that is not UTF-8 cannot be edited
/// as text without replacing the bytes that are not, so it is refused.
fn editable(page: &WikiPage) -> Result<String> {
    match base64::decode(&page.content_base64) {
        Some(bytes) => String::from_utf8(bytes).map_err(|_| {
            support::usage(format!(
                "the wiki page {:?} is not UTF-8 text, so the editor would change it; \
                 replace it with -F <file>",
                page.title
            ))
        }),
        None => Ok(page.content_base64.clone()),
    }
}

fn report(emit: &mut Emit, page: &WikiPage, what: &str) -> Result<()> {
    if emit.machine() {
        return emit.json(page);
    }
    emit.done(what);
    if !page.html_url.is_empty() {
        emit.done(&page.html_url);
    }
    Ok(())
}

fn first_line(s: &str) -> String {
    s.lines().next().unwrap_or("").trim().to_owned()
}

/// How many digits of a revision the wiki's table shows: one more than elsewhere, as the
/// table has always shown them.
const WIKI_SHA_WIDTH: usize = 8;

/// A git commit date (`2026-09-12T14:03:00+02:00`) trimmed to `2026-09-12 14:03`.
///
/// `WikiCommit`'s author date is a bare `String` in the specification rather than a timestamp, so
/// this is string surgery on purpose: parsing it into a `Timestamp` and formatting it back would
/// turn an unexpected format into a missing cell, and the raw value is more useful than nothing.
fn short_date(raw: &str) -> String {
    let s = raw.trim();
    match s.split_once('T') {
        Some((date, time)) => {
            let hm: String = time.chars().take(5).collect();
            format!("{date} {hm}")
        }
        None => s.to_owned(),
    }
}

/// Turn a bare 404 into the two explanations that actually apply to a wiki.
///
/// Forgejo answers 404 both for "no such page" and for "this repository's wiki unit is disabled",
/// and the remedies are completely different. Guessing one leaves half of all users checking the
/// wrong thing.
///
/// The explanation is a hint on the 404, which stays a not-found (exit 5) with its request.
fn explain(e: Error, slug: &RepoSlug, page: Option<&str>) -> Error {
    if !e.is_not_found() {
        return e;
    }
    let command = |words| support::command(words).with_repo(slug);
    let (kind, id, hint) = match page {
        Some(p) => (
            Resource::WikiPage,
            p.to_owned(),
            format!(
                "{slug} has no wiki page {p:?} — check `{}`. If the list is also empty, the \
                 repository's wiki may be switched off (Settings ▸ Units ▸ Wiki), or this may be \
                 a mirror whose wiki was never cloned.",
                command("wiki list")
            ),
        ),
        None => (
            Resource::Other("wiki"),
            slug.to_string(),
            format!(
                "{slug} has no wiki. Enable it in Settings ▸ Units ▸ Wiki, or check `{}`.",
                command("repo view --json has_wiki")
            ),
        ),
    };
    e.retarget_not_found(kind, id, Some(slug)).with_hint(hint)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::cmd::support::testing::example as testing;
    use forgejo_core::error::ErrorKind;
    use forgejo_core::http::transport::{Canned, FakeTransport};
    use std::sync::Arc;

    const PAGES: &str = r#"[
      {"title":"Home","sub_url":"Home","html_url":"https://git.example.org/them/proj/wiki/Home",
       "last_commit":{"sha":"0123456789abcdef","message":"Add a home page\n\nmore",
                      "author":{"name":"alice","email":"a@example.invalid",
                                "date":"2026-09-10T09:15:00+00:00"}}},
      {"title":"Release Process","sub_url":"Release-Process",
       "html_url":"https://git.example.org/them/proj/wiki/Release-Process",
       "last_commit":{"sha":"fedcba9876543210","message":"Document the release",
                      "author":{"name":"bob","email":"b@example.invalid",
                                "date":"2026-09-11T16:40:00+00:00"}}}
    ]"#;

    /// `# Wiki` + a list, base64-encoded, which is how the API sends a page.
    fn page_json(title: &str, markdown: &str) -> String {
        serde_json::json!({
            "title": title,
            "content_base64": base64::encode(markdown),
            "commit_count": 3,
            "html_url": format!("https://git.example.org/them/proj/wiki/{title}"),
            "sub_url": title,
            "sidebar": "",
            "footer": "",
            "last_commit": {
                "sha": "0123456789abcdef",
                "message": "Add a home page",
                "author": {"name": "alice", "email": "a@example.invalid",
                           "date": "2026-09-10T09:15:00+00:00"}
            }
        })
        .to_string()
    }

    fn pages() -> Vec<WikiPageMetaData> {
        serde_json::from_str(PAGES).expect("the fixture is valid WikiPageMetaData JSON")
    }

    /// Bug this prevents: `edit` with only `--title` sending an empty `content_base64` and
    /// committing a blank page. `PATCH …/wiki/page/{name}` replaces the whole page, so the current
    /// content has to be read and resent — this is the most destructive thing in the group.
    #[tokio::test]
    async fn renaming_a_page_resends_its_content_rather_than_blanking_it() {
        let markdown = "# Home\n\nWelcome to the wiki.\n";
        let fake = Arc::new(
            FakeTransport::new()
                .on(
                    testing::method("GET"),
                    "/api/v1/repos/them/proj/wiki/page/Home",
                    Canned::json(200, page_json("Home", markdown)),
                )
                .on(
                    testing::method("PATCH"),
                    "/api/v1/repos/them/proj/wiki/page/Home",
                    Canned::json(200, page_json("Start Here", markdown)),
                )
                .fallback(Canned::json(404, r#"{"message":"no"}"#)),
        );
        let api = testing::api(fake.clone());
        let slug = RepoSlug::new("them", "proj");

        let current = fetch(&api, &slug, "Home").await.unwrap();
        let existing = base64::decode_lossy(&current.content_base64);
        assert_eq!(existing, markdown, "the fixture must round-trip through base64");
        let body = CreateWikiPageOptions {
            content_base64: Some(base64::encode(&existing)),
            message: Some("Update Home".to_owned()),
            title: Some("Start Here".to_owned()),
        };
        api.repo().edit_wiki_page("them", "proj", &wire_name("Home"), &body).await.unwrap();

        let call =
            &fake.calls_to(&testing::method("PATCH"), "/api/v1/repos/them/proj/wiki/page/Home")[0];
        let sent: serde_json::Value =
            serde_json::from_slice(call.body.as_ref().expect("a JSON body")).unwrap();
        assert_eq!(sent["title"], "Start Here");
        assert_ne!(sent["content_base64"], "", "an empty body would commit a blank page");
        assert_eq!(base64::decode_lossy(sent["content_base64"].as_str().unwrap()), markdown);
    }

    /// Bug this prevents: addressing a page by its display title, so `Release Process` 404s.
    /// Forgejo's `{pageName}` is the dashed file name.
    #[tokio::test]
    async fn a_title_with_spaces_is_requested_by_its_dashed_page_name() {
        let fake = Arc::new(
            FakeTransport::new()
                .on(
                    testing::method("GET"),
                    "/api/v1/repos/them/proj/wiki/page/Release-Process",
                    Canned::json(200, page_json("Release Process", "steps")),
                )
                .fallback(Canned::json(404, r#"{"message":"no"}"#)),
        );
        let api = testing::api(fake.clone());
        let page = fetch(&api, &RepoSlug::new("them", "proj"), "Release Process").await.unwrap();
        assert_eq!(page.title, "Release Process");
        assert_eq!(
            fake.calls_to(
                &testing::method("GET"),
                "/api/v1/repos/them/proj/wiki/page/Release-Process"
            )
            .len(),
            1
        );
    }

    fn render_list(term: &Term, pages: &[WikiPageMetaData]) -> String {
        testing::listed(term, pages, Shown::counted("wiki pages"), |t| fill_list(t, pages))
    }

    #[test]
    fn the_list_table_renders_the_same_data_two_ways() {
        insta::assert_snapshot!("wiki_list_human", render_list(&testing::term(), &pages()));
        insta::assert_snapshot!("wiki_list_piped", render_list(&Term::piped(), &pages()));
    }

    #[test]
    fn the_json_output_uses_the_apis_own_field_names() {
        insta::assert_snapshot!(
            "wiki_list_json",
            testing::as_json(META_FIELDS, "title,sub_url,html_url", &pages())
        );
    }

    /// The rendered page, on a colourless terminal: headings lose their hashes, list items gain a
    /// bullet, and the revision pointer is appended.
    #[test]
    fn a_page_renders_with_its_title_and_a_pointer_at_its_history() {
        let markdown = "# Home\n\nWelcome.\n\n- one\n- two\n";
        let here = crate::cmd::support::testing::here("o", "r");
        insta::assert_snapshot!(
            "wiki_view_human",
            render_page(&testing::term(), "Home", markdown, 3, true, &here)
        );
    }

    /// Bug this prevents: the history pointer naming `fjo wiki revisions <title>` with neither
    /// `--host` nor `-R`, so pasted anywhere but the checkout it lists another wiki's history.
    #[test]
    fn the_history_pointer_names_this_wiki_on_this_instance() {
        let here = crate::cmd::support::testing::here("o", "r");
        let page = render_page(&testing::term(), "Release Process", "x", 2, false, &here);
        assert!(
            page.contains("`fjo wiki revisions 'Release Process' --host git.example.org -R o/r`"),
            "{page}"
        );
        // A title of one plain word is left as it is, and a quote in one is escaped.
        for (title, word) in [("Home", "Home"), ("it's", r"'it'\''s'")] {
            let page = render_page(&testing::term(), title, "x", 2, false, &here);
            let command = format!("`fjo wiki revisions {word} --host git.example.org -R o/r`");
            assert!(page.contains(&command), "{page}");
        }
    }

    #[test]
    fn the_revisions_table_says_n_of_m_because_the_wiki_reports_a_total() {
        let commits: Vec<forgejo_model::WikiCommit> = serde_json::from_str(
            r#"[
              {"sha":"0123456789abcdef","message":"Add a home page\n\nmore",
               "author":{"name":"alice","email":"a@example.invalid",
                         "date":"2026-09-10T09:15:00+00:00"}}
            ]"#,
        )
        .unwrap();
        insta::assert_snapshot!(
            "wiki_revisions_human",
            testing::listed(
                &testing::term(),
                &commits,
                Shown::counted("revisions").total(Some(12)),
                |t| fill_revisions(t, &commits)
            )
        );
    }

    /// Bug this prevents: pasting a title straight out of `fjo wiki list` into
    /// `fjo wiki view` and getting a 404, because Forgejo addresses the page by its
    /// dash-separated file name.
    #[test]
    fn a_title_with_spaces_becomes_the_dashed_page_name() {
        assert_eq!(wire_name("Release Process"), "Release-Process");
        assert_eq!(wire_name("  Home  "), "Home");
        // Already dashed, and titles that mix both, are unchanged — so the substitution is safe
        // to apply unconditionally.
        assert_eq!(wire_name("Release-Process"), "Release-Process");
        assert_eq!(wire_name("A-B C"), "A-B-C");
    }

    #[test]
    fn the_editor_buffers_first_line_is_the_title() {
        let (title, body) = split_title("Release Process\n\nStep one.\nStep two.\n").unwrap();
        assert_eq!(title, "Release Process");
        assert_eq!(body, "\nStep one.\nStep two.\n", "only the title line is not the page's");
        let (title, body) = split_title("\u{feff}Home\r\n# Hi\r\n").unwrap();
        assert_eq!((title.as_str(), body.as_str()), ("Home", "# Hi\r\n"));
        // A title-only buffer is legal: an empty page is a real thing to create.
        let (title, body) = split_title("Home\n").unwrap();
        assert_eq!((title.as_str(), body.as_str()), ("Home", ""));
        assert!(split_title("\n\nbody only").is_err());
    }

    /// The page content `fjo wiki <argv>` sent, with an editor that saves `saved`, on a wiki
    /// whose page `Home` holds `held`.
    fn sent_page(argv: &[&str], saved: &[u8], held: &[u8]) -> forgejo_core::Result<Vec<u8>> {
        sent_page_with(argv, saved, held, Canned::json(599, "{}"))
    }

    /// [`sent_page`], with what the page's address on the web answers.
    fn sent_page_with(
        argv: &[&str],
        saved: &[u8],
        held: &[u8],
        raw: Canned,
    ) -> forgejo_core::Result<Vec<u8>> {
        use crate::cmd::support::testing as t;
        let dir = tempfile::tempdir().expect("a temporary directory");
        let buffer = dir.path().join("saved");
        std::fs::write(&buffer, saved).unwrap();
        let mut page: serde_json::Value = serde_json::from_str(&page_json("Home", "")).unwrap();
        page["content_base64"] = base64::encode(held).into();
        let answer = Canned::json(200, page.to_string());
        let wiki = "/api/v1/repos/o/r/wiki";
        let fake = t::on(t::transport(), "GET", &format!("{wiki}/page/Home"), answer.clone());
        let fake = t::on(fake, "PATCH", &format!("{wiki}/page/Home"), answer.clone());
        let fake = t::on(fake, "GET", "/o/r/wiki/raw/Home", raw);
        let fake = Arc::new(t::on(fake, "POST", &format!("{wiki}/new"), answer));
        crate::runtime::testing::configure("editor", &format!("cp '{}'", buffer.display()));
        t::run_argv(argv, Arc::clone(&fake), t::checkout)?;
        let writes: Vec<_> = fake.calls().into_iter().filter(|c| c.method != "GET").collect();
        let [write] = writes.as_slice() else { panic!("one write: {writes:?}") };
        let sent: serde_json::Value = serde_json::from_str(&write.body_str()).expect("JSON");
        let content = sent["content_base64"].as_str().expect("the content").to_owned();
        Ok(base64::decode(&content).expect("base64"))
    }

    /// Bug this prevents: a wiki page, which is a file in git, losing its final newline and its
    /// line endings because somebody opened it in an editor.
    #[cfg(unix)]
    #[test]
    fn a_page_from_the_editor_is_sent_byte_for_byte() {
        let saved = b"# Home\r\n\r\n  indented  \r\n\r\n";
        for argv in [&["wiki", "edit", "Home", "-e"][..], &["wiki", "create", "Home", "-e"]] {
            assert_eq!(sent_page(argv, saved, b"x").unwrap(), saved, "{argv:?}");
        }
        let titled = [b"Home\r\n".as_slice(), saved].concat();
        assert_eq!(sent_page(&["wiki", "create", "-e"], &titled, b"x").unwrap(), saved);
    }

    /// Bug this prevents: a rename or an edit replacing every byte of a page that is not UTF-8
    /// with a replacement character.
    #[cfg(unix)]
    #[test]
    fn a_page_that_is_not_utf8_is_renamed_as_it_is_and_not_edited() {
        let held = b"caf\xe9\r\n";
        let rename = ["wiki", "edit", "Home", "--title", "Start"];
        assert_eq!(sent_page(&rename, b"", held).unwrap(), held);
        let e = sent_page(&["wiki", "edit", "Home", "-e"], b"new", held).unwrap_err();
        assert_eq!(e.exit_code(), 2);
        assert!(e.to_string().contains("not UTF-8"), "{e}");
    }

    /// Bug this prevents: a rename, or an edit that starts from the page, emptying a page the API
    /// answers without its content because it is over the size limit.
    #[cfg(unix)]
    #[test]
    fn a_page_sent_without_its_content_is_not_taken_for_an_empty_one() {
        let rename = ["wiki", "edit", "Home", "--title", "Start"];
        let editor = ["wiki", "edit", "Home", "-e"];
        let text = |body: &str| Canned::text(200, body);
        for argv in [&rename[..], &editor] {
            for (raw, why) in [
                (text("# Large"), "it is not empty"),
                (Canned::json(404, "{}"), "could not check that it is empty"),
            ] {
                let e = sent_page_with(argv, b"new", b"", raw).unwrap_err();
                assert_eq!(e.exit_code(), 2, "{argv:?}");
                assert!(e.to_string().contains(why), "{argv:?}: {e}");
            }
        }
        // One that is empty, and one replaced whole, for which nothing more is read.
        assert_eq!(sent_page_with(&rename, b"", b"", text("")).unwrap(), b"");
        assert_eq!(sent_page_with(&editor, b"new", b"", text("")).unwrap(), b"new");
        assert_eq!(sent_page(&["wiki", "edit", "Home", "-b", "new"], b"", b"").unwrap(), b"new");
    }

    #[test]
    fn a_git_date_is_trimmed_to_the_minute_and_an_unknown_shape_survives() {
        assert_eq!(short_date("2026-09-12T14:03:22+02:00"), "2026-09-12 14:03");
        assert_eq!(short_date("who knows"), "who knows");
        assert_eq!(short_date(""), "");
    }

    /// Bug this prevents: a 404 on a wiki endpoint being reported as a missing page when the
    /// actual cause is the repository's wiki unit being switched off — two different remedies
    /// behind one status code.
    #[test]
    fn a_404_offers_both_explanations() {
        let e = explain(
            Error::new(ErrorKind::ResourceNotFound {
                kind: forgejo_core::error::Resource::WikiPage,
                id: "Home".to_owned(),
                slug: None,
                org: None,
                // Discovered locally: there was no server reply to quote.
                server_message: None,
            }),
            &RepoSlug::new("them", "proj"),
            Some("Home"),
        );
        // Still a not-found: exit 5, so a script testing for "not found" sees one.
        assert_eq!(e.exit_code(), 5);
        assert!(matches!(*e.kind, ErrorKind::ResourceNotFound { .. }), "{:?}", e.kind);
        let msg =
            forgejo_core::error::render::render(&e, forgejo_core::error::render::Color::Never);
        assert!(msg.contains("no wiki page"), "{msg}");
        assert!(msg.contains("switched off"), "{msg}");
    }

    /// `--web` builds the page's address from its dashed name, with no request; the sidebar and
    /// footer are their own pages.
    #[test]
    fn wiki_view_web_builds_the_dashed_page_url() {
        use crate::cmd::support::testing as t;
        let fake = std::sync::Arc::new(t::transport());
        for (argv, want) in [
            (&["wiki", "view", "Release Process", "--web"][..], "wiki/Release-Process"),
            (&["wiki", "view", "Home", "-w", "--sidebar"], "wiki/_Sidebar"),
            (&["wiki", "view", "Home", "-w", "--footer"], "wiki/_Footer"),
        ] {
            let (r, out) = t::run_captured(argv, std::sync::Arc::clone(&fake), t::checkout);
            r.unwrap_or_else(|e| panic!("{argv:?}: {e}"));
            assert_eq!(out, format!("https://forge.test/o/r/{want}\n"), "{argv:?}");
        }
        assert!(t::requests(&fake).is_empty(), "{:?}", t::requests(&fake));
    }
}

/// The whole output contract of every leaf, as the binary runs it.
#[cfg(test)]
mod output_contract {
    use std::sync::Arc;

    use crate::cmd::support::testing as t;
    use forgejo_core::http::transport::Canned;

    const PAGES: &str = r#"[
      {"title":"Home","sub_url":"Home","html_url":"https://git.example.org/them/proj/wiki/Home",
       "last_commit":{"sha":"0123456789abcdef","message":"Add a home page\n\nmore",
                      "author":{"name":"alice","email":"a@example.invalid",
                                "date":"2026-09-10T09:15:00+00:00"}}}
    ]"#;
    const REVISIONS: &str = r#"{"count":5,"commits":[
      {"sha":"0123456789abcdef","message":"Add a home page\n\nmore",
       "author":{"name":"alice","email":"a@example.invalid","date":"2026-09-10T09:15:00+00:00"}}]}"#;

    fn page() -> String {
        serde_json::json!({
            "title": "Home",
            "content_base64": forgejo_core::http::base64::encode("# Wiki\n\n- one\n"),
            "commit_count": 3,
            "html_url": "https://git.example.org/them/proj/wiki/Home",
            "sub_url": "Home",
            "sidebar": "",
            "footer": "",
            "last_commit": {
                "sha": "0123456789abcdef",
                "message": "Add a home page",
                "author": {"name": "alice", "email": "a@example.invalid",
                           "date": "2026-09-10T09:15:00+00:00"}
            }
        })
        .to_string()
    }

    /// Bug this prevents: a page with no sidebar leaving an earlier run's sidebar in
    /// `--output`'s file, where a script would commit it back as this page's.
    #[test]
    fn an_empty_page_replaces_an_old_output_file() {
        let fake = t::on(
            t::transport(),
            "GET",
            "/api/v1/repos/them/proj/wiki/page/Home",
            Canned::json(200, page()),
        );
        let argv = ["wiki", "view", "Home", "--sidebar", "-R", "them/proj"];
        assert_eq!(t::saved_over_stale(&argv, &Arc::new(fake), t::checkout), "");
    }

    /// A page whose committed bytes are not UTF-8 is still printed, with a replacement character
    /// standing in for the bad byte, rather than failing the command or showing the base64.
    #[test]
    fn a_page_that_is_not_utf8_is_shown_lossily() {
        let mut body: serde_json::Value = serde_json::from_str(&page()).unwrap();
        body["content_base64"] =
            forgejo_core::http::base64::encode(b"# Wiki\n\ncaf\xe9 au lait\n").into();
        let fake = t::on(
            t::transport(),
            "GET",
            "/api/v1/repos/them/proj/wiki/page/Home",
            Canned::json(200, body.to_string()),
        );
        let (result, out) = t::run_captured(
            &["wiki", "view", "Home", "-R", "them/proj"],
            Arc::new(fake),
            forgejo_core::context::git::FakeGit::not_a_repo,
        );
        result.unwrap();
        assert_eq!(out, "# Wiki\n\ncaf\u{fffd} au lait\n");
    }

    /// Human (piped), `--json <fields>`, `--jq`, bare `--json`, and the empty lists, per leaf.
    #[test]
    fn every_leaf_in_every_output_mode() {
        let fake =
            t::on(t::transport(), "GET", "/api/v1/repos/them/proj/wiki/pages", t::one_page(PAGES));
        let fake = t::on(fake, "GET", "/api/v1/repos/them/empty/wiki/pages", t::one_page("[]"));
        let fake =
            t::on(fake, "GET", "/api/v1/repos/them/proj/wiki/page/Home", Canned::json(200, page()));
        let fake = t::on(
            fake,
            "GET",
            "/api/v1/repos/them/proj/wiki/revisions/Home",
            Canned::json(200, REVISIONS),
        );
        let fake = t::on(
            fake,
            "GET",
            "/api/v1/repos/them/proj/wiki/revisions/Empty",
            Canned::json(200, r#"{"count":0,"commits":[]}"#),
        );
        let fake =
            t::on(fake, "POST", "/api/v1/repos/them/proj/wiki/new", Canned::json(201, page()));
        let r = ["-R", "them/proj"];
        let line = |args: &[&'static str]| -> Vec<&'static str> {
            args.iter().copied().chain(r.iter().copied()).collect()
        };
        let runs = [
            line(&["wiki", "list"]),
            line(&["wiki", "list", "--json", "title,sub_url"]),
            line(&["wiki", "list", "--jq", ".[].title"]),
            line(&["wiki", "list", "--json"]),
            vec!["wiki", "list", "-R", "them/empty"],
            vec!["wiki", "list", "-R", "them/empty", "--json", "title"],
            line(&["wiki", "view", "Home"]),
            line(&["wiki", "view", "Home", "--json"]),
            line(&["wiki", "view", "Home", "--json", "title"]),
            line(&["wiki", "view", "Home", "--jq", "."]),
            line(&["wiki", "view", "Home", "--meta"]),
            line(&["wiki", "view", "Home", "--meta", "--json", "title,commit_count"]),
            line(&["wiki", "view", "Home", "--meta", "--jq", ".sub_url"]),
            line(&["wiki", "view", "Home", "--meta", "--json"]),
            line(&["wiki", "revisions", "Home"]),
            line(&["wiki", "revisions", "Home", "--json", "sha"]),
            line(&["wiki", "revisions", "Home", "--jq", ".[].message"]),
            line(&["wiki", "revisions", "Home", "--json"]),
            line(&["wiki", "revisions", "Empty"]),
            line(&["wiki", "revisions", "Empty", "--json", "sha"]),
            line(&["wiki", "create", "Home", "-b", "x"]),
            line(&["wiki", "create", "Home", "-b", "x", "--json", "title"]),
            line(&["wiki", "create", "Home", "-b", "x", "--jq", ".html_url"]),
        ];
        let runs: Vec<&[&str]> = runs.iter().map(Vec::as_slice).collect();
        insta::assert_snapshot!(t::output_report(
            &runs,
            &Arc::new(fake),
            forgejo_core::context::git::FakeGit::not_a_repo
        ));
    }
}
