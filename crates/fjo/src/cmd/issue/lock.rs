//! Locking a conversation, for `fjo issue lock` and `unlock` and `fjo pr lock` and `unlock`.
//!
//! Forgejo locks both through the issue route (`/issues/{index}/lock`), a pull request by its
//! number. Neither verb asks for `--yes`: each is undone by the other.

use clap::Args as ClapArgs;
use forgejo_client::Api;
use forgejo_core::error::{ErrorKind, Result};
use forgejo_core::types::RepoSlug;
use forgejo_core::types::ids::IssueIndex;
use forgejo_model::IssueLockOption;

use crate::args::{LockReason, open_enum};
use crate::cmd::support;

/// `-r/--reason`, for `issue lock` and `pr lock`.
#[derive(Debug, Default, ClapArgs)]
pub struct ReasonArg {
    /// Why, shown on the conversation: too-heated, off-topic, resolved, spam, or your own words.
    /// Forgejo requires one; asked for when omitted on a terminal
    #[arg(
        short = 'r',
        long,
        value_name = "REASON",
        value_parser = open_enum::<LockReason>(),
        hide_possible_values = true
    )]
    pub reason: Option<LockReason>,
}

impl ReasonArg {
    /// The reason to send: the one given, or the one picked where `may_prompt` allows a prompt.
    ///
    /// Forgejo refuses a lock without one (`IssueLockOption.Reason` is `binding:"Required"`), and
    /// none is made up here, since it is shown on the conversation in the caller's name.
    pub fn or_asked(&self, may_prompt: bool) -> Result<LockReason> {
        let reason = match &self.reason {
            Some(reason) => reason.clone(),
            None => {
                let question = "Forgejo needs a reason to lock a conversation.";
                let offered = LockReason::KNOWN.iter().map(|r| (*r).to_owned()).collect();
                let picked = support::interact::choose(may_prompt, question, "--reason", offered)?;
                LockReason::from(picked.as_str())
            }
        };
        match reason.as_forgejo().trim().is_empty() {
            true => Err(support::usage("--reason was given no text; Forgejo needs one to lock")),
            false => Ok(reason),
        }
    }
}

/// What to do to a conversation.
#[derive(Debug, Clone, Copy)]
pub enum Change<'a> {
    Lock(&'a LockReason),
    Unlock,
}

impl Change<'_> {
    /// The verb as typed.
    pub fn verb(self) -> &'static str {
        match self {
            Self::Lock(_) => "lock",
            Self::Unlock => "unlock",
        }
    }

    /// What the verb's answer says was done.
    pub fn done(self) -> &'static str {
        match self {
            Self::Lock(_) => "Locked",
            Self::Unlock => "Unlocked",
        }
    }

    /// What the conversation is afterwards.
    pub fn state(self) -> &'static str {
        match self {
            Self::Lock(_) => "locked",
            Self::Unlock => "unlocked",
        }
    }
}

/// Make `change` to issue or pull request `n`, which was read as `locked` or not. Answers whether
/// it was made: one in the wanted state already is left alone.
///
/// Forgejo answers a second lock, and a second unlock, with a 409 that has no body
/// (`routers/api/v1/repo/issue_lock.go`). So does a request that is repeated because the answer to
/// the first was lost, and one that somebody else came before.
pub async fn apply(
    api: &Api,
    slug: &RepoSlug,
    n: IssueIndex,
    locked: bool,
    change: Change<'_>,
) -> Result<bool> {
    let (owner, name) = (&slug.owner, &slug.name);
    let made = match change {
        Change::Lock(_) if locked => false,
        Change::Unlock if !locked => false,
        Change::Lock(reason) => {
            let option = IssueLockOption { reason: Some(reason.as_forgejo().to_owned()) };
            took(api.issue().lock_issue(owner, name, n.get(), &option).await)?
        }
        Change::Unlock => took(api.issue().unlock_issue(owner, name, n.get()).await)?,
    };
    if !made && let Change::Lock(_) = change {
        support::warn(&format!(
            "#{n} is already locked, and keeps the reason it was locked with; unlock it first to \
             give another"
        ));
    }
    Ok(made)
}

/// Whether the change was made, where a 409 says that there was nothing to change.
fn took(answer: Result<()>) -> Result<bool> {
    match answer {
        Ok(()) => Ok(true),
        Err(e) if matches!(e.kind(), ErrorKind::Conflict { .. }) => Ok(false),
        Err(e) => Err(e),
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use super::*;
    use crate::cmd::support::testing as t;

    /// Forgejo answers 422 for a lock without a reason, and the reason is shown on the
    /// conversation: it is asked for, never made up, before any request.
    #[test]
    fn a_lock_without_a_reason_is_refused_before_any_request() {
        for argv in [
            &["issue", "lock", "4", "-R", "o/r"][..],
            &["issue", "lock", "4", "-r", " ", "-R", "o/r"],
            &["pr", "lock", "4", "-R", "o/r"],
        ] {
            let fake = Arc::new(t::transport());
            let e = t::run_argv(argv, fake.clone(), t::checkout).unwrap_err();
            assert_eq!(e.exit_code(), 2, "{argv:?}: {e}");
            assert!(e.to_string().contains("--reason"), "{argv:?}: {e}");
            assert_eq!(fake.call_count(), 0, "{argv:?}");
        }
    }

    #[test]
    fn own_words_are_a_reason_as_typed() {
        let given = ReasonArg { reason: Some(LockReason::from("moved to the list")) };
        assert_eq!(given.or_asked(false).unwrap().as_forgejo(), "moved to the list");
    }
}
