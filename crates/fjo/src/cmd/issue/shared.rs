//! Porcelain plumbing shared by the `issue`, `label`, `milestone` and `release` groups.
//!
//! What is left here is the part that is **about issues, labels, milestones and releases**: the
//! sparse patch bodies, the newtyped API wrappers, and the name-to-id resolvers. The general
//! plumbing this file used to carry — the stderr note, `usage`, the editor split, the limit
//! chain — moved to [`crate::cmd::support`] once `cmd/mod.rs` could be edited again, and `@me` is
//! [`crate::args::UserArg`]. There is one `@me` resolver, which is what stops `-a @me` from coming
//! to mean two things.
//!
//! Three decisions here are worth reading before using any of it.
//!
//! # 1. Sparse patch bodies, not the generated `Edit*Option` models
//!
//! The Forgejo Swagger document does not record which properties are Go pointers, so the
//! generated `Edit*Option` structs have plain `String`/`bool`/`Vec` fields with no
//! `skip_serializing_if`. Every one of them therefore serialises **every** field, and Forgejo
//! reads a present-but-empty field as an instruction:
//!
//! | sent | Forgejo does |
//! | --- | --- |
//! | `"body": ""` | clears the issue body |
//! | `"state": ""` | `"" != "closed"`, so it **reopens a closed issue** |
//! | `"milestone": 0` | unsets the milestone |
//! | `"assignees": []` | unassigns everybody |
//! | `"draft": false` | **publishes a draft release** |
//!
//! So `fjo issue close 42` written the obvious way would close the issue and wipe its body,
//! and `fjo release edit v1 -n notes` would publish a draft. The bodies in this module are
//! `Option`-per-field and skip `None`, so an unmentioned field is genuinely absent from the
//! JSON.
//!
//! **The emitter has since been fixed** — a generated `Edit*Option` now skips the fields nobody
//! set, which `the_generated_edit_option_sends_nothing_it_was_not_given` below pins. These
//! structs stay because they are also how this module says "clear this field" as distinct from
//! "leave it alone", which the generated models still cannot express.
//!
//! # 2. Field discovery runs before the runtime exists
//!
//! [`Emit::prepare`] is called at the top of a synchronous `run`, before `block_on`, so bare
//! `--json` needs no host, no token, and no network. That is a contract; see `docs/output.md`.
//!
//! Human output goes to stdout (or `--output`) through [`Cx::emit`], notes and progress to
//! stderr, so a command never reaches for `println!` and a test can capture what it wrote
//! without a subprocess.
//!
//! # 3. `IssueIndex` never becomes an `i64` outside this module
//!
//! The generated client takes `index: i64` and `id: i64` — it cannot tell them apart. The
//! wrappers at the bottom of this file take the newtypes, so every call site in layers above
//! is type-checked, and `.get()` appears in exactly one place per operation.

use forgejo_client::Api;
use forgejo_core::config::HostKey;
use forgejo_core::error::{Error, ErrorKind, NotFound, Resource, Result};
use forgejo_core::http::Request;
use forgejo_core::types::ids::{
    AttachmentId, CommentId, IssueIndex, LabelId, MilestoneId, ReleaseId,
};
use forgejo_core::types::{RepoSlug, Timestamp};
use forgejo_model::{Comment, Issue, Label, Milestone, Release};
use futures::TryStreamExt;
use serde::Serialize;

use crate::args::OpenClosed;
use crate::cmd::support;
use crate::cmd::support::emit::Emit;
#[cfg(test)]
use crate::cmd::support::emit::Sink;
use crate::cmd::support::resolve::LabelScope;
use crate::global::GlobalOpts;
use crate::output::Term;
use crate::runtime::Runtime;

/// Everything a porcelain command in these four groups needs.
pub struct Cx {
    pub api: Api,
    pub term: Term,
    /// The command's output channel, bound to [`Cx::term`].
    pub emit: Emit,
    /// The instance's web root, for `-w/--web`.
    pub web: support::WebUrl,
    /// The instance, as `hosts.toml` names it.
    pub host: HostKey,
    repo: Option<RepoSlug>,
    /// The editor, resolved — `git config core.editor` and all — only when one is opened, and
    /// the browser for `-w/--web`.
    pub interact: support::Interact,
    debug: bool,
}

impl Cx {
    /// For a command that needs a repository. Resolution happens here, once.
    pub fn in_repo(rt: &Runtime, globals: &GlobalOpts, emit: Emit) -> Result<Self> {
        let slug = rt.repo(globals)?.slug.clone();
        Ok(Self { repo: Some(slug), ..Self::global(rt, emit) })
    }

    /// For a command that works without one — `fjo label list --org acme`.
    pub fn global(rt: &Runtime, emit: Emit) -> Self {
        Self {
            api: support::api(rt),
            term: *rt.term(),
            emit: emit.bind(rt.term()),
            web: support::WebUrl::root(rt),
            host: rt.host().key().clone(),
            repo: None,
            interact: support::Interact::of(rt),
            debug: rt.is_debug(),
        }
    }

    /// A context wired to a fake transport, for unit tests, answering the output flags in
    /// `globals` against `table` and writing what the command prints into `buf`.
    #[cfg(test)]
    pub fn for_test(
        api: Api,
        slug: Option<RepoSlug>,
        term: Term,
        globals: &GlobalOpts,
        table: &'static [forgejo_client::meta_types::FieldSpec],
        buf: &crate::output::capture::Buffer,
    ) -> Self {
        let Ok(crate::cmd::support::emit::Prepared::Ready(emit)) =
            Emit::prepare(globals, crate::cmd::support::emit::FieldTable::Model(table))
        else {
            panic!("a test's output flags resolve, and are not a bare --json")
        };
        forgejo_core::error::render::act_as(globals.identity());
        Self {
            web: support::WebUrl::from_server("https://git.example.org"),
            host: HostKey::parse("git.example.org").expect("a host"),
            api,
            term,
            emit: emit.bind(&term).to(Sink::Buffer(buf.clone())),
            repo: slug,
            interact: support::Interact::for_test("true"),
            debug: false,
        }
    }

    pub fn repo(&self) -> Result<&RepoSlug> {
        self.repo.as_ref().ok_or_else(|| {
            support::usage(
                "this command needs a repository; pass -R owner/name or run inside a clone",
            )
        })
    }

    pub fn owner(&self) -> Result<&str> {
        Ok(self.repo()?.owner.as_str())
    }

    pub fn name(&self) -> Result<&str> {
        Ok(self.repo()?.name.as_str())
    }

    /// `fjo <words>` on this instance and repository, as this caller: a retry or a next step to
    /// print. The caller adds data in parts, so a value is quoted.
    pub fn command(&self, words: &str) -> forgejo_core::error::render::Command {
        let cmd = support::command(words);
        match &self.repo {
            Some(repo) => cmd.with_repo(repo),
            None => cmd,
        }
    }

    /// Where the steps after a write are taken.
    pub fn at(&self) -> Result<super::meta::At<'_>> {
        Ok(super::meta::At { api: &self.api, slug: self.repo()?, term: &self.term })
    }

    pub fn trace(&self, message: &str) {
        if self.debug {
            support::warn(&format!("debug: {message}"));
        }
    }
}

// ------------------------------------------------------------------ sparse patch bodies

/// A partial `PATCH /repos/{o}/{r}/issues/{index}` body. See the module docs for why this is
/// not `forgejo_model::EditIssueOption`.
#[derive(Debug, Default, Clone, PartialEq, Serialize)]
pub struct IssuePatch {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub title: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub body: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub state: Option<OpenClosed>,
    /// Forgejo replaces the whole set, so a caller that means "add one" must read first.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub assignees: Option<Vec<String>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub milestone: Option<i64>,
    #[serde(flatten)]
    pub due: Option<super::meta::Due>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub r#ref: Option<String>,
}

impl IssuePatch {
    pub fn is_empty(&self) -> bool {
        *self == Self::default()
    }
}

/// A partial `PATCH /repos/{o}/{r}/milestones/{id}` body.
#[derive(Debug, Default, Clone, PartialEq, Serialize)]
pub struct MilestonePatch {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub title: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub state: Option<OpenClosed>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub due_on: Option<Timestamp>,
}

impl MilestonePatch {
    pub fn is_empty(&self) -> bool {
        *self == Self::default()
    }
}

/// A partial `PATCH` body for a repository or organization label.
#[derive(Debug, Default, Clone, PartialEq, Serialize)]
pub struct LabelPatch {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub color: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub exclusive: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub is_archived: Option<bool>,
}

impl LabelPatch {
    pub fn is_empty(&self) -> bool {
        *self == Self::default()
    }
}

/// A partial `PATCH /repos/{o}/{r}/releases/{id}` body.
#[derive(Debug, Default, Clone, PartialEq, Serialize)]
pub struct ReleasePatch {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub tag_name: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub target_commitish: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub body: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub draft: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub prerelease: Option<bool>,
}

impl ReleasePatch {
    pub fn is_empty(&self) -> bool {
        *self == Self::default()
    }
}

// ------------------------------------------------------------------ newtyped API wrappers
//
// The generated client takes `index: i64` and `id: i64`. Everything above these functions
// speaks in newtypes, so `IssueIndex` and `CommentId` cannot be swapped by accident. `.get()`
// appears once per operation, here, where the surrounding line names the route it builds.

pub async fn get_issue(cx: &Cx, index: IssueIndex) -> Result<Issue> {
    // GET /repos/{owner}/{repo}/issues/{index} — the number users type as `#42`.
    cx.api.issue().get_issue(cx.owner()?, cx.name()?, index.get()).await
}

pub async fn patch_issue(cx: &Cx, index: IssueIndex, patch: &IssuePatch) -> Result<Issue> {
    let path = format!(
        "/repos/{}/{}/issues/{}",
        forgejo_core::http::encode::seg(cx.owner()?)?,
        forgejo_core::http::encode::seg(cx.name()?)?,
        index
    );
    cx.api.client().json(Request::patch(path).json_body(patch)?).await
}

/// `POST /repos/{owner}/{repo}/issues/{index}/labels` with label **ids**.
///
/// The generated `IssueLabelsOption` carries names only, and a name lets the server choose
/// between a repository label and an organization label of that name; an id is the label meant.
pub async fn add_labels(cx: &Cx, index: IssueIndex, ids: &[LabelId]) -> Result<Vec<Label>> {
    let path = format!(
        "/repos/{}/{}/issues/{}/labels",
        forgejo_core::http::encode::seg(cx.owner()?)?,
        forgejo_core::http::encode::seg(cx.name()?)?,
        index
    );
    let ids: Vec<i64> = ids.iter().map(|id| id.get()).collect();
    let body = serde_json::json!({ "labels": ids });
    cx.api.client().json(Request::post(path).json_body(&body)?).await
}

/// Take `label` off the issue or pull request that carries `attached`.
///
/// Forgejo's `DELETE …/labels/{identifier}` reads the identifier as a repository label's name,
/// then an organization label's name, and only then as a repository label's id. So the name is
/// what is sent: the id of `bug` may be the name of another label. The id is for a repository's
/// label whose name another attached one shares, which the name does not tell apart, and only
/// while no attached label is named that number.
///
/// The name of a label may also be another one's that is not attached, which only the issue shows
/// afterwards: see [`detach_label_by_id`]. `.` and `..` can be no part of a path, so a label
/// called that goes there directly.
pub async fn detach_label(
    cx: &Cx,
    index: IssueIndex,
    label: &Label,
    attached: &[Label],
) -> Result<()> {
    if forgejo_core::http::encode::seg(&label.name).is_err()
        && detach_label_by_id(cx, index, label).await?
    {
        return Ok(());
    }
    let id = label.id.to_string();
    let shared = attached
        .iter()
        .any(|l| l.id != label.id && forgejo_core::types::same_name_ci(&l.name, &label.name));
    let by_id = shared
        && !is_an_organizations(label)
        && !attached.iter().any(|l| forgejo_core::types::same_name_ci(&l.name, &id));
    let identifier = if by_id { id } else { label.name.clone() };
    let body = forgejo_model::DeleteLabelsOption::default();
    cx.api.issue().remove_label(cx.owner()?, cx.name()?, index.get(), &identifier, &body).await
}

/// Take `label` off by its id, or answer `false`, having sent nothing, when Forgejo would not read
/// it as one: it looks an organization's label up by name alone, and takes a number for the name
/// of any label called that before it takes it for an id.
pub async fn detach_label_by_id(cx: &Cx, index: IssueIndex, label: &Label) -> Result<bool> {
    let id = label.id.to_string();
    if is_an_organizations(label)
        || !support::resolve::no_label_is_named(&cx.api, cx.repo()?, &id).await?
    {
        return Ok(false);
    }
    let body = forgejo_model::DeleteLabelsOption::default();
    cx.api.issue().remove_label(cx.owner()?, cx.name()?, index.get(), &id, &body).await?;
    Ok(true)
}

/// Whether a label is an organization's rather than the repository's, by the route it is at.
fn is_an_organizations(label: &Label) -> bool {
    label.url.contains("/api/v1/orgs/")
}

/// A label [`detach_label`] was asked to take off and the issue still carries: Forgejo took the
/// identifier for another label, and answers a removal of one that is not attached with success.
pub fn still_attached(cx: &Cx, index: IssueIndex, label: &Label) -> Error {
    support::usage(format!(
        "label {:?} is still attached to #{index}: another label of {} has that name or number, \
         and Forgejo resolves a removal to it. Rename one of the two, or remove the label in a \
         browser",
        label.name,
        cx.repo().map_or_else(|_| "this repository".to_owned(), ToString::to_string),
    ))
}

pub async fn patch_milestone(
    cx: &Cx,
    id: MilestoneId,
    patch: &MilestonePatch,
) -> Result<Milestone> {
    let path = format!(
        "/repos/{}/{}/milestones/{}",
        forgejo_core::http::encode::seg(cx.owner()?)?,
        forgejo_core::http::encode::seg(cx.name()?)?,
        id
    );
    cx.api.client().json(Request::patch(path).json_body(patch)?).await
}

pub async fn patch_release(cx: &Cx, id: ReleaseId, patch: &ReleasePatch) -> Result<Release> {
    let path = format!(
        "/repos/{}/{}/releases/{}",
        forgejo_core::http::encode::seg(cx.owner()?)?,
        forgejo_core::http::encode::seg(cx.name()?)?,
        id
    );
    cx.api.client().json(Request::patch(path).json_body(patch)?).await
}

/// `PATCH /repos/{o}/{r}/labels/{id}` or `PATCH /orgs/{org}/labels/{id}`, of `label`.
///
/// `is_archived` is always sent, as it is when `patch` leaves it alone: Forgejo reads a patch
/// without it as one that takes the label out of the archive, whatever else it changes.
pub async fn patch_label(
    cx: &Cx,
    scope: &LabelScope,
    label: &Label,
    patch: &LabelPatch,
) -> Result<Label> {
    let id = label.id;
    let patch = &LabelPatch {
        is_archived: Some(patch.is_archived.unwrap_or(label.is_archived)),
        ..patch.clone()
    };
    let path = match scope {
        LabelScope::Org(org) => {
            format!("/orgs/{}/labels/{}", forgejo_core::http::encode::seg(org)?, id)
        }
        LabelScope::Repo(slug) => format!(
            "/repos/{}/{}/labels/{}",
            forgejo_core::http::encode::seg(&slug.owner)?,
            forgejo_core::http::encode::seg(&slug.name)?,
            id
        ),
    };
    cx.api.client().json(Request::patch(path).json_body(patch)?).await
}

/// The release of exactly `tag`, with a message that says which tag when there is none.
///
/// Forgejo looks a tag up by its lower case and answers with whichever release that finds first
/// (`GetRelease` in `models/repo/release.go`), though a repository can have both `v1` and `V1`.
/// So an answer for another tag is not one, and neither is a 404, which it also gives when what it
/// finds first is a tag without a release: the release is then looked for in the list, and one that
/// is not there is refused, naming what Forgejo found instead.
pub async fn release_by_tag(cx: &Cx, tag: &str) -> Result<Release> {
    let (owner, name) = (cx.owner()?, cx.name()?);
    let found = match cx.api.repo().get_release_by_tag(owner, name, tag).await {
        Ok(found) if found.tag_name == tag => return Ok(found),
        Err(e) if e.not_found() != Some(NotFound::Object) => {
            return Err(e.retarget_not_found(Resource::Release, tag, cx.repo().ok()));
        }
        other => other,
    };
    let query = forgejo_client::query::RepoListReleasesQuery::default();
    let mut all = std::pin::pin!(cx.api.repo().list_releases(owner, name, &query));
    while let Some(release) = all.try_next().await? {
        if release.tag_name == tag {
            return Ok(release);
        }
    }
    let found = found.map_err(|e| e.retarget_not_found(Resource::Release, tag, cx.repo().ok()))?;
    let none = Error::new(ErrorKind::ResourceNotFound {
        kind: Resource::Release,
        id: forgejo_core::http::redact::name(tag).into_owned(),
        slug: cx.repo().ok().cloned(),
        org: None,
        server_message: None,
    });
    Err(none.with_hint(format!(
        "there is a release {}, whose tag differs in case; name it as it is written to use it",
        found.tag_name
    )))
}

/// A release by tag, or the latest one, saying which.
pub async fn release_for(cx: &Cx, tag: Option<&str>) -> Result<Release> {
    if let Some(tag) = tag {
        return release_by_tag(cx, tag).await;
    }
    let latest = cx.api.repo().get_latest_release(cx.owner()?, cx.name()?).await.map_err(|e| {
        if !e.answered_not_found() {
            return e;
        }
        let list = cx.command("release list");
        e.retarget_not_found(Resource::Release, "latest", cx.repo().ok()).with_hint(format!(
            "no release is published, drafts and prereleases aside; `{list}` shows what there is, \
             and a tag names one"
        ))
    })?;
    // Not only on a terminal: a script that left the tag out has to be able to tell.
    let tag = crate::output::escape::shown_text(&cx.term, &latest.tag_name);
    support::warn(&format!("using the latest release, {tag}"));
    Ok(latest)
}

pub fn attachment_id(asset: &forgejo_model::Attachment) -> AttachmentId {
    asset.id
}

pub fn comment_id(comment: &Comment) -> CommentId {
    comment.id
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Bug this prevents: `issue view --web | cat` (and release's) starting a browser and
    /// blocking until it exits, instead of printing the URL like every other `--web`.
    #[test]
    fn web_in_a_pipe_prints_the_url_instead_of_starting_a_browser() {
        let api = crate::cmd::support::testing::api(std::sync::Arc::new(
            crate::cmd::support::testing::transport(),
        ));
        let globals = GlobalOpts::default();
        let buf = crate::output::capture::Buffer::default();
        let cx = Cx::for_test(
            api,
            None,
            Term::piped(),
            &globals,
            forgejo_client::fields::FIELDS_ISSUE,
            &buf,
        );
        cx.interact
            .open(&support::WebUrl::from_server("https://git.example.org/o/r/issues/1"))
            .expect("printed, not opened");
    }

    /// Bug this prevents: a sparse patch that serialises its unset fields. `{"state":""}` on
    /// `PATCH /issues/{index}` **reopens a closed issue**, and `{"body":""}` erases the body.
    #[test]
    fn a_patch_body_contains_only_the_fields_that_were_set() {
        let patch = IssuePatch { title: Some("new".to_owned()), ..IssuePatch::default() };
        assert_eq!(serde_json::to_string(&patch).unwrap(), r#"{"title":"new"}"#);

        let close = IssuePatch { state: Some(OpenClosed::Closed), ..IssuePatch::default() };
        assert_eq!(serde_json::to_string(&close).unwrap(), r#"{"state":"closed"}"#);

        // The same property for the other three resources, because the failure mode differs:
        // a release's `draft: false` publishes it.
        assert_eq!(
            serde_json::to_string(&ReleasePatch {
                body: Some("notes".to_owned()),
                ..ReleasePatch::default()
            })
            .unwrap(),
            r#"{"body":"notes"}"#
        );
        assert_eq!(
            serde_json::to_string(&LabelPatch {
                color: Some("e11d21".to_owned()),
                ..LabelPatch::default()
            })
            .unwrap(),
            r#"{"color":"e11d21"}"#
        );
        assert_eq!(
            serde_json::to_string(&MilestonePatch {
                state: Some(OpenClosed::Closed),
                ..MilestonePatch::default()
            })
            .unwrap(),
            r#"{"state":"closed"}"#
        );
    }

    /// The hazard this module was written around, now fixed in the emitter: an unset
    /// request-body field is omitted rather than sent as its zero value, so a default
    /// `EditIssueOption` is an empty JSON object and not an instruction to clear the body,
    /// unset the milestone, unassign everybody and reopen the issue.
    ///
    /// Kept as a regression test. The patch structs above stay for now because they are also
    /// how this module distinguishes "clear this field" from "leave it alone".
    #[test]
    fn the_generated_edit_option_sends_nothing_it_was_not_given() {
        let sent = serde_json::to_string(&forgejo_model::EditIssueOption::default()).unwrap();
        assert_eq!(sent, "{}", "an unset request-body field must not reach the wire");

        let one = serde_json::to_string(&forgejo_model::EditIssueOption {
            state: Some("closed".to_owned()),
            ..Default::default()
        })
        .unwrap();
        assert_eq!(one, r#"{"state":"closed"}"#);
    }
}
