//! `fjo issue attachment` and `fjo pr attachment`, and `--attachment` on the commands that write
//! an issue or a comment.
//!
//! A pull request is an issue to the attachment routes, and a comment has files of its own:
//! [`Host`] is the one place that tells the two apart. The bytes, and the files on disk, are
//! [`transfer`]'s.
//!
//! An attachment is called by its file name. Forgejo accepts several of one name, which `--id`
//! tells apart. `upload` makes none: a name that is taken is refused, or with `--clobber` replaced.

use std::fmt;
use std::path::{Path, PathBuf};

use clap::{Args as ClapArgs, Subcommand};
use forgejo_client::Api;
use forgejo_client::fields;
use forgejo_client::query::{
    IssueCreateIssueAttachmentQuery, IssueCreateIssueCommentAttachmentQuery,
};
use forgejo_core::dry_run::withheld;
use forgejo_core::error::render::Command;
use forgejo_core::error::{Error, ErrorKind, NotFound, Result};
use forgejo_core::types::ids::{AttachmentId, CommentId};
use forgejo_model::{Attachment, EditAttachmentOptions};

use super::comment::{self, On};
use super::meta::Rest;
use crate::args::{YesArg, bytes};
use crate::cmd::support::render::{self, Blank};
use crate::cmd::support::resolve::{self, Matching, Noun};
use crate::cmd::support::steps::Steps;
use crate::cmd::support::targets::Plan;
use crate::cmd::support::transfer::{self, Holder, Save, Sink};
use crate::cmd::support::{self, Emit, FieldTable, Window};
use crate::global::GlobalOpts;

/// The five commands, over whatever argument `T` names the issue or the pull request.
#[derive(Debug, Subcommand)]
pub enum AttachmentCmd<T: ClapArgs> {
    /// List the files attached to it
    List(ListArgs<T>),
    /// Attach files to it
    Upload(UploadArgs<T>),
    /// Download the files attached to it: all of them, or the ones named
    Download(DownloadArgs<T>),
    /// Rename a file attached to it
    Edit(EditArgs<T>),
    /// Delete files attached to it
    Delete(DeleteArgs<T>),
}

/// `--comment`, which each of them takes.
#[derive(Debug, Default, ClapArgs)]
pub struct HostArg {
    /// The files of this comment on it instead: a comment id, as `view --comments` prints it
    #[arg(long, value_name = "COMMENT-ID", value_parser = crate::args::refusing::<CommentId>)]
    pub comment: Option<CommentId>,
}

#[derive(Debug, ClapArgs)]
pub struct ListArgs<T: ClapArgs> {
    #[command(flatten)]
    pub target: T,

    #[command(flatten)]
    pub host: HostArg,
}

#[derive(Debug, ClapArgs)]
pub struct UploadArgs<T: ClapArgs> {
    #[command(flatten)]
    pub target: T,

    /// Files to attach. All are checked before any is sent
    #[arg(value_name = "FILE", required = true, num_args = 1..)]
    pub files: Vec<PathBuf>,

    /// Attach the file under this name instead of its own. Only with a single file
    #[arg(long, value_name = "NAME", value_parser = transfer::file_name)]
    pub name: Option<String>,

    /// Replace what is attached under the same name. A text that shows it by its link goes on
    /// linking to the old one, which is then gone
    #[arg(long)]
    pub clobber: bool,

    #[command(flatten)]
    pub host: HostArg,
}

#[derive(Debug, ClapArgs)]
pub struct DownloadArgs<T: ClapArgs> {
    #[command(flatten)]
    pub target: T,

    /// Attachments to download, by name, or by a pattern when none is called that: `*` and `?`
    /// stand for any characters and for one
    #[arg(value_name = "NAME")]
    pub names: Vec<String>,

    /// The same as NAME, as `release download` takes it. Repeatable
    #[arg(short = 'p', long, value_name = "GLOB")]
    pub pattern: Vec<String>,

    /// The attachment with this id, when several have one name; `list` prints it
    #[arg(
        long,
        value_name = "ID",
        value_parser = crate::args::refusing::<AttachmentId>,
        conflicts_with_all = ["names", "pattern"]
    )]
    pub id: Option<AttachmentId>,

    #[command(flatten)]
    pub save: Save,

    #[command(flatten)]
    pub host: HostArg,
}

#[derive(Debug, ClapArgs)]
pub struct EditArgs<T: ClapArgs> {
    #[command(flatten)]
    pub target: T,

    /// The attachment, by name
    #[arg(value_name = "NAME", required_unless_present = "id")]
    pub current: Option<String>,

    /// The attachment by its id, when several have one name; `list` prints it
    #[arg(
        long,
        value_name = "ID",
        value_parser = crate::args::refusing::<AttachmentId>,
        conflicts_with = "current"
    )]
    pub id: Option<AttachmentId>,

    /// Its new name
    #[arg(long = "name", value_name = "NEW-NAME", value_parser = transfer::file_name)]
    pub new_name: String,

    #[command(flatten)]
    pub host: HostArg,
}

#[derive(Debug, ClapArgs)]
pub struct DeleteArgs<T: ClapArgs> {
    #[command(flatten)]
    pub target: T,

    /// Attachments to delete, by name. All are found before any is deleted
    #[arg(value_name = "NAME", required_unless_present = "id")]
    pub names: Vec<String>,

    /// An attachment to delete by its id, when several have one name; `list` prints it. Repeatable
    #[arg(long, value_name = "ID", value_parser = crate::args::refusing::<AttachmentId>)]
    pub id: Vec<AttachmentId>,

    #[command(flatten)]
    pub yes: YesArg,

    #[command(flatten)]
    pub host: HostArg,
}

impl<T: ClapArgs> AttachmentCmd<T> {
    /// What names the issue or the pull request.
    pub fn target(&self) -> &T {
        match self {
            Self::List(a) => &a.target,
            Self::Upload(a) => &a.target,
            Self::Download(a) => &a.target,
            Self::Edit(a) => &a.target,
            Self::Delete(a) => &a.target,
        }
    }

    pub fn fields(&self) -> FieldTable {
        match self {
            Self::Download(_) => FieldTable::REPORTS,
            _ => FieldTable::Model(fields::FIELDS_ATTACHMENT),
        }
    }

    fn comment(&self) -> Option<CommentId> {
        match self {
            Self::List(a) => a.host.comment,
            Self::Upload(a) => a.host.comment,
            Self::Download(a) => a.host.comment,
            Self::Edit(a) => a.host.comment,
            Self::Delete(a) => a.host.comment,
        }
    }
}

/// Run `cmd` on the issue or pull request `on`.
pub async fn run<T: ClapArgs>(
    on: On<'_>,
    cmd: &AttachmentCmd<T>,
    globals: &GlobalOpts,
    emit: &mut Emit,
) -> Result<()> {
    let files = match cmd {
        AttachmentCmd::Upload(a) => Files::named(&a.files, a.name.as_deref())?,
        _ => Files::default(),
    };
    files.refuse_unwanted(on.at.api).await?;
    if let Some(id) = cmd.comment() {
        comment::by_id(on, id).await?;
    }
    let host = Host { on, comment: cmd.comment() };
    let there = host.list().await?;
    match cmd {
        AttachmentCmd::List(_) => list(host, there, globals, emit),
        AttachmentCmd::Upload(a) => upload(host, &there, &files, a.clobber, emit).await,
        AttachmentCmd::Download(a) => download(host, &there, a, globals, emit).await,
        AttachmentCmd::Edit(a) => edit(host, &there, a, emit).await,
        AttachmentCmd::Delete(a) => delete(host, &there, a, emit).await,
    }
}

// --------------------------------------------------------------------------- what has files

const ATTACHMENT: Noun =
    Noun { one: "attachment", many: "attachments", called: "called", keys: "names", field: "name" };

/// What attachments are on: an issue or a pull request, or a comment of one.
#[derive(Clone, Copy)]
pub struct Host<'a> {
    pub on: On<'a>,
    pub comment: Option<CommentId>,
}

/// A 404 from an attachment route, with what it may mean besides the issue not being there.
fn maybe_off(e: Error) -> Error {
    if e.answered_not_found() {
        e.with_hint("an instance that has attachments turned off answers the same")
    } else {
        e
    }
}

impl Host<'_> {
    /// `#12`, or `comment 55 on #12`.
    fn label(&self) -> String {
        match self.comment {
            None => format!("#{}", self.on.index),
            Some(id) => format!("comment {id} on #{}", self.on.index),
        }
    }

    /// `fjo {group} attachment {verb} {n}`, for the same files.
    fn command(&self, verb: &str) -> Command {
        let cmd = self.on.command(&format!("attachment {verb}"));
        match self.comment {
            None => cmd,
            Some(id) => cmd.flag_value("--comment", &id.to_string()),
        }
    }

    async fn list(&self) -> Result<Vec<Attachment>> {
        let On { at, index, .. } = self.on;
        let (owner, repo, api) = (&at.slug.owner, &at.slug.name, at.api.issue());
        let all = match self.comment {
            None => api.list_issue_attachments(owner, repo, index.get()).await,
            Some(id) => api.list_issue_comment_attachments(owner, repo, id.get()).await,
        };
        all.map_err(maybe_off)
    }

    async fn upload(&self, file: &File<'_>) -> Result<Attachment> {
        let On { at, index, .. } = self.on;
        let (owner, repo, api) = (&at.slug.owner, &at.slug.name, at.api.issue());
        let name = file.name.as_str();
        transfer::upload(at.term, file.path, name, async |part, progress| match self.comment {
            None => {
                let query = IssueCreateIssueAttachmentQuery::default().with_name(name);
                api.create_issue_attachment(owner, repo, index.get(), part, &query, progress).await
            }
            Some(id) => {
                let query = IssueCreateIssueCommentAttachmentQuery::default().with_name(name);
                api.create_issue_comment_attachment(owner, repo, id.get(), part, &query, progress)
                    .await
            }
        })
        .await
        .map_err(|e| {
            // Not for releases, which have a setting of their own that allows everything.
            if matches!(e.kind(), ErrorKind::Validation { .. }) {
                e.with_hint(
                    "Forgejo takes files for issues by their extension, from the list in the \
                     instance's `[attachment] ALLOWED_TYPES`; .zip, .gz and .txt are in it by \
                     default",
                )
            } else {
                maybe_off(e)
            }
        })
    }

    async fn rename(&self, id: AttachmentId, name: &str) -> Result<Attachment> {
        let On { at, index, .. } = self.on;
        let (owner, repo, api) = (&at.slug.owner, &at.slug.name, at.api.issue());
        let body = EditAttachmentOptions { name: Some(name.to_owned()), ..Default::default() };
        match self.comment {
            None => api.edit_issue_attachment(owner, repo, index.get(), id.get(), &body).await,
            Some(of) => {
                api.edit_issue_comment_attachment(owner, repo, of.get(), id.get(), &body).await
            }
        }
    }

    async fn delete(&self, id: AttachmentId) -> Result<()> {
        let On { at, index, .. } = self.on;
        let (owner, repo, api) = (&at.slug.owner, &at.slug.name, at.api.issue());
        match self.comment {
            None => api.delete_issue_attachment(owner, repo, index.get(), id.get()).await,
            Some(of) => api.delete_issue_comment_attachment(owner, repo, of.get(), id.get()).await,
        }
    }

    /// The one attachment called exactly `name`, for a command that changes or deletes it: typed
    /// again, `delete a.txt` would otherwise take `A.txt`.
    fn named<'a>(&self, there: &'a [Attachment], name: &str) -> Result<&'a Attachment> {
        resolve::pick(there, name, |a| a.name.as_str(), Matching::Exact).map_err(|miss| {
            let id_of = |a: &Attachment| a.id.to_string();
            miss.refusal(ATTACHMENT, name, &self.label(), id_of, |id| self.apart(id))
        })
    }

    /// The commands that take one of several files of one name, by its id.
    fn apart(&self, id: &str) -> String {
        let by_id = |verb: &str| self.command(verb).flag_value("--id", id);
        format!(
            "Name one by its id, as in: `{}`, `{}` or `{}`",
            by_id("download"),
            by_id("edit").flag_value("--name", "NEW NAME"),
            by_id("delete")
        )
    }

    fn with_id<'a>(&self, there: &'a [Attachment], id: AttachmentId) -> Result<&'a Attachment> {
        there.iter().find(|a| a.id == id).ok_or_else(|| {
            let list = self.command("list");
            support::usage(format!(
                "{} has no attachment with id {id}; `{list}` lists what it has",
                self.label()
            ))
        })
    }
}

// ---------------------------------------------------------------------------------- upload

/// `--attachment` on `issue create`, `issue comment` and `pr comment`.
#[derive(Debug, Default, ClapArgs)]
pub struct AttachArg {
    /// Attach this file. Repeatable
    #[arg(id = "attachment", long = "attachment", value_name = "FILE")]
    pub files: Vec<PathBuf>,
}

impl AttachArg {
    /// The paths, for a draft that may be sent from another directory.
    pub fn from_the_root(&self) -> Vec<PathBuf> {
        let absolute = |path: &PathBuf| std::path::absolute(path).unwrap_or_else(|_| path.clone());
        self.files.iter().map(absolute).collect()
    }
}

/// Files that can be read, each with the name it is attached under and no two with one.
#[derive(Default)]
pub struct Files<'a>(Vec<File<'a>>);

struct File<'a> {
    path: &'a Path,
    name: String,
    /// Whether [`File::name`] is another than the file's own.
    renamed: bool,
}

impl File<'_> {
    /// The command that attaches it.
    fn command(&self, host: Host<'_>, clobber: bool) -> Command {
        let cmd = host.command("upload").operand(&self.path.to_string_lossy());
        let cmd = if self.renamed { cmd.flag_value("--name", &self.name) } else { cmd };
        if clobber { cmd.flag("--clobber") } else { cmd }
    }
}

impl<'a> Files<'a> {
    /// Everything about `paths` that can be refused before anything is written.
    pub fn named(paths: &'a [PathBuf], rename: Option<&str>) -> Result<Self> {
        if rename.is_some() && paths.len() > 1 {
            return Err(support::usage(
                "--name renames one attachment, so it cannot be used with several files",
            ));
        }
        let mut files: Vec<File<'a>> = Vec::new();
        for path in paths {
            transfer::check_readable(path)?;
            let own = path.file_name().map(|n| n.to_string_lossy().into_owned());
            let name = rename.map(str::to_owned).or(own).ok_or_else(|| {
                support::usage(format!("{} has no name to attach it under", path.display()))
            })?;
            if let Some(other) = files.iter().find(|f| f.name == name) {
                return Err(support::usage(format!(
                    "{} and {} would both be attached as {name:?}; rename one of them",
                    other.path.display(),
                    path.display()
                )));
            }
            files.push(File { path, name, renamed: rename.is_some() });
        }
        Ok(Self(files))
    }

    pub fn is_empty(&self) -> bool {
        self.0.is_empty()
    }

    /// Refuse files that the instance would refuse, before anything is written for them. When it
    /// does not say what it takes, the upload finds out.
    ///
    /// The size and the number of files it names are limits of its web pages only.
    pub async fn refuse_unwanted(&self, api: &Api) -> Result<()> {
        if self.is_empty() {
            return Ok(());
        }
        let Ok(takes) = api.settings().get_general_attachment_settings().await else {
            return Ok(());
        };
        if !takes.enabled {
            return Err(support::usage(
                "this instance has attachments turned off (`[attachment] ENABLED` in its \
                 configuration), so nothing was sent",
            ));
        }
        let taken = extensions(&takes.allowed_types);
        let refused = |file: &&File<'_>| {
            let ext = file.name.rsplit_once('.').map(|(_, ext)| format!(".{}", ext.to_lowercase()));
            taken.as_ref().is_some_and(|t| ext.is_none_or(|ext| !t.contains(&ext)))
        };
        let Some(file) = self.0.iter().find(refused) else { return Ok(()) };
        Err(support::usage(format!(
            "this instance does not take {:?} for an issue or a pull request, so nothing was sent; \
             it takes files that end in {} (`[attachment] ALLOWED_TYPES`)",
            file.name,
            taken.unwrap_or_default().join(", ")
        )))
    }

    /// Refuse a name that is taken on `host`, where `there` is what it has.
    pub fn refuse_taken(&self, host: Host<'_>, there: &[Attachment]) -> Result<()> {
        let taken = |file: &&File<'_>| there.iter().any(|a| a.name == file.name);
        let Some(file) = self.0.iter().find(taken) else { return Ok(()) };
        let replace = file.command(host, true);
        Err(support::usage(format!(
            "{} already has an attachment called {:?}; `{replace}` replaces it",
            host.label(),
            file.name
        )))
    }

    /// Attach each to `host` as steps of `rest`, in the place of those of `old` that have its
    /// name. Once something was done, a file that is refused does not keep the next from being
    /// tried: a smaller one may fit where a larger did not.
    ///
    /// The old one is deleted when the new one is there, so a refused upload loses nothing.
    /// Forgejo keeps both until then, and the command that finishes names the old one by its id.
    pub async fn attach(
        &self,
        host: Host<'_>,
        old: Option<&[Attachment]>,
        rest: &mut Rest,
    ) -> Result<Vec<Attachment>> {
        let again = |file: &File<'_>| file.command(host, old.is_some()).into();
        let mut attached = Vec::new();
        for (i, file) in self.0.iter().enumerate() {
            match host.upload(file).await {
                Ok(new) => {
                    rest.done(format!("{} was attached to {}", new.name, host.label()));
                    attached.push(new);
                }
                Err(e) => {
                    let (shown, stop) = (withheld(&e), e.stops_a_batch());
                    let step = format!("attach {}", file.path.display());
                    rest.failed_apart(&step, e, Some(again(file)))?;
                    if stop {
                        rest.left(self.0[i + 1..].iter().map(again));
                        break;
                    }
                    if !shown {
                        continue;
                    }
                }
            }
            for one in old.into_iter().flatten().filter(|a| a.name == file.name) {
                let step = format!("the old {} (id {}) was deleted", one.name, one.id);
                match host.delete(one.id).await {
                    Err(e) if e.not_found() != Some(NotFound::Object) => {
                        let id = one.id.to_string();
                        let delete = host.command("delete").flag_value("--id", &id).flag("--yes");
                        let step = format!("delete the old {} (id {id})", one.name);
                        rest.failed_apart(&step, e, Some(delete.into()))?;
                    }
                    Ok(()) | Err(_) => rest.done(step),
                }
            }
        }
        Ok(attached)
    }
}

/// The extensions of an instance's `ALLOWED_TYPES` when a file's name decides whether it is taken.
/// `None` when everything is, or when the list has a media type, which the content decides.
fn extensions(allowed: &str) -> Option<Vec<String>> {
    let all = allowed.split([',', '|']).map(|t| t.trim().to_lowercase());
    let all: Vec<String> = all.filter(|t| !t.is_empty()).collect();
    (!all.is_empty() && all.iter().all(|t| t.starts_with('.'))).then_some(all)
}

async fn upload(
    host: Host<'_>,
    there: &[Attachment],
    files: &Files<'_>,
    clobber: bool,
    emit: &mut Emit,
) -> Result<()> {
    if !clobber {
        files.refuse_taken(host, there)?;
    }
    let mut rest = Rest::after(Steps::default(), host.command("upload"));
    let attached = files.attach(host, clobber.then_some(there), &mut rest).await?;
    let ended = rest.finish();
    // Those that are there are printed whatever failed beside them.
    if !attached.is_empty() {
        emit.one_text(&attached, |_| {
            let line = |a: &Attachment| format!("Attached {} ({})\n", a.name, bytes::human(a.size));
            attached.iter().map(line).collect()
        })?;
    }
    ended
}

// ------------------------------------------------------------------------------ the others

fn list(
    host: Host<'_>,
    there: Vec<Attachment>,
    globals: &GlobalOpts,
    emit: &mut Emit,
) -> Result<()> {
    let fetched = Window::whole(globals).of_whole(there);
    let noun = format!("attachments on {}", host.label());
    emit.list(&fetched.items, fetched.counted(&noun), |table| {
        table.headers(["NAME", "SIZE", "ID", "ATTACHED"]);
        for a in &fetched.items {
            table.row([
                a.name.clone(),
                bytes::human(a.size),
                a.id.to_string(),
                render::ago(a.created_at.as_ref(), Blank::EmDash),
            ]);
        }
    })
}

async fn download<T: ClapArgs>(
    host: Host<'_>,
    there: &[Attachment],
    a: &DownloadArgs<T>,
    globals: &GlobalOpts,
    emit: &mut Emit,
) -> Result<()> {
    let term = host.on.at.term;
    let label = host.label();
    let wanted = match a.id {
        Some(id) => Vec::from([host.with_id(there, id)?]),
        None => {
            let names: Vec<String> = a.names.iter().chain(&a.pattern).cloned().collect();
            if there.is_empty() && names.is_empty() {
                support::note(term, &format!("{label} has no attachments"));
                return Ok(());
            }
            let apart = |id: &str| host.apart(id);
            let holder = Holder { noun: ATTACHMENT, name: &label, apart: &apart };
            transfer::select(&holder, there, &names)?
        }
    };
    if a.save.output.is_some() && wanted.len() > 1 {
        return Err(support::usage(format!(
            "-O writes one file, and {} attachments matched; use -D/--dir, or name one",
            wanted.len()
        )));
    }
    // Every destination is checked before the first is written.
    let mut todo = Vec::with_capacity(wanted.len());
    for asset in wanted {
        let dest = a.save.destination(&asset.name)?;
        if a.save.proceed(term, &dest)? {
            todo.push((asset, dest));
        }
    }
    let (force, debug) = (globals.force, globals.debug);
    let mut sink = Sink { emit, term, save: &a.save, force, debug };
    for (asset, dest) in todo {
        sink.fetch(host.on.at.api, asset, &dest).await?;
    }
    Ok(())
}

async fn edit<T: ClapArgs>(
    host: Host<'_>,
    there: &[Attachment],
    a: &EditArgs<T>,
    emit: &mut Emit,
) -> Result<()> {
    let old = match (&a.current, a.id) {
        (Some(name), _) => host.named(there, name)?,
        (None, Some(id)) => host.with_id(there, id)?,
        (None, None) => return Err(support::usage("name the attachment, or its --id")),
    };
    if old.name == a.new_name {
        return Err(support::usage(format!("the attachment is already called {:?}", old.name)));
    }
    if there.iter().any(|other| other.name == a.new_name) {
        return Err(support::usage(format!(
            "{} already has an attachment called {:?}; Forgejo would keep both under that name",
            host.label(),
            a.new_name
        )));
    }
    let renamed = host.rename(old.id, &a.new_name).await?;
    emit.one_text(&renamed, |_| {
        format!("Renamed {:?} to {:?} on {}\n", old.name, renamed.name, host.label())
    })
}

/// How an attachment to delete was named.
enum By<'a> {
    Name(&'a str),
    Id(AttachmentId),
}

impl fmt::Display for By<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Name(name) => f.write_str(name),
            Self::Id(id) => write!(f, "--id {id}"),
        }
    }
}

async fn delete<T: ClapArgs>(
    host: Host<'_>,
    there: &[Attachment],
    a: &DeleteArgs<T>,
    emit: &mut Emit,
) -> Result<()> {
    let names = a.names.iter().map(|n| By::Name(n));
    let which: Vec<By<'_>> = names.chain(a.id.iter().map(|id| By::Id(*id))).collect();
    let find = async |by: &By<'_>| match by {
        By::Name(name) => host.named(there, name).cloned(),
        By::Id(id) => host.with_id(there, *id).cloned(),
    };
    let plan = Plan::resolve(&which, find, |a| a.id).await?;
    let label = host.label();
    plan.confirm(a.yes, |a| format!("delete attachment {:?} from {label}", a.name))?;
    plan.run(async |a| {
        host.delete(a.id).await?;
        emit.one_text(&a, |_| format!("Deleted attachment {:?} from {label}\n", a.name))
    })
    .await
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use forgejo_core::http::FakeTransport;
    use forgejo_core::http::transport::Canned;

    use super::*;
    use crate::cmd::support::testing as t;

    const ISSUE: &str = "/api/v1/repos/o/r/issues/4/assets";
    const COMMENTS: &str = "/api/v1/repos/o/r/issues/comments";
    const NO: &str = r#"{"message":"This file extension or type is not allowed to be uploaded."}"#;

    fn asset(id: i64, name: &str) -> String {
        let url = format!("https://forge.test/attachments/u{id}");
        format!(
            r#"{{"id":{id},"name":"{name}","size":3,"uuid":"u{id}","type":"attachment","browser_download_url":"{url}"}}"#
        )
    }

    /// Issue and pull request 4 has a.txt (3) and two called dup.txt (5 and 6). Its comment 55
    /// has c.txt (7); comment 99 is on issue 9, and 70 is a review.
    fn forge() -> FakeTransport {
        beside(t::transport())
    }

    /// The same, but for the routes `fake` has already.
    fn beside(fake: FakeTransport) -> FakeTransport {
        let there =
            format!("[{},{},{}]", asset(3, "a.txt"), asset(5, "dup.txt"), asset(6, "dup.txt"));
        let comment = |id: i64, on: &str| {
            Canned::json(200, format!(r#"{{"id":{id},"body":"x","{on}","user":{{"id":1}}}}"#))
        };
        let on_4 = r#"issue_url":"https://forge.test/o/r/issues/4"#;
        let on_9 = r#"pull_request_url":"https://forge.test/o/r/pulls/9"#;
        let pull = r#"{"number":4,"title":"T","state":"open"}"#;
        let new = |c: &forgejo_core::http::transport::RecordedCall| {
            Canned::json(201, asset(10, c.query_param("name").unwrap_or("unnamed")))
        };
        let fake = t::on(fake, "GET", ISSUE, Canned::json(200, there));
        let fake = t::on(fake, "GET", "/api/v1/repos/o/r/pulls/4", Canned::json(200, pull));
        let fake = t::on(fake, "GET", &format!("{COMMENTS}/55"), comment(55, on_4));
        let fake = t::on(fake, "GET", &format!("{COMMENTS}/99"), comment(99, on_9));
        let fake = t::on(fake, "GET", &format!("{COMMENTS}/70"), t::empty());
        let on_comment = Canned::json(200, format!("[{}]", asset(7, "c.txt")));
        let fake = t::on(fake, "GET", &format!("{COMMENTS}/55/assets"), on_comment);
        let fake = t::on_fn(fake, "POST", ISSUE, new);
        let fake = t::on_fn(fake, "POST", &format!("{COMMENTS}/55/assets"), new);
        [3, 5, 6].into_iter().fold(fake, |fake, id| {
            let at = format!("{ISSUE}/{id}");
            let fake = t::on(fake, "DELETE", &at, t::empty());
            t::on(fake, "PATCH", &at, Canned::json(201, asset(id, "new.txt")))
        })
    }

    /// `fjo <argv> -R o/r`: how it ended, what it printed, and its writes, an upload with the name
    /// it gives.
    fn run(argv: &[&str], fake: FakeTransport) -> (Result<()>, String, Vec<String>) {
        let fake = Arc::new(fake);
        let argv: Vec<&str> = argv.iter().copied().chain(["-R", "o/r"]).collect();
        let (ran, out) = t::run_captured(&argv, fake.clone(), t::checkout);
        let writes = fake.calls().into_iter().filter(|c| c.method != "GET").map(|c| {
            let name = c.query_param("name").map(|n| format!(" {n}")).unwrap_or_default();
            format!("{} {}{name}", c.method, c.path.trim_start_matches("/api/v1/repos/o/r/issues/"))
        });
        (ran, out, writes.collect())
    }

    /// The same, refused with exit code 2 before anything is written: what it says.
    #[track_caller]
    fn refused(argv: &[&str]) -> String {
        let (ran, out, writes) = run(argv, forge());
        let e = ran.expect_err("refused");
        assert_eq!(e.exit_code(), 2, "{argv:?}: {e:?}");
        assert_eq!((out.as_str(), writes.len()), ("", 0), "{argv:?}: {writes:?}");
        let said = format!("{e} {}", e.ctx.hint.as_deref().unwrap_or_default());
        t::assert_pasteable(&said);
        said
    }

    /// Files of 3 bytes in a directory of their own.
    fn files<const N: usize>(names: [&str; N]) -> (tempfile::TempDir, [String; N]) {
        let dir = tempfile::tempdir().expect("a directory");
        let paths = names.map(|name| {
            let path = dir.path().join(name);
            std::fs::write(&path, "abc").expect("a file");
            path.display().to_string()
        });
        (dir, paths)
    }

    #[test]
    fn an_upload_goes_to_the_issue_or_to_its_comment() {
        let (_dir, [path]) = files(["local.txt"]);
        for (argv, sent) in [
            (&["issue", "attachment", "upload", "4", &path][..], "POST 4/assets local.txt"),
            (&["pr", "attachment", "upload", "4", &path, "--name", "n.txt"], "POST 4/assets n.txt"),
            (
                &["issue", "attachment", "upload", "4", &path, "--comment", "55"],
                "POST comments/55/assets local.txt",
            ),
        ] {
            let (ran, out, writes) = run(argv, forge());
            ran.unwrap_or_else(|e| panic!("{argv:?}: {e:?}"));
            assert_eq!(writes, [sent]);
            assert_eq!(out, format!("Attached {} (3 B)\n", sent.rsplit(' ').next().unwrap()));
        }
    }

    /// Bug this prevents: the first of several files attached, and the second found to be refused.
    #[test]
    fn everything_is_checked_before_the_first_upload() {
        let (dir, [new, taken]) = files(["new.txt", "a.txt"]);
        let (_other, [twin]) = files(["new.txt"]);
        let gone = dir.path().join("gone").display().to_string();
        for (args, says) in [
            (&[&new[..], &taken][..], "already has an attachment called \"a.txt\""),
            (&[&new, &twin], "would both be attached as \"new.txt\""),
            (&[&new, &gone], "cannot attach"),
            (&[&new, &taken, "--name", "x"], "--name renames one attachment"),
            (&[&new, "--comment", "99"], "comment 99 is not on #4 but on #9"),
            (&[&new, "--comment", "70"], "not a comment"),
        ] {
            let argv: Vec<&str> =
                ["issue", "attachment", "upload", "4"].iter().chain(args).copied().collect();
            let said = refused(&argv);
            assert!(said.contains(says), "{argv:?}: {said}");
        }
        assert!(refused(&["issue", "attachment", "upload", "4", &taken]).contains("--clobber"));
    }

    /// Bug this prevents: an old file deleted for a new one that is then refused, and a second one
    /// of the name left where there were two.
    #[test]
    fn clobber_deletes_the_old_when_the_new_is_there() {
        let (_dir, [a, dup]) = files(["a.txt", "dup.txt"]);
        let upload =
            |fake| run(&["issue", "attachment", "upload", "4", &a, &dup, "--clobber"], fake);
        let (ran, _, writes) = upload(forge());
        ran.expect("both are replaced");
        let new = ["POST 4/assets a.txt", "DELETE 4/assets/3", "POST 4/assets dup.txt"];
        assert_eq!(writes[..3], new);
        assert_eq!(writes[3..], ["DELETE 4/assets/5", "DELETE 4/assets/6"]);

        let (ran, _, writes) =
            upload(beside(t::on(t::transport(), "POST", ISSUE, Canned::json(422, NO))));
        let e = ran.expect_err("refused");
        assert!(matches!(e.kind(), ErrorKind::Validation { .. }), "{e:?}");
        assert!(e.ctx.hint.is_some_and(|hint| hint.contains("ALLOWED_TYPES")));
        assert_eq!(writes, ["POST 4/assets a.txt"], "and nothing is deleted");

        // One that somebody else deleted meanwhile is as gone as it should be.
        let gone = Canned::json(404, r#"{"message":"no such attachment in repo","errors":[]}"#);
        let fake = t::on(t::transport(), "DELETE", &format!("{ISSUE}/3"), gone);
        let fake = t::on(fake, "GET", "/api/v1/repos/o/r", Canned::json(200, r#"{"id":1}"#));
        crate::runtime::testing::probe_404();
        upload(beside(fake)).0.expect("replaced");
    }

    /// Bug this prevents: "replaced" said of a file whose old one is still there beside it.
    #[test]
    fn an_old_file_that_could_not_be_deleted_is_named() {
        let (_dir, [a]) = files(["a.txt"]);
        let no = Canned::json(403, r#"{"message":"no"}"#);
        let fake = beside(t::on(t::transport(), "DELETE", &format!("{ISSUE}/3"), no));
        let (ran, ..) = run(&["issue", "attachment", "upload", "4", &a, "--clobber"], fake);
        let e = ran.expect_err("the old one is left");
        let ErrorKind::PartlyDone { retry, .. } = e.kind() else { panic!("{e:?}") };
        let retry: Vec<String> = retry.iter().map(ToString::to_string).collect();
        let want = "fjo issue attachment delete 4 --host forge.test -R o/r --id 3 --yes";
        assert_eq!(retry, [want]);
    }

    #[test]
    fn one_file_does_not_take_two_attachments() {
        let dir = tempfile::tempdir().expect("a directory");
        let to = dir.path().join("x").display().to_string();
        let there = Canned::json(200, format!("[{},{}]", asset(1, "a"), asset(2, "b")));
        let fake = beside(t::on(t::transport(), "GET", ISSUE, there));
        let e = run(&["issue", "attachment", "download", "4", "-O", &to], fake).0.unwrap_err();
        assert_eq!(e.exit_code(), 2, "{e:?}");
        assert!(e.to_string().contains("2 attachments matched"), "{e}");
    }

    /// Bug this prevents: a refused file ending the command, with those after it neither sent nor
    /// named, and a retry that sends again what is there.
    #[test]
    fn a_refused_file_leaves_the_others_and_is_named_in_the_retry() {
        let (_dir, [one, two, three]) = files(["one", "two", "three"]);
        let reply = |c: &forgejo_core::http::transport::RecordedCall| match c.query_param("name") {
            Some("two") => Canned::json(422, NO),
            name => Canned::json(201, asset(11, name.unwrap_or_default())),
        };
        let (ran, _, writes) = run(
            &["issue", "attachment", "upload", "4", &one, &two, &three],
            beside(t::on_fn(t::transport(), "POST", ISSUE, reply)),
        );
        assert_eq!(writes.len(), 3);
        let e = ran.expect_err("one is left");
        let ErrorKind::PartlyDone { what, done, retry, .. } = e.kind() else { panic!("{e:?}") };
        assert_eq!((what.as_str(), done.len()), ("one was attached to #4", 1));
        let retry: Vec<String> = retry.iter().map(ToString::to_string).collect();
        let want = format!("fjo issue attachment upload 4 {two} --host forge.test -R o/r");
        assert_eq!(retry, [want]);

        // Nothing gets through any more, so the last is not tried, and is named all the same.
        let reply = |c: &forgejo_core::http::transport::RecordedCall| match c.query_param("name") {
            Some("two") => Canned::json(503, r#"{"message":"down"}"#),
            name => Canned::json(201, asset(11, name.unwrap_or_default())),
        };
        let (ran, _, writes) = run(
            &["issue", "attachment", "upload", "4", &one, &two, &three],
            beside(t::on_fn(t::transport(), "POST", ISSUE, reply)),
        );
        assert!(!writes.iter().any(|w| w.ends_with(" three")), "{writes:?}");
        let e = ran.expect_err("two are left");
        let ErrorKind::PartlyDone { retry, .. } = e.kind() else { panic!("{e:?}") };
        assert_eq!(retry.len(), 2, "{retry:?}");
    }

    /// Bug this prevents: `attachment delete a.txt` typed a second time deleting `A.txt`.
    #[test]
    fn a_file_is_changed_by_its_exact_name_only() {
        for args in [&["delete", "4", "A.TXT", "--yes"][..], &["edit", "4", "A.TXT", "--name", "x"]]
        {
            let argv: Vec<&str> = ["issue", "attachment"].iter().chain(args).copied().collect();
            let said = refused(&argv);
            assert!(said.contains(r#"did you mean "a.txt"?"#), "{argv:?}: {said}");
        }
    }

    /// Two of one name are told apart by their ids alone.
    #[test]
    fn one_of_two_with_a_name_is_picked_by_its_id() {
        let dir = tempfile::tempdir().expect("a directory");
        let into = dir.path().display().to_string();
        for argv in [
            &["issue", "attachment", "edit", "4", "dup.txt", "--name", "x"][..],
            &["issue", "attachment", "delete", "4", "dup.txt", "--yes"],
            &["issue", "attachment", "download", "4", "dup.txt", "-D", &into],
            &["issue", "attachment", "download", "4", "-D", &into],
        ] {
            let said = refused(argv);
            assert!(said.contains("ids 5, 6") && !said.contains("fjo api"), "{argv:?}: {said}");
            for verb in ["download", "edit", "delete"] {
                let named =
                    format!("fjo issue attachment {verb} 4 --host forge.test -R o/r --id 5");
                assert!(said.contains(&named), "{argv:?}: {said}");
            }
        }
        // A name that nothing has is no matter of ids.
        let said = refused(&["issue", "attachment", "download", "4", "nope", "-D", &into]);
        assert!(said.contains("it has: a.txt") && !said.contains("--id"), "{said}");
        for (argv, wrote) in [
            (&["edit", "4", "--id", "6", "--name", "x"][..], &["PATCH 4/assets/6"][..]),
            (&["delete", "4", "--id", "6", "--yes"], &["DELETE 4/assets/6"]),
            (
                &["delete", "4", "a.txt", "--id", "3", "--id", "5", "--yes"],
                &["DELETE 4/assets/3", "DELETE 4/assets/5"],
            ),
        ] {
            let argv: Vec<&str> = ["issue", "attachment"].iter().chain(argv).copied().collect();
            let (ran, _, writes) = run(&argv, forge());
            ran.unwrap_or_else(|e| panic!("{argv:?}: {e:?}"));
            assert_eq!(writes, wrote, "{argv:?}");
        }
        let fake =
            t::on(t::transport(), "GET", "/attachments/u6", Canned::new(200).with_body("six"));
        let argv = ["pr", "attachment", "download", "4", "--id", "6", "-D", &into];
        run(&argv, beside(fake)).0.expect("downloaded");
        assert_eq!(std::fs::read_to_string(dir.path().join("dup.txt")).unwrap(), "six");
    }

    #[test]
    fn a_name_that_is_not_there_or_taken_changes_nothing() {
        for (args, says) in [
            (&["delete", "4", "a.txt", "nope", "--yes"][..], "has no attachment called \"nope\""),
            (&["delete", "4", "a.txt", "--id", "77", "--yes"], "no attachment with id 77"),
            (&["edit", "4", "a.txt", "--name", "dup.txt"], "already has an attachment called"),
            (&["edit", "4", "a.txt", "--name", "../x"], "is not the name of a file"),
            (&["edit", "4", "a.txt", "--name", "a.txt"], "already called"),
            (&["delete", "4", "a.txt"], "--yes"),
        ] {
            let argv: Vec<&str> = ["issue", "attachment"].iter().chain(args).copied().collect();
            // clap's own refusal is not the command's.
            if args.contains(&"../x") {
                assert!(t::parse_back(&format!("fjo {}", argv.join(" "))).is_err());
                continue;
            }
            let (ran, _, writes) = run(&argv, forge());
            let e = ran.expect_err("refused");
            let said =
                forgejo_core::error::render::render(&e, forgejo_core::error::render::Color::Never);
            assert_eq!((e.exit_code(), writes.len()), (2, 0), "{argv:?}: {said}");
            assert!(said.contains(says), "{argv:?}: {said}");
        }
    }

    /// Bug this prevents: an address that whoever attached the file chose asked for with the
    /// token, and a name of theirs written outside the directory.
    #[test]
    fn a_download_keeps_the_token_and_the_directory() {
        let dir = tempfile::tempdir().expect("a directory");
        let into = dir.path().join("in").display().to_string();
        let there = format!(
            r#"[{},{{"id":9,"name":"ext","size":0,"type":"external","browser_download_url":"https://elsewhere.example/ext"}}]"#,
            asset(8, "../../up.txt")
        );
        let fake = t::on(t::transport(), "GET", ISSUE, Canned::json(200, there));
        let bytes = || Canned::new(200).with_body("abc");
        let fake = t::on(fake, "GET", "/attachments/u8", bytes());
        let fake = Arc::new(t::on(fake, "GET", "/ext", bytes()));
        let argv = ["issue", "attachment", "download", "4", "-D", &into, "-R", "o/r"];
        t::run_captured(&argv, fake.clone(), t::checkout).0.expect("both are downloaded");
        let mut names: Vec<_> =
            std::fs::read_dir(&into).unwrap().map(|e| e.unwrap().file_name()).collect();
        names.sort();
        assert_eq!(names, ["ext", "up.txt"]);
        let asked = fake.calls();
        let of = |path: &str| asked.iter().find(|c| c.path == path).expect("asked for");
        assert!(of("/attachments/u8").header("authorization").is_some());
        assert!(of("/ext").url.starts_with("https://elsewhere.example/"));
        assert!(of("/ext").header("authorization").is_none());
    }

    /// Bug this prevents: the issue created without a file that was never there, and one that is
    /// refused afterwards taking the issue's number with it.
    #[test]
    fn an_issue_is_created_with_its_files() {
        let (_dir, [one, two]) = files(["one", "two"]);
        let created = Canned::json(
            201,
            r#"{"id":40,"number":4,"title":"T","state":"open","html_url":"https://forge.test/o/r/issues/4"}"#,
        );
        let create = |fake: FakeTransport, second: &str| {
            let argv = ["issue", "create", "--title", "T", "-b", "x", "--attachment", &one];
            let argv: Vec<&str> = argv.iter().copied().chain(["--attachment", second]).collect();
            run(&argv, t::on(fake, "POST", "/api/v1/repos/o/r/issues", created.clone()))
        };
        let (ran, _, writes) = create(forge(), "/nowhere/x");
        assert_eq!((ran.expect_err("refused").exit_code(), writes.len()), (2, 0));

        let (ran, _, writes) = create(forge(), &two);
        ran.expect("created");
        assert_eq!(writes[1..], ["POST 4/assets one", "POST 4/assets two"]);

        let fake = beside(t::on(t::transport(), "POST", ISSUE, Canned::json(422, NO)));
        let e = create(fake, &two).0.expect_err("the files are left");
        let ErrorKind::PartlyDone { what, retry, .. } = e.kind() else { panic!("{e:?}") };
        assert!(what.starts_with("#4 was created"), "{what}");
        let retry: Vec<String> = retry.iter().map(ToString::to_string).collect();
        assert_eq!(retry.len(), 2, "{retry:?}");
        assert!(retry[0].starts_with(&format!("fjo issue attachment upload 4 {one} ")));
    }

    /// Bug this prevents: an issue or a comment made without the file it was for, because the
    /// instance takes no attachments, or none of that type.
    #[test]
    fn what_the_instance_does_not_take_is_refused_before_anything_is_written() {
        let (_dir, [exe, bare, txt]) = files(["a.EXE", "bare", "b.TXT"]);
        let with = |settings: &str, argv: &[&str], file: &str| {
            let at = "/api/v1/repos/o/r/issues";
            let settings = Canned::json(200, settings);
            let fake = t::on(t::transport(), "GET", "/api/v1/settings/attachment", settings);
            let fake = t::on(fake, "POST", at, Canned::json(201, r#"{"number":4,"title":"T"}"#));
            let new = Canned::json(201, r#"{"id":55}"#);
            let fake = t::on(fake, "POST", &format!("{at}/4/comments"), new);
            let (ran, _, writes) = run(&[argv, &[file]].concat(), beside(fake));
            (ran.map_err(|e| (e.exit_code(), e.to_string())), writes.len())
        };
        let takes = |types: &str| format!(r#"{{"enabled":true,"allowed_types":"{types}"}}"#);
        // A test that opens the editor panics.
        for argv in [
            &["issue", "create", "--title", "T", "-e", "--attachment"][..],
            &["issue", "comment", "4", "-e", "--attachment"],
            &["issue", "comment", "4", "--edit", "55", "-e", "--attachment"],
            &["pr", "attachment", "upload", "4"],
        ] {
            for (settings, file, says) in [
                (r#"{"enabled":false,"allowed_types":""}"#, &txt, "attachments turned off"),
                (&takes(".zip, .Txt"), &exe, "files that end in .zip, .txt"),
                (&takes(".zip|.txt"), &bare, "does not take \"bare\""),
            ] {
                let (ran, writes) = with(settings, argv, file);
                let (code, said) = ran.expect_err("refused");
                assert_eq!((code, writes), (2, 0), "{argv:?}: {said}");
                assert!(said.contains(says), "{argv:?}: {said}");
            }
        }
        let upload = &["issue", "attachment", "upload", "4"];
        for (settings, file) in [
            (&takes(".zip, .Txt"), &txt),
            // The server looks at the content for these.
            (&takes(".zip,image/*"), &exe),
            (&takes("*/*"), &bare),
            (&takes(""), &bare),
        ] {
            assert_eq!(with(settings, upload, file), (Ok(()), 1), "{settings} {file}");
        }

        // Without its settings, as with a token that may not read them.
        let gone = Canned::json(404, r#"{"message":"Not Found"}"#);
        let fake = t::on(t::transport(), "POST", ISSUE, gone);
        let (ran, ..) = run(&["issue", "attachment", "upload", "4", &txt], beside(fake));
        let hint = ran.expect_err("refused").ctx.hint.expect("a hint");
        assert!(hint.contains("attachments turned off"), "{hint}");
    }

    /// Bug this prevents: `--json assets` of a new issue without the files just attached, and of
    /// an edited comment without those it has, since Forgejo answers before or without them.
    #[test]
    fn json_has_every_file_that_is_there() {
        let (_dir, [new]) = files(["new.txt"]);
        for (argv, names) in [
            (&["issue", "create", "--title", "T", "-b", "x"][..], &["new.txt"][..]),
            (&["issue", "comment", "4", "-b", "x"], &["new.txt"]),
            (&["issue", "comment", "4", "--edit", "55", "-b", "y"], &["c.txt", "new.txt"]),
            (&["issue", "comment", "4", "--edit", "55"], &["c.txt", "new.txt"]),
        ] {
            let at = "/api/v1/repos/o/r/issues";
            let old = format!(
                r#"{{"id":55,"body":"x","issue_url":"https://forge.test/o/r/issues/4","user":{{"id":1}},"assets":[{}]}}"#,
                asset(7, "c.txt")
            );
            let bare = r#"{"id":55,"body":"y","assets":null}"#;
            let comment = format!("{COMMENTS}/55");
            let fake = t::on(t::transport(), "GET", &comment, Canned::json(200, old));
            let fake = t::on(fake, "PATCH", &comment, Canned::json(200, bare));
            let fake = t::on(fake, "POST", at, Canned::json(201, r#"{"number":4,"title":"T"}"#));
            let fake = t::on(fake, "POST", &format!("{at}/4/comments"), Canned::json(201, bare));
            let jq = ["--attachment", &new, "--jq", "[.assets[].name]"];
            let (ran, out, _) = run(&[argv, &jq].concat(), beside(fake));
            ran.unwrap_or_else(|e| panic!("{argv:?}: {e:?}"));
            assert_eq!(serde_json::from_str::<Vec<String>>(&out).unwrap(), names, "{argv:?}");
        }
    }

    /// Bug this prevents: nothing on standard output for an issue, a comment or a file that is
    /// there, so that a script loses it when a file after it is refused.
    #[test]
    fn what_was_made_is_printed_when_a_file_after_it_is_refused() {
        let (_dir, [one, two]) = files(["one", "two"]);
        let reply = |c: &forgejo_core::http::transport::RecordedCall| match c.query_param("name") {
            Some("two") => Canned::json(422, NO),
            name => Canned::json(201, asset(11, name.unwrap_or_default())),
        };
        let page = "https://forge.test/o/r/issues/4";
        let issue = format!(r#"{{"number":4,"title":"T","html_url":"{page}"}}"#);
        let comment = format!(r#"{{"id":55,"html_url":"{page}#issuecomment-55"}}"#);
        let with = ["--attachment", &one, "--attachment", &two];
        for (argv, printed) in [
            ([&["issue", "create", "--title", "T", "-b", "x"], &with[..]].concat(), page),
            ([&["issue", "comment", "4", "-b", "x"], &with[..]].concat(), "#issuecomment-55"),
            ([&["issue", "comment", "4", "--edit", "55"], &with[..]].concat(), "one"),
            (["issue", "attachment", "upload", "4", &one, &two].to_vec(), "Attached one"),
        ] {
            let at = "/api/v1/repos/o/r/issues";
            let fake = t::on_fn(t::transport(), "POST", ISSUE, reply);
            let fake = t::on_fn(fake, "POST", &format!("{COMMENTS}/55/assets"), reply);
            let fake = t::on(fake, "POST", at, Canned::json(201, issue.clone()));
            let fake = t::on(
                fake,
                "POST",
                &format!("{at}/4/comments"),
                Canned::json(201, comment.clone()),
            );
            let argv = match printed {
                "one" => [&argv[..], &["--jq", ".assets[].name"]].concat(),
                _ => argv,
            };
            let (ran, out, _) = run(&argv, beside(fake));
            let e = ran.expect_err("two is refused");
            assert!(matches!(e.kind(), ErrorKind::PartlyDone { .. }), "{argv:?}: {e:?}");
            assert!(out.contains(printed), "{argv:?}: {out:?}");
        }
    }
}
