//! `--auto` and `--disable-auto`: a merge that Forgejo does later.
//!
//! Forgejo looks at a scheduled merge again only when a check reports a success or a review
//! approves (`services/automerge` in its source). Scheduling answers the same whether or not one
//! of those is still to come, so what is left to wait for is read afterwards and said.

use forgejo_core::{Error, Result};

use super::strategy::Merge;
use super::{Merging, not_now};
use crate::cmd::pr::checks;
use crate::cmd::status_checks::{self, Reading, Required, Scope, Verdict};
use crate::cmd::support;
use crate::runtime::Runtime;

/// Say that the merge is scheduled, and what it waits for.
pub async fn scheduled(rt: &Runtime, cx: &Merging<'_>, merge: &Merge) -> Result<()> {
    let n = cx.found.pr.number;
    let style = &merge.style;
    if cx.read().await.is_ok_and(|pr| pr.merged) {
        support::note(rt.term(), &format!("Merged #{n} with {style}"));
        return Ok(());
    }
    support::note(rt.term(), &format!("#{n} will be merged with {style} once its checks pass"));
    let disable = cx.command("pr merge").flag("--disable-auto");
    let (base, waits_for) = match waiting(cx).await {
        Ok(read) => read,
        Err(e) => {
            support::warn(&format!("what #{n} still waits for could not be read: {e}"));
            return Ok(());
        }
    };
    let Some(checks) = waits_for else {
        support::warn(&format!(
            "{base} requires no checks, so Forgejo merges #{n} as soon as any check succeeds or a \
             review approves; `{disable}` takes it back"
        ));
        return Ok(());
    };
    match checks.verdict() {
        Verdict::Pending => {}
        Verdict::Failed => support::warn(&format!(
            "#{n} is not merged while a check that {base} requires has failed ({})",
            checks.summary()
        )),
        Verdict::None | Verdict::Passed => {
            let now = cx.command("pr merge").flag(&format!("-s {style}"));
            support::warn(&format!(
                "every check that {base} requires has passed already, and Forgejo looks again \
                 only when another one succeeds or a review approves; if #{n} waits for neither, \
                 `{disable}` and `{now}` merge it now"
            ));
        }
    }
    Ok(())
}

/// The base branch, and the checks it requires as they are now: `None` when it requires none.
async fn waiting(cx: &Merging<'_>) -> Result<(String, Option<Reading>)> {
    let pr = &cx.found.pr;
    let base = crate::cmd::pr::common::base_ref(pr).to_owned();
    let required = checks::required(cx.api, &cx.found.slug, &base).await?;
    let Some(sha) = checks::head_sha(pr).filter(|_| required != Required::Nothing) else {
        return Ok((base, None));
    };
    let status = status_checks::combined(cx.api, &cx.found.slug, &sha).await?;
    Ok((base, Some(Reading::new(status, &required, Scope::Required))))
}

/// The error of a merge that could not be scheduled: one is, already.
pub fn explain(cx: &Merging<'_>, e: Error) -> Error {
    if e.ctx.status != Some(409) {
        return e;
    }
    let disable = cx.command("pr merge").flag("--disable-auto");
    e.with_hint(format!("`{disable}` takes back the merge that is scheduled"))
}

/// `--disable-auto`.
pub async fn cancel(rt: &Runtime, cx: &Merging<'_>) -> Result<()> {
    let (slug, n) = (&cx.found.slug, cx.found.pr.number);
    let sent = cx.api.repo().cancel_scheduled_auto_merge(&slug.owner, &slug.name, n.get()).await;
    match sent {
        // The pull request was just read, so what is not there is the schedule.
        Err(e) if e.answered_not_found() => {
            let merged = if cx.found.pr.merged { ": it is merged" } else { "" };
            Err(not_now(n, None, format!("no merge of #{n} is scheduled{merged}")))
        }
        Err(e) => Err(e),
        Ok(()) => {
            support::note(rt.term(), &format!("#{n} is no longer merged automatically"));
            Ok(())
        }
    }
}
