//! `--add-label` and `--remove-label`, for `issue edit` and `pr edit`.
//!
//! The change goes through the label routes, never through a body with the whole set: a set would
//! discard a label somebody else added between the read and the write, and of two labels of one
//! exclusive scope (`prio/low` and `prio/high`) Forgejo keeps the last of a set, but the new one
//! of an addition.

use forgejo_core::error::render::Command;
use forgejo_core::error::{Error, Result};
use forgejo_core::http::{Request, encode};
use forgejo_core::types::ids::IssueIndex;
use forgejo_core::types::{RepoSlug, same_name_ci};
use forgejo_model::Label;

use super::meta::{At, Rest};
use crate::cmd::support::{self, SetEdit};

/// The label part of an edit, every name looked up.
#[derive(Debug, Default)]
pub struct LabelEdit {
    add: Vec<Label>,
    /// Every label on the issue before the edit.
    attached: Vec<Label>,
    /// Those of them to take off.
    removing: Vec<Label>,
    /// Notes about the edit (a label to take off that is not on), for the caller to print once its
    /// last write has gone through.
    pub notes: Vec<String>,
}

impl LabelEdit {
    /// Look up what `labels` adds to and removes from an issue of `slug` that carries `attached`.
    /// A name that is not there is refused here, before the first write.
    pub async fn plan(
        api: &forgejo_client::Api,
        slug: &RepoSlug,
        attached: &[Label],
        labels: SetEdit<'_>,
    ) -> Result<Self> {
        if labels.is_empty() {
            return Ok(Self::default());
        }
        let (change, notes) =
            support::resolve::plan_label_change(api, slug, attached, labels).await?;
        let removing = attached.iter().filter(|l| change.remove.contains(&l.id)).cloned().collect();
        Ok(Self { add: change.add, attached: attached.to_vec(), removing, notes })
    }

    /// Whether there is nothing to send: also when every label is as it was asked to be.
    pub fn is_empty(&self) -> bool {
        self.add.is_empty() && self.removing.is_empty()
    }

    /// Make the change on issue `this`, as steps of `rest`. One that fails stops nothing: the
    /// labels do not need one another, and nothing else needs them.
    pub async fn write(&self, at: At<'_>, this: IssueIndex, rest: &mut Rest) -> Result<()> {
        if !self.add.is_empty() {
            match add(at, this, &self.add).await {
                Ok(now) => self.added(at, this, &now, rest)?,
                Err(e) => {
                    let ask = |cmd| ask(cmd, &self.add.iter().collect::<Vec<_>>());
                    rest.failed_first(format!("add labels to #{this}"), e, ask)?;
                }
            }
        }
        for label in &self.removing {
            match detach(at, this, label, &self.attached).await {
                Ok(()) => rest.done(removed(label)),
                Err(e) => rest.failed_first(remove(label), e, |cmd| {
                    cmd.flag_value("--remove-label", &label.name)
                })?,
            }
        }
        Ok(())
    }

    /// Record what became of the labels to add, going by `now`, the labels of `this` in Forgejo's
    /// answer: it leaves one out without an error.
    fn added(&self, at: At<'_>, this: IssueIndex, now: &[Label], rest: &mut Rest) -> Result<()> {
        let there = |l: &&Label| now.iter().any(|n| n.id == l.id);
        let (there, left): (Vec<&Label>, Vec<&Label>) = self.add.iter().partition(there);
        if left.is_empty() {
            rest.done(format!("the new labels were added to #{this}"));
            return Ok(());
        }
        if !there.is_empty() {
            rest.done(format!("label {} was added to #{this}", names(&there)));
        }
        let left_out = names(&left);
        let e = support::not_made(format!(
            "Forgejo left out label {left_out} and gave no reason. See the labels of {} with \
             `{}`: it may be gone, or of one exclusive scope with another",
            at.slug,
            support::command("label list").with_repo(at.slug),
        ))
        .look_with(view(at, this));
        rest.failed_first(format!("add label {left_out} to #{this}"), e, |cmd| ask(cmd, &left))
    }

    /// [`LabelEdit::settle`] for an edit whose other request was not answered, so that nothing
    /// says which labels `this` has: it is read once, when a label was taken off.
    pub async fn settle_unanswered(
        &self,
        at: At<'_>,
        this: IssueIndex,
        rest: &mut Rest,
    ) -> Result<()> {
        if self.taken_off(rest).is_empty() {
            return Ok(());
        }
        match read(at, this).await {
            Ok(now) => self.settle(at, this, now, rest).await.map(|_| ()),
            Err(e) => {
                rest.failed_apart(&self.read_back(this, rest), e, Some(view(at, this).into()))
            }
        }
    }

    /// The labels that a request was sent for to take them off, and that was answered.
    fn taken_off(&self, rest: &Rest) -> Vec<&str> {
        let done = self.removing.iter().filter(|l| rest.did(&removed(l)));
        done.map(|l| l.name.as_str()).collect()
    }

    /// The step that reads `this` after the edit, as one that failed is named: what was taken off
    /// may still be on, which only the issue shows.
    pub fn read_back(&self, this: IssueIndex, rest: &Rest) -> String {
        match self.taken_off(rest).as_slice() {
            [] => format!("read #{this} back"),
            off => format!("confirm that #{this} no longer has label {}", off.join(", ")),
        }
    }

    /// Take off by id what is still among `now`, the labels of `this` after [`LabelEdit::write`]:
    /// the name went to another label called that, which the issue does not carry. Answers the
    /// labels as they then are. One that no request takes off is a failed step.
    pub async fn settle(
        &self,
        at: At<'_>,
        this: IssueIndex,
        now: Vec<Label>,
        rest: &mut Rest,
    ) -> Result<Vec<Label>> {
        let missed = |now: &[Label], rest: &Rest| -> Vec<Label> {
            let taken = |l: &&Label| self.removing.iter().any(|r| r.id == l.id);
            now.iter().filter(taken).filter(|l| rest.did(&removed(l))).cloned().collect()
        };
        let left = missed(&now, rest);
        for label in &left {
            rest.not_done(&removed(label));
        }
        let mut again = false;
        for label in &left {
            let e = match detach_by_id(at, this, label).await {
                Ok(true) => {
                    again = true;
                    rest.done(removed(label));
                    continue;
                }
                Ok(false) => still_attached(at, this, label),
                Err(e) => e,
            };
            rest.failed_apart(&remove(label), e, None)?;
        }
        if !again {
            return Ok(now);
        }
        let now = match read(at, this).await {
            Ok(now) => now,
            Err(e) => {
                rest.failed_apart(&self.read_back(this, rest), e, Some(view(at, this).into()))?;
                return Ok(now);
            }
        };
        for label in missed(&now, rest) {
            rest.not_done(&removed(&label));
            rest.failed_apart(&remove(&label), still_attached(at, this, &label), None)?;
        }
        Ok(now)
    }
}

/// The labels of `this` as they are.
async fn read(at: At<'_>, this: IssueIndex) -> Result<Vec<Label>> {
    let (owner, name) = (&at.slug.owner, &at.slug.name);
    Ok(at.api.issue().get_issue(owner, name, this.get()).await?.labels)
}

/// The command that shows `this`.
fn view(at: At<'_>, this: IssueIndex) -> Command {
    support::command("issue view").operand(&this.to_string()).with_repo(at.slug)
}

/// `cmd`, an `edit`, with the flags that add `labels`.
fn ask(cmd: Command, labels: &[&Label]) -> Command {
    labels.iter().fold(cmd, |cmd, label| cmd.flag_value("--add-label", &label.name))
}

fn names(labels: &[&Label]) -> String {
    labels.iter().map(|l| l.name.as_str()).collect::<Vec<_>>().join(", ")
}

/// `label` coming off, as the steps of an edit name it.
fn removed(label: &Label) -> String {
    format!("label {} was removed", label.name)
}

/// The step that takes `label` off.
fn remove(label: &Label) -> String {
    format!("remove label {}", label.name)
}

/// `POST /repos/{owner}/{repo}/issues/{index}/labels` with label **ids**.
///
/// The generated `IssueLabelsOption` carries names only, and a name lets the server choose
/// between a repository label and an organization label of that name; an id is the label meant.
/// Answers every label of the issue afterwards.
async fn add(at: At<'_>, this: IssueIndex, labels: &[Label]) -> Result<Vec<Label>> {
    let (owner, name) = (encode::seg(&at.slug.owner)?, encode::seg(&at.slug.name)?);
    let path = format!("/repos/{owner}/{name}/issues/{this}/labels");
    let ids: Vec<i64> = labels.iter().map(|l| l.id.get()).collect();
    let body = serde_json::json!({ "labels": ids });
    at.api.client().json(Request::post(path).json_body(&body)?).await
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
/// afterwards: see [`detach_by_id`]. `.` and `..` can be no part of a path, so a label called that
/// goes there directly.
async fn detach(at: At<'_>, this: IssueIndex, label: &Label, attached: &[Label]) -> Result<()> {
    if encode::seg(&label.name).is_err() && detach_by_id(at, this, label).await? {
        return Ok(());
    }
    let id = label.id.to_string();
    let shared = attached.iter().any(|l| l.id != label.id && same_name_ci(&l.name, &label.name));
    let by_id = shared
        && !is_an_organizations(label)
        && !attached.iter().any(|l| same_name_ci(&l.name, &id));
    send_removal(at, this, if by_id { &id } else { &label.name }).await
}

/// Take `label` off by its id, or answer `false`, having sent nothing, when Forgejo would not read
/// it as one: it looks an organization's label up by name alone, and takes a number for the name
/// of any label called that before it takes it for an id.
async fn detach_by_id(at: At<'_>, this: IssueIndex, label: &Label) -> Result<bool> {
    let id = label.id.to_string();
    if is_an_organizations(label)
        || !support::resolve::no_label_is_named(at.api, at.slug, &id).await?
    {
        return Ok(false);
    }
    send_removal(at, this, &id).await?;
    Ok(true)
}

async fn send_removal(at: At<'_>, this: IssueIndex, identifier: &str) -> Result<()> {
    let body = forgejo_model::DeleteLabelsOption::default();
    let (owner, name) = (&at.slug.owner, &at.slug.name);
    at.api.issue().remove_label(owner, name, this.get(), identifier, &body).await
}

/// Whether a label is an organization's rather than the repository's, by the route it is at.
fn is_an_organizations(label: &Label) -> bool {
    label.url.contains("/api/v1/orgs/")
}

/// A label [`detach`] was asked to take off and the issue still carries: Forgejo took the
/// identifier for another label, and answers a removal of one that is not attached with success.
fn still_attached(at: At<'_>, this: IssueIndex, label: &Label) -> Error {
    support::not_made(format!(
        "label {:?} is still attached to #{this}: another label of {} has that name or \
         number, and Forgejo resolves a removal to it. Rename one of the two, or remove the label \
         in a browser",
        label.name, at.slug,
    ))
    .look_with(view(at, this))
}
