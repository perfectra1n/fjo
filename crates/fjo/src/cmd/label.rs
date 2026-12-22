//! `fjo label` — labels, at repository *and* organization scope.
//!
//! # Why `--org` is on every subcommand
//!
//! Forgejo (like Gitea, unlike GitHub) has organization-level labels: `/orgs/{org}/labels`
//! alongside `/repos/{owner}/{repo}/labels`. They are separate objects with separate ids on
//! separate routes, and an issue can carry either. A `label` group that only knew about
//! repository labels would silently be half a group — `fjo label list` on a repo in an
//! organization would omit the labels most of its issues actually use.
//!
//! There is a known upstream wart worth being explicit about: creating an organization label
//! does **not** associate it with any repository, and it does not appear in a repository's
//! label list. That is Forgejo's behaviour, not a bug here, and it is why `list` renders a
//! `SCOPE` column when both scopes are shown — otherwise "I created it and it vanished" is the
//! only conclusion available.
//!
//! # `clone`
//!
//! `fjo label clone <owner/name>` copies labels from another repository, which is the one
//! thing in this group that no single API call does: it is a list plus one create per label,
//! with existing names skipped so that re-running it is safe.

use clap::{Args as ClapArgs, Subcommand};
use forgejo_core::error::{Error, Result};
use forgejo_core::types::{HexColor, RepoSlug};
use forgejo_model::Label;

use crate::args::{DefaultOwner, RepoArg, YesArg};
use crate::cmd::issue::shared::{self, Cx, LabelPatch};
use crate::cmd::support;
use crate::cmd::support::emit::{Emit, FieldTable, Prepared};
use crate::cmd::support::resolve::{self, LabelScope};
use crate::cmd::support::steps::Steps;
use crate::cmd::support::targets::Plan;
use crate::global::GlobalOpts;

#[derive(Debug, ClapArgs)]
#[command(long_about = LONG_ABOUT)]
pub struct Args {
    #[command(subcommand)]
    pub command: Cmd,
}

const LONG_ABOUT: &str = "\
Manage repository and organization labels.

Use --org to manage organization labels. They are available to the organization's
repositories but are only listed here with --org.

  fjo label list
  fjo label create bug -c e11d21 -d 'Something is broken'
  fjo label edit bug --name defect
  fjo label clone forgejo/forgejo
  fjo label list --org acme";

#[derive(Debug, Subcommand)]
pub enum Cmd {
    /// List labels
    List(ListArgs),
    /// Create a label
    Create(CreateArgs),
    /// Change a label's name, colour or description
    Edit(EditArgs),
    /// Delete a label
    Delete(DeleteArgs),
    /// Copy labels from another repository
    Clone(CloneArgs),
}

/// `--org acme` moves every subcommand to the organization's labels.
#[derive(Debug, ClapArgs, Clone)]
pub struct ScopeArgs {
    /// Work on this organization's labels instead of the repository's
    #[arg(long, value_name = "ORG", value_parser = crate::args::account_name)]
    pub org: Option<String>,
}

#[derive(Debug, ClapArgs)]
pub struct ListArgs {
    #[command(flatten)]
    pub scope: ScopeArgs,

    /// Also show the organization's labels alongside the repository's
    #[arg(long, conflicts_with = "org")]
    pub include_org: bool,
}

#[derive(Debug, ClapArgs)]
pub struct CreateArgs {
    /// Label name
    #[arg(value_name = "NAME")]
    pub name: String,

    #[command(flatten)]
    pub scope: ScopeArgs,

    /// Colour as RRGGBB, with or without a leading '#'
    ///
    /// Short-only: the global `--color` (when to colourise output) already claims the long
    /// name, and clap answers a duplicate long name with a panic rather than an error.
    #[arg(value_parser = crate::args::refusing::<HexColor>, short = 'c', value_name = "HEX")]
    pub color: Option<HexColor>,

    /// What the label means
    #[arg(short = 'd', long, value_name = "TEXT")]
    pub description: Option<String>,

    /// Make the label mutually exclusive within its `scope/` prefix (Forgejo-only)
    #[arg(long)]
    pub exclusive: bool,
}

#[derive(Debug, ClapArgs)]
pub struct EditArgs {
    /// The label to change, by name
    #[arg(value_name = "NAME")]
    pub name: String,

    #[command(flatten)]
    pub scope: ScopeArgs,

    /// New name
    #[arg(long = "name", value_name = "NAME")]
    pub new_name: Option<String>,

    /// New colour, as RRGGBB. Short-only; see `CreateArgs::color`
    #[arg(value_parser = crate::args::refusing::<HexColor>, short = 'c', value_name = "HEX")]
    pub color: Option<HexColor>,

    /// New description
    #[arg(short = 'd', long, value_name = "TEXT")]
    pub description: Option<String>,

    /// Make the label mutually exclusive, or stop it being so
    #[arg(long, value_name = "BOOL")]
    pub exclusive: Option<bool>,

    /// Archive the label, or un-archive it
    #[arg(long, value_name = "BOOL")]
    pub archived: Option<bool>,
}

#[derive(Debug, ClapArgs)]
pub struct DeleteArgs {
    /// The label to delete, by name
    #[arg(value_name = "NAME")]
    pub name: String,

    #[command(flatten)]
    pub scope: ScopeArgs,

    #[command(flatten)]
    pub yes: YesArg,
}

#[derive(Debug, ClapArgs)]
pub struct CloneArgs {
    /// Repository to copy labels from. A bare NAME is a repository of the owner whose labels are
    /// filled: the repository's, or --org's
    #[arg(value_name = "OWNER/NAME")]
    pub source: RepoArg,

    #[command(flatten)]
    pub scope: ScopeArgs,

    /// Overwrite a label of the same name instead of leaving it alone
    #[arg(long)]
    pub overwrite: bool,
}

pub fn run(globals: &GlobalOpts, args: &Args) -> Result<()> {
    let Prepared::Ready(emit) =
        Emit::prepare(globals, FieldTable::Model(forgejo_client::fields::FIELDS_LABEL))?
    else {
        return Ok(());
    };

    support::with_runtime(globals, async |rt| {
        // `--org` genuinely needs no repository, and resolving one anyway would make
        // `fjo label list --org acme` fail outside a checkout for no reason.
        let scope_args = match &args.command {
            Cmd::List(a) => &a.scope,
            Cmd::Create(a) => &a.scope,
            Cmd::Edit(a) => &a.scope,
            Cmd::Delete(a) => &a.scope,
            Cmd::Clone(a) => &a.scope,
        };
        let cx = &mut match &scope_args.org {
            Some(_) => Cx::global(rt, emit),
            None => Cx::in_repo(rt, globals, emit)?,
        };
        let scope = scope_of(cx, scope_args)?;

        match &args.command {
            Cmd::List(a) => list(cx, globals, &scope, a).await,
            Cmd::Create(a) => create(cx, &scope, a).await,
            Cmd::Edit(a) => edit(cx, &scope, a).await,
            Cmd::Delete(a) => delete(cx, &scope, a).await,
            Cmd::Clone(a) => {
                let source = source_of(cx, rt.host(), &scope, a).await?;
                clone_from(cx, &scope, &source, a).await
            }
        }
    })
}

fn scope_of(cx: &Cx, args: &ScopeArgs) -> Result<LabelScope> {
    Ok(match &args.org {
        Some(org) => LabelScope::Org(org.clone()),
        None => LabelScope::Repo(cx.repo()?.clone()),
    })
}

// ---------------------------------------------------------------------------------- list

async fn list(cx: &mut Cx, globals: &GlobalOpts, scope: &LabelScope, a: &ListArgs) -> Result<()> {
    let mut rows: Vec<(String, Label)> = if a.include_org {
        // Two independent scope walks, so they run at the same time rather than one after the
        // other.
        //
        // `join!`, never `try_join!`, and that is the whole point: the owner of a personal
        // repository is a user, and `/orgs/{user}/labels` 404s for one. That is not a failure of
        // `--include-org` — the user asked for organization labels "as well", not "instead" — so
        // the org arm is *allowed* to fail and is traced and dropped. `try_join!` would abandon
        // the repository's labels the moment that tolerated 404 arrived and turn a working
        // command into a hard error.
        let owner = cx.repo()?.owner.clone();
        let org_scope = LabelScope::Org(owner.clone());
        let (repo, org) =
            futures::join!(resolve::labels(&cx.api, scope), resolve::labels(&cx.api, &org_scope));
        // Reassembled repository-first, organization-second, which is the order the serial
        // version produced and the order the SCOPE column is read in.
        let mut rows: Vec<(String, Label)> =
            repo?.into_iter().map(|l| (scope_word(scope), l)).collect();
        match org {
            Ok(org) => rows.extend(org.into_iter().map(|l| ("org".to_owned(), l))),
            Err(e) => cx.trace(&format!("--include-org: {owner} has no organization labels ({e})")),
        }
        rows
    } else {
        resolve::labels(&cx.api, scope).await?.into_iter().map(|l| (scope_word(scope), l)).collect()
    };

    // Counted before the cap is applied: `resolve::labels` walks the whole collection, so the total
    // the banner needs is already here and costs no second request.
    let total = rows.len() as u64;
    let window = support::Window::new(globals);
    window.apply_vec(&mut rows);

    let labels: Vec<&Label> = rows.iter().map(|(_, l)| l).collect();
    if rows.is_empty() && !cx.emit.machine() {
        support::note(&cx.term, &window.empty_note(Some(total), format!("no labels in {scope}")));
    }
    let term = *cx.emit.term();
    cx.emit.one(&labels, |table| {
        if rows.is_empty() {
            return;
        }
        let scoped = a.include_org;
        if scoped {
            table.headers(["SCOPE", "NAME", "COLOR", "DESCRIPTION"]);
        } else {
            table.headers(["NAME", "COLOR", "DESCRIPTION"]);
        }
        for (where_, label) in &rows {
            let mut cells = Vec::new();
            if scoped {
                cells.push(where_.clone());
            }
            cells.push(support::render::label_chip(&term, label));
            cells.push(shown(&label.color));
            cells.push(label.description.clone());
            table.row(cells);
        }
        table.banner(support::banner(
            rows.len(),
            Some(total),
            &format!("label{} in {scope}", support::plural_s(total)),
        ));
    })
}

fn scope_word(scope: &LabelScope) -> String {
    match scope {
        LabelScope::Repo(_) => "repo".to_owned(),
        LabelScope::Org(_) => "org".to_owned(),
    }
}

// -------------------------------------------------------------------------------- create

/// Forgejo's own default when the web UI creates a label with no colour chosen.
///
/// The API rejects an empty colour outright, so a porcelain `create` has to pick something; the
/// alternative is making `-c` mandatory, which no other label tool does.
const DEFAULT_COLOR: &str = "#ededed";

async fn create(cx: &mut Cx, scope: &LabelScope, a: &CreateArgs) -> Result<()> {
    let color = a.color.as_ref().map_or(DEFAULT_COLOR, HexColor::as_api);
    let body = forgejo_model::CreateLabelOption {
        name: a.name.clone(),
        color: color.to_owned(),
        description: a.description.clone(),
        exclusive: Some(a.exclusive),
        is_archived: Some(false),
    };
    let label = match scope {
        LabelScope::Repo(slug) => {
            cx.api.issue().create_label(&slug.owner, &slug.name, &body).await?
        }
        LabelScope::Org(org) => cx.api.org().create_label(org, &body).await?,
    };
    emit(cx, &label, "Created", scope)
}

// ---------------------------------------------------------------------------------- edit

async fn edit(cx: &mut Cx, scope: &LabelScope, a: &EditArgs) -> Result<()> {
    let patch = LabelPatch {
        name: a.new_name.clone(),
        color: a.color.as_ref().map(HexColor::to_string),
        description: a.description.clone(),
        exclusive: a.exclusive,
        is_archived: a.archived,
    };
    if patch.is_empty() {
        return Err(support::usage(
            "nothing to change; pass --name, -c/--color, -d/--description, --exclusive or \
             --archived",
        ));
    }

    // The edit endpoint is by id, and the user typed a name, so the id is looked up. This is
    // also the check that the label exists: a PATCH against a guessed id would hit a *different*
    // label.
    let existing = resolve::label(&cx.api, scope, &a.name).await?;
    let label = shared::patch_label(cx, scope, &existing, &patch).await?;
    emit(cx, &label, "Updated", scope)
}

// -------------------------------------------------------------------------------- delete

async fn delete(cx: &mut Cx, scope: &LabelScope, a: &DeleteArgs) -> Result<()> {
    let plan = Plan::resolve(
        &[a.name.as_str()],
        async |name: &&str| resolve::label(&cx.api, scope, name).await,
        |label| label.id,
    )
    .await?;
    plan.confirm(a.yes, |existing| {
        format!(
            "Delete label {:?} from {scope} (it is removed from every issue using it)",
            existing.name
        )
    })?;
    plan.run(async |existing| {
        match scope {
            LabelScope::Repo(slug) => {
                cx.api.issue().delete_label(&slug.owner, &slug.name, existing.id.get()).await?
            }
            LabelScope::Org(org) => cx.api.org().delete_label(org, existing.id.get()).await?,
        }
        cx.emit.one_text(&existing, |_| format!("Deleted label {:?} from {scope}\n", existing.name))
    })
    .await
}

// --------------------------------------------------------------------------------- clone

/// The repository `clone` copies from: a bare name is one of the owner whose labels are being
/// filled, the repository's or `--org`'s, as `OWNER/NAME` in the help says.
async fn source_of(
    cx: &Cx,
    host: &forgejo_core::config::Instance,
    scope: &LabelScope,
    a: &CloneArgs,
) -> Result<RepoSlug> {
    a.source.complete(host, &cx.api, DefaultOwner::Owner(scope.owner())).await
}

async fn clone_from(
    cx: &mut Cx,
    scope: &LabelScope,
    source: &RepoSlug,
    a: &CloneArgs,
) -> Result<()> {
    let from = resolve::labels(&cx.api, &LabelScope::Repo(source.clone())).await?;
    if from.is_empty() {
        support::note(&cx.term, &format!("{source} has no labels to copy"));
        // Nothing copied: `[]` under machine output, and nothing for a human.
        let none: [&Label; 0] = [];
        return cx.emit.one_text(&none, |_| String::new());
    }
    let existing = resolve::labels(&cx.api, scope).await?;

    let mut steps = Steps::default();
    let stopped = |steps: &Steps, label: &Label, e: Error| {
        let retry = support::command("label clone").operand(&source.to_string());
        let retry = match scope {
            LabelScope::Repo(slug) => retry.with_repo(slug),
            LabelScope::Org(org) => retry.flag_value("--org", org),
        };
        // Neither form writes a label already copied again: it is there, and the same.
        let retry = if a.overwrite { retry.flag("--overwrite") } else { retry };
        steps.failed(format!("copy label {}", label.name), e, [retry.into()])
    };
    let mut created: Vec<Label> = Vec::new();
    let mut skipped: Vec<String> = Vec::new();
    let mut updated: Vec<Label> = Vec::new();
    for label in &from {
        let hit = existing.iter().find(|l| resolve::same_name_ci(&l.name, &label.name));
        match (hit, a.overwrite) {
            // Left alone by default: a label already in use carries meaning that the source
            // repository's colour and description should not silently replace.
            (Some(_), false) => skipped.push(label.name.clone()),
            // Already what the source has, so there is nothing to send.
            (Some(target), true) if copied(label, target) => updated.push(target.clone()),
            (Some(target), true) => {
                let patch = LabelPatch {
                    color: Some(shown(&label.color)),
                    description: Some(label.description.clone()),
                    exclusive: Some(label.exclusive),
                    ..LabelPatch::default()
                };
                updated.push(
                    shared::patch_label(cx, scope, target, &patch)
                        .await
                        .map_err(|e| stopped(&steps, label, e))?,
                );
                steps.done(format!("label {} was updated", label.name));
            }
            (None, _) => {
                let body = forgejo_model::CreateLabelOption {
                    name: label.name.clone(),
                    color: shown(&label.color),
                    description: Some(label.description.clone()),
                    exclusive: Some(label.exclusive),
                    is_archived: Some(label.is_archived),
                };
                let made = match scope {
                    LabelScope::Repo(slug) => {
                        cx.api.issue().create_label(&slug.owner, &slug.name, &body).await
                    }
                    LabelScope::Org(org) => cx.api.org().create_label(org, &body).await,
                };
                created.push(made.map_err(|e| stopped(&steps, label, e))?);
                steps.done(format!("label {} was created", label.name));
            }
        }
    }

    let touched: Vec<&Label> = created.iter().chain(updated.iter()).collect();
    cx.emit.one_text(&touched, |_| clone_summary(source, scope, touched.len(), &skipped))
}

/// Whether `target` already has everything `label clone --overwrite` copies from `label`.
fn copied(label: &Label, target: &Label) -> bool {
    shown(&label.color).eq_ignore_ascii_case(&shown(&target.color))
        && label.description == target.description
        && label.exclusive == target.exclusive
}

/// What `label clone` did, for a human: how many it copied, and what it left alone.
fn clone_summary(
    source: &RepoSlug,
    scope: &LabelScope,
    copied: usize,
    skipped: &[String],
) -> String {
    let mut text = format!(
        "Copied {} label{} from {source} to {scope}\n",
        copied,
        if copied == 1 { "" } else { "s" }
    );
    if !skipped.is_empty() {
        // Three parts, not one pronoun: "they already exist" wants the subject form and
        // "replace them" the object form, so one substitution cannot serve both.
        let (subject, verb, object) =
            if skipped.len() == 1 { ("it", "exists", "it") } else { ("they", "exist", "them") };
        text.push_str(&format!(
            "Left {} alone because {subject} already {verb} (pass --overwrite to replace \
             {object})\n",
            skipped.join(", ")
        ));
    }
    text
}

// ------------------------------------------------------------------------------- helpers

/// A colour the server sent, as `fjo` prints and re-sends it: `e11d21` becomes `#e11d21`.
///
/// Forgejo accepts both on the way in and answers with the bare form, so normalising on the way
/// out keeps `fjo label list` stable whichever way the label was created, and keeps the value
/// paste-able back into `-c`. A value that is not a colour at all is shown as the server sent
/// it rather than dropped.
fn shown(color: &str) -> String {
    color.parse::<HexColor>().map_or_else(|_| color.trim().to_owned(), |c| c.to_string())
}

fn emit(cx: &mut Cx, label: &Label, verb: &str, scope: &LabelScope) -> Result<()> {
    cx.emit.one_text(label, |_| {
        format!("{verb} label {:?} ({}) in {scope}\n", label.name, shown(&label.color))
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::output::Term;
    use crate::output::capture::Buffer;
    use forgejo_core::http::transport::Canned;
    use forgejo_core::http::{Auth, Client, FakeTransport, RetryPolicy};
    use std::sync::Arc;

    macro_rules! method {
        ($name:literal) => {
            $name.parse().expect("a valid HTTP method")
        };
    }

    fn slug() -> RepoSlug {
        RepoSlug::new("perf3ct", "fjo")
    }

    fn cx(fake: Arc<FakeTransport>, buf: &Buffer, globals: &GlobalOpts, term: Term) -> Cx {
        let client = Client::builder("https://git.example.org", Auth::token("t"))
            .transport(fake)
            .retry(RetryPolicy { max: 1, ..RetryPolicy::default() })
            .build()
            .expect("a well-formed base URL");
        let api = forgejo_client::Api::new(client);
        Cx::for_test(api, Some(slug()), term, globals, forgejo_client::fields::FIELDS_LABEL, buf)
    }

    fn text(buf: &Buffer) -> String {
        buf.text()
    }

    const LABELS: &str = r#"[
        {"id": 4, "name": "bug", "color": "e11d21", "description": "Something is broken"},
        {"id": 5, "name": "ci", "color": "1d76db", "description": ""}
    ]"#;

    fn label_routes() -> FakeTransport {
        FakeTransport::new()
            .on(
                method!("GET"),
                "/api/v1/settings/api",
                Canned::json(200, r#"{"max_response_items":50}"#),
            )
            .on_sequence(
                method!("GET"),
                "/api/v1/repos/perf3ct/fjo/labels",
                Vec::from([Canned::json(200, LABELS), Canned::json(200, "[]")]),
            )
    }

    #[tokio::test]
    async fn list_renders_a_table_and_normalises_colours() {
        let fake = Arc::new(label_routes());
        let buf = Buffer::default();
        let globals = GlobalOpts::default();
        let mut cx = cx(fake, &buf, &globals, Term::tty(80));
        let args = ListArgs { scope: ScopeArgs { org: None }, include_org: false };
        list(&mut cx, &globals, &LabelScope::Repo(slug()), &args).await.unwrap();
        insta::assert_snapshot!("list_human", text(&buf));
    }

    /// Bug this prevents — the reported one. Against a real Forgejo with 61 labels the banner
    /// said `Showing 30 labels`, which is the one thing a truncation banner must not do: claim a
    /// count without admitting the 31 it withheld. `resolve::labels` walks the whole collection, so
    /// the total is already in hand before `-L` is applied and costs no second request.
    #[tokio::test]
    async fn a_truncated_list_says_how_many_it_withheld() {
        let fake = Arc::new(label_routes());
        let buf = Buffer::default();
        let globals = GlobalOpts { limit: Some(1), ..GlobalOpts::default() };
        let mut cx = cx(fake, &buf, &globals, Term::tty(80));
        let args = ListArgs { scope: ScopeArgs { org: None }, include_org: false };
        list(&mut cx, &globals, &LabelScope::Repo(slug()), &args).await.unwrap();

        let out = text(&buf);
        assert!(
            out.starts_with("Showing 1 of 2 labels in perf3ct/fjo\n"),
            "the banner must name the total it did not print: {out}"
        );
    }

    /// ...and the complete list still does not invent an "of N", nor pluralise a single label.
    #[tokio::test]
    async fn a_complete_list_states_only_what_it_printed() {
        for (cap, expected) in [
            (2usize, "Showing 2 labels in perf3ct/fjo\n"),
            (30, "Showing 2 labels in perf3ct/fjo\n"),
        ] {
            let fake = Arc::new(label_routes());
            let buf = Buffer::default();
            let globals = GlobalOpts { limit: Some(cap), ..GlobalOpts::default() };
            let mut cx = cx(fake, &buf, &globals, Term::tty(80));
            let args = ListArgs { scope: ScopeArgs { org: None }, include_org: false };
            list(&mut cx, &globals, &LabelScope::Repo(slug()), &args).await.unwrap();
            assert!(text(&buf).starts_with(expected), "-L {cap}: {}", text(&buf));
        }
    }

    /// Bug this prevents: `--include-org` reported as a failure when the repository's owner is a
    /// user. `/orgs/{user}/labels` 404s for one, and `--include-org` means "as well", not
    /// "instead" — so the two walks run concurrently under `join!` and the organization arm is
    /// allowed to fail. `try_join!` would abandon the repository's labels the moment the
    /// tolerated 404 arrived, turning a working command into a hard error.
    #[tokio::test]
    async fn include_org_survives_an_owner_that_is_not_an_organization() {
        let fake = Arc::new(label_routes().on(
            method!("GET"),
            "/api/v1/orgs/perf3ct/labels",
            Canned::json(404, r#"{"message":"user redirect does not exist"}"#),
        ));
        let buf = Buffer::default();
        let globals = GlobalOpts::default();
        let mut cx = cx(fake.clone(), &buf, &globals, Term::tty(80));
        let args = ListArgs { scope: ScopeArgs { org: None }, include_org: true };

        list(&mut cx, &globals, &LabelScope::Repo(slug()), &args).await.unwrap();

        let out = text(&buf);
        assert!(out.starts_with("Showing 2 labels in perf3ct/fjo\n"), "{out}");
        assert!(out.contains("SCOPE"), "both scopes were asked for, so the column is shown: {out}");
        assert!(out.contains("repo"), "the repository's labels must survive the org 404: {out}");
        // Matched on path, not position: the two walks race, and an index would be flaky.
        assert!(
            fake.calls().iter().any(|c| c.path == "/api/v1/orgs/perf3ct/labels"),
            "the org scope was never walked: {:?}",
            fake.calls()
        );
    }

    #[tokio::test]
    async fn list_json_is_the_api_field_names() {
        let fake = Arc::new(label_routes());
        let buf = Buffer::default();
        let globals = GlobalOpts { json: Some("name,color".to_owned()), ..GlobalOpts::default() };
        let mut cx = cx(fake, &buf, &globals, Term::piped());
        let args = ListArgs { scope: ScopeArgs { org: None }, include_org: false };
        list(&mut cx, &globals, &LabelScope::Repo(slug()), &args).await.unwrap();
        insta::assert_snapshot!("list_json", text(&buf));
    }

    /// Bug this prevents: an org-scoped subcommand addressing the repository route. The two
    /// have different ids, so `fjo label edit --org acme bug -c fff` against
    /// `/repos/...` either 404s or edits an unrelated repository label with the same id.
    #[tokio::test]
    async fn org_scope_uses_the_org_route() {
        let fake = Arc::new(
            FakeTransport::new()
                .on(
                    method!("GET"),
                    "/api/v1/settings/api",
                    Canned::json(200, r#"{"max_response_items":50}"#),
                )
                .on_sequence(
                    method!("GET"),
                    "/api/v1/orgs/acme/labels",
                    Vec::from([Canned::json(200, LABELS), Canned::json(200, "[]")]),
                )
                .on(
                    method!("PATCH"),
                    "/api/v1/orgs/acme/labels/4",
                    Canned::json(200, r#"{"id":4,"name":"defect","color":"e11d21"}"#),
                ),
        );
        let buf = Buffer::default();
        let globals = GlobalOpts::default();
        let mut cx = cx(fake.clone(), &buf, &globals, Term::piped());
        let args = EditArgs {
            name: "bug".to_owned(),
            scope: ScopeArgs { org: Some("acme".to_owned()) },
            new_name: Some("defect".to_owned()),
            color: None,
            description: None,
            exclusive: None,
            archived: None,
        };
        edit(&mut cx, &LabelScope::Org("acme".to_owned()), &args).await.unwrap();

        let patch = fake.calls_to(&method!("PATCH"), "/api/v1/orgs/acme/labels/4");
        assert_eq!(patch.len(), 1);
        // Only the name, and that it is still not archived: a full `EditLabelOption` would also send `color:""`, which Forgejo
        // rejects, and `exclusive:false`, which would un-exclusive the label.
        assert_eq!(patch[0].body_str(), r#"{"name":"defect","is_archived":false}"#);
        assert!(
            fake.calls().iter().all(|c| !c.path.contains("/repos/")),
            "an --org command must not touch the repository route: {:?}",
            fake.calls()
        );
    }

    /// Bug this prevents: an archived label taken out of the archive by an edit of its colour, or by
    /// `clone --overwrite`: Forgejo reads a patch that does not say as one that says no.
    #[test]
    fn an_archived_label_stays_archived_through_an_edit() {
        use crate::cmd::support::testing;
        let old = r#"[{"id":4,"name":"old","color":"aaaaaa","is_archived":true}]"#;
        let live = r#"[{"id":7,"name":"old","color":"ff0000","is_archived":false}]"#;
        for (argv, archived) in [
            (&["label", "edit", "old", "-c", "f00"][..], true),
            (&["label", "edit", "old", "--archived", "false"], false),
            (&["label", "clone", "them/src", "--overwrite"], true),
        ] {
            let path = "/api/v1/repos/o/r/labels";
            let mut fake = testing::on(testing::transport(), "GET", path, testing::one_page(old));
            fake =
                testing::on(fake, "GET", "/api/v1/repos/them/src/labels", testing::one_page(live));
            let one = format!("{path}/4");
            fake = testing::on(fake, "PATCH", &one, Canned::json(200, r#"{"id":4,"name":"old"}"#));
            let fake = Arc::new(fake);
            testing::run_argv(argv, fake.clone(), testing::checkout).expect("the edit");
            let sent = testing::calls(&fake, "PATCH", &one)[0].body_str();
            assert!(sent.contains(&format!("\"is_archived\":{archived}")), "{argv:?}: {sent}");
        }
    }

    /// Bug this prevents: `fjo label clone templates` inside `acme/web` copying from the
    /// signed-in user's `templates`, where the help's `OWNER/NAME` and every other bare name in
    /// the group mean the target's owner. A bare name is a repository of the owner whose labels
    /// are being filled: the repository's, or `--org`'s. It costs no request.
    #[tokio::test]
    async fn a_bare_source_is_a_repository_of_the_targets_owner() {
        let fake = Arc::new(FakeTransport::new());
        let buf = Buffer::default();
        let globals = GlobalOpts::default();
        let cx = cx(fake.clone(), &buf, &globals, Term::piped());
        let host = forgejo_core::config::Instance::alone("git.example.org").unwrap();
        let args = |source: &str| CloneArgs {
            source: source.parse().unwrap(),
            scope: ScopeArgs { org: None },
            overwrite: false,
        };
        let acme_web = LabelScope::Repo(RepoSlug::new("acme", "web"));
        let got = source_of(&cx, &host, &acme_web, &args("templates")).await.unwrap();
        assert_eq!(got, RepoSlug::new("acme", "templates"));
        let org = LabelScope::Org("guild".into());
        let got = source_of(&cx, &host, &org, &args("templates")).await.unwrap();
        assert_eq!(got, RepoSlug::new("guild", "templates"));
        let got = source_of(&cx, &host, &acme_web, &args("forgejo/forgejo")).await.unwrap();
        assert_eq!(got, RepoSlug::new("forgejo", "forgejo"));
        assert!(fake.calls().is_empty(), "{:?}", fake.calls());
    }

    /// Bug this prevents: `clone` overwriting labels that already exist in the target. A
    /// colour and description that somebody chose deliberately would be replaced by whichever
    /// repository they happened to copy from.
    #[tokio::test]
    async fn clone_skips_existing_labels_unless_told_otherwise() {
        let fake = Arc::new(
            FakeTransport::new()
                .on(
                    method!("GET"),
                    "/api/v1/settings/api",
                    Canned::json(200, r#"{"max_response_items":50}"#),
                )
                .on_sequence(
                    method!("GET"),
                    "/api/v1/repos/forgejo/forgejo/labels",
                    Vec::from([Canned::json(200, LABELS), Canned::json(200, "[]")]),
                )
                .on_sequence(
                    method!("GET"),
                    "/api/v1/repos/perf3ct/fjo/labels",
                    Vec::from([
                        Canned::json(200, r#"[{"id":9,"name":"bug","color":"000000"}]"#),
                        Canned::json(200, "[]"),
                    ]),
                )
                .on(
                    method!("POST"),
                    "/api/v1/repos/perf3ct/fjo/labels",
                    Canned::json(201, r#"{"id":10,"name":"ci","color":"1d76db"}"#),
                ),
        );
        let buf = Buffer::default();
        let globals = GlobalOpts::default();
        let mut cx = cx(fake.clone(), &buf, &globals, Term::piped());
        let args = CloneArgs {
            source: "forgejo/forgejo".parse().unwrap(),
            scope: ScopeArgs { org: None },
            overwrite: false,
        };
        let source = RepoSlug::new("forgejo", "forgejo");
        clone_from(&mut cx, &LabelScope::Repo(slug()), &source, &args).await.unwrap();

        let posts = fake.calls_to(&method!("POST"), "/api/v1/repos/perf3ct/fjo/labels");
        assert_eq!(posts.len(), 1, "only the label that did not already exist");
        assert!(posts[0].body_str().contains(r#""name":"ci""#), "{}", posts[0].body_str());
        assert!(
            fake.calls().iter().all(|c| c.method.as_str() != "PATCH"),
            "nothing is overwritten without --overwrite"
        );
        insta::assert_snapshot!("clone_human", text(&buf));
    }

    #[test]
    fn server_colours_are_shown_with_a_hash_and_in_lowercase() {
        assert_eq!(shown("E11D21"), "#e11d21");
        assert_eq!(shown("#e11d21"), "#e11d21");
        assert_eq!(shown("fff"), "#ffffff");
        assert_eq!(shown(""), "");
    }

    /// A named colour is the mistake people actually make: it is refused while parsing the
    /// command line, exit 2, with a message naming the format rather than the server's
    /// "color is not valid".
    #[test]
    fn a_colour_flag_that_is_not_hex_is_a_usage_error_naming_the_format() {
        use clap::Parser;
        for argv in [
            ["fjo", "label", "create", "bug", "-c", "red"],
            ["fjo", "label", "edit", "bug", "-c", "red"],
        ] {
            let Err(e) = crate::cli::Cli::try_parse_from(argv) else {
                panic!("red is not hex");
            };
            assert_eq!(e.exit_code(), 2);
            assert!(e.to_string().contains("RRGGBB"), "{e}");
        }
        assert!(
            crate::cli::Cli::try_parse_from(["fjo", "label", "create", "bug", "-c", "#FFF"])
                .is_ok()
        );
    }

    #[tokio::test]
    async fn edit_with_no_flags_is_a_usage_error_before_any_request() {
        let fake = Arc::new(FakeTransport::new());
        let buf = Buffer::default();
        let globals = GlobalOpts::default();
        let mut cx = cx(fake.clone(), &buf, &globals, Term::piped());
        let args = EditArgs {
            name: "bug".to_owned(),
            scope: ScopeArgs { org: None },
            new_name: None,
            color: None,
            description: None,
            exclusive: None,
            archived: None,
        };
        assert_eq!(
            edit(&mut cx, &LabelScope::Repo(slug()), &args).await.unwrap_err().exit_code(),
            2
        );
        assert_eq!(fake.call_count(), 0);
    }

    #[tokio::test]
    async fn a_missing_label_names_the_ones_that_exist() {
        let fake = Arc::new(label_routes());
        let buf = Buffer::default();
        let globals = GlobalOpts::default();
        let cx = cx(fake, &buf, &globals, Term::piped());
        let e = resolve::label(&cx.api, &LabelScope::Repo(slug()), "nope").await.unwrap_err();
        assert!(e.to_string().contains("bug, ci"), "{e}");
    }
}

#[cfg(test)]
mod output_contract {
    use std::sync::Arc;

    use forgejo_core::http::transport::Canned;

    use crate::cmd::support::testing as t;

    const LABELS: &str = r##"[
      {"id":4,"name":"bug","color":"e11d21","description":"Something is broken","exclusive":false},
      {"id":5,"name":"docs","color":"#0075ca","description":"","exclusive":false}
    ]"##;
    const ORG_LABELS: &str = r#"[{"id":9,"name":"triage","color":"fbca04","description":"Needs a look","exclusive":false}]"#;
    const BUG: &str = r#"{"id":4,"name":"bug","color":"e11d21","description":"Something is broken","exclusive":false}"#;

    /// Human (piped), `--json <fields>`, `--jq`, bare `--json`, and the empty list, per leaf.
    #[test]
    fn every_leaf_in_every_output_mode() {
        let fake = t::on(
            t::transport(),
            "GET",
            "/api/v1/settings/api",
            Canned::json(200, r#"{"max_response_items":50}"#),
        );
        let fake = t::on(fake, "GET", "/api/v1/repos/o/r/labels", t::one_page(LABELS));
        let fake = t::on(fake, "GET", "/api/v1/repos/o/empty/labels", t::one_page("[]"));
        let fake = t::on(fake, "GET", "/api/v1/orgs/o/labels", t::one_page(ORG_LABELS));
        let fake = t::on(fake, "GET", "/api/v1/orgs/acme/labels", t::one_page(ORG_LABELS));
        let fake = t::on(fake, "POST", "/api/v1/repos/o/r/labels", Canned::json(201, BUG));
        let fake = t::on(fake, "POST", "/api/v1/orgs/acme/labels", Canned::json(201, BUG));
        let fake = t::on(fake, "PATCH", "/api/v1/repos/o/r/labels/4", Canned::json(200, BUG));
        let fake = t::on(fake, "PATCH", "/api/v1/repos/o/r/labels/5", Canned::json(200, BUG));
        let fake = t::on(fake, "DELETE", "/api/v1/repos/o/r/labels/4", t::empty());
        let fake = t::on(
            fake,
            "GET",
            "/api/v1/repos/other/src/labels",
            t::one_page(
                r#"[{"id":1,"name":"bug","color":"ff0000","description":"x","exclusive":false},
                    {"id":2,"name":"feature","color":"00ff00","description":"y","exclusive":false},
                    {"id":3,"name":"docs","color":"0000ff","description":"z","exclusive":false}]"#,
            ),
        );
        let fake = t::on(fake, "GET", "/api/v1/repos/other/none/labels", t::one_page("[]"));

        let runs: [&[&str]; 30] = [
            &["label", "list"],
            &["label", "list", "--json", "name,color"],
            &["label", "list", "--jq", ".[].name"],
            &["label", "list", "--json"],
            &["label", "list", "-R", "o/empty"],
            &["label", "list", "-R", "o/empty", "--json", "name"],
            &["label", "list", "--include-org"],
            &["label", "list", "--include-org", "--json", "name"],
            &["label", "list", "--org", "acme"],
            &["label", "list", "--org", "acme", "--jq", ".[].name"],
            &["label", "create", "bug", "-c", "e11d21"],
            &["label", "create", "bug", "--json", "id,name"],
            &["label", "create", "bug", "--jq", ".color"],
            &["label", "create", "bug", "--org", "acme"],
            &["label", "edit", "bug", "-d", "Something is broken"],
            &["label", "edit", "bug", "-d", "Something is broken", "--json", "description"],
            &["label", "edit", "bug", "-d", "Something is broken", "--jq", ".id"],
            &["label", "delete", "bug", "--yes"],
            &["label", "delete", "bug", "--yes", "--json", "name"],
            &["label", "delete", "bug", "--yes", "--jq", ".id"],
            &["label", "delete", "bug", "--json"],
            &["label", "clone", "other/src"],
            &["label", "clone", "other/src", "--json", "name"],
            &["label", "clone", "other/src", "--jq", ".[].name"],
            &["label", "clone", "other/src", "--json"],
            &["label", "clone", "other/none"],
            &["label", "clone", "other/none", "--json", "name"],
            &["label", "clone", "other/src", "--overwrite"],
            &["label", "clone", "other/src", "--overwrite", "--json", "name"],
            &["label", "list", "-L", "1"],
        ];
        insta::assert_snapshot!(t::output_report(&runs, &Arc::new(fake), t::checkout));
    }
}
