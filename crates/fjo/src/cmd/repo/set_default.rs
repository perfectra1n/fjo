//! `fjo repo set-default` — write down which remote is *the* repository.
//!
//! Repository resolution scores remote names (`upstream` 3, `forgejo`/`codeberg` 2, `origin` 1) and
//! a tie at the top is [`ErrorKind::AmbiguousRemote`](forgejo_core::ErrorKind::AmbiguousRemote),
//! which names the candidates and stops. This command is the answer to that error, and to its
//! opposite: a checkout where the *highest*-scoring remote is not the one you mean.
//!
//! What it writes is git config `remote.<name>.fjo-resolved`, namespaced per remote exactly as
//! `gh` namespaces `gh-resolved`, so both tools live in one clone without fighting. Three values:
//!
//! | value | meaning |
//! | --- | --- |
//! | `base` | this remote's URL *is* the repository |
//! | `owner/name` or `host/owner/name` | the repository, named directly — no URL parsing at all |
//! | `NONE` | stop asking: this checkout has no Forgejo repository |
//!
//! The middle form is the escape hatch that matters. A remote whose URL fjo cannot place, such as
//! one written through an SSH alias no `ssh_host` names (`git@work-forge:whatever/thing.git`),
//! cannot be parsed into a host and a slug, and `set-default` is how such a checkout is made to
//! work without one — which is why the resolver reads that value *verbatim* rather than looking at
//! the URL again.

use clap::Args as ClapArgs;
use forgejo_core::context::git::GitCtx;
use forgejo_core::context::{
    RESOLVED_BASE, RESOLVED_NONE, RESOLVED_SUFFIX, RemoteOn, remote_score, resolved_key,
};
use forgejo_core::error::render::Carried;
use forgejo_core::http::redact;
use forgejo_core::types::RepoSlug;
use forgejo_core::{Error, Result};

use crate::args::{DefaultOwner, RepoArg};
use crate::cmd::support::steps::{self, Local, Steps};
use crate::cmd::support::usage;
use crate::cmd::support::{self, Emit};
use crate::global::GlobalOpts;
use crate::runtime::Runtime;

#[derive(Debug, ClapArgs)]
#[command(long_about = "\
Set the default repository for this checkout.

Overrides automatic remote selection. Without an argument, prompts for a
repository. The picker also lets you disable automatic selection for this checkout.

  fjo repo set-default --view
  fjo repo set-default forgejo/forgejo
  fjo repo set-default --unset")]
pub struct Args {
    /// The repository to record. It should be one this checkout has a remote for
    #[arg(value_name = "REPOSITORY")]
    pub repo: Option<RepoArg>,

    /// Print what fjo currently resolves, and why
    #[arg(long, conflicts_with_all = ["unset", "repo"])]
    pub view: bool,

    /// Forget every recorded choice in this checkout
    #[arg(long, conflicts_with = "repo")]
    pub unset: bool,
}

/// One remote, and what repository (if any) its URL names.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Candidate {
    pub remote: String,
    pub url: String,
    pub score: u8,
    /// Whether it is on the instance the choice is about.
    pub on: RemoteOn,
    /// What its URLs alone, with no `--host`, say it is on that instance: what `base` stands for.
    pub base: Option<RepoSlug>,
}

impl Candidate {
    /// The repository it is on the instance.
    fn slug(&self) -> Option<&RepoSlug> {
        match &self.on {
            RemoteOn::This(slug) => slug.as_ref(),
            RemoteOn::Unsaid(_) | RemoteOn::Another(_) => None,
        }
    }

    fn label(&self) -> String {
        match self.slug() {
            Some(slug) => format!("{slug}  ({})", self.remote),
            None => format!(
                "{}  ({} — not a repository URL on this host)",
                redact::typed(&self.url),
                self.remote
            ),
        }
    }
}

pub async fn run(rt: &Runtime, globals: &GlobalOpts, args: &Args, emit: &mut Emit) -> Result<()> {
    // Every path here writes or reads git config in *this* checkout, so unlike the rest of the
    // group there is no `-R` shortcut: without a work tree there is nothing to configure.
    forgejo_core::context::require_git_repo(rt.git())?;

    if args.view {
        return view(rt, globals, emit);
    }
    if args.unset {
        return unset(rt);
    }

    let candidates = candidates(rt)?;
    match &args.repo {
        Some(arg) => {
            let api = support::api(rt);
            let slug = arg.complete(rt.host_of(arg)?, &api, DefaultOwner::Me).await?;
            record(rt, &candidates, &slug)
        }
        None => pick(rt, globals, &candidates),
    }
}

/// `--view`: what is resolved, and which rule produced it.
///
/// The `source` line is the point. "fjo is talking to them/proj" invites the question "why?", and
/// `RepoSource` already knows the answer — `-R`, an environment variable, this very config key, or
/// remote-name scoring with the score it won by.
fn view(rt: &Runtime, globals: &GlobalOpts, emit: &mut Emit) -> Result<()> {
    let ctx = rt.repo(globals)?;
    emit.line(&ctx.slug.to_string())?;
    support::note(rt.term(), &format!("resolved from {}", ctx.source));
    Ok(())
}

/// Every choice saved in this checkout: the key and its value.
fn saved(git: &dyn GitCtx) -> Result<Vec<(String, String)>> {
    git.config_get_regexp(&saved_pattern())
}

fn saved_pattern() -> String {
    format!(r"^remote\..*\.{RESOLVED_SUFFIX}$")
}

/// The steps that make `value`, saved on `remote`, the one default of this checkout: it is
/// written, and what was saved on any other remote is removed. The resolver takes the first it
/// comes to in the order of the remotes' names, so an older one could still be what counts.
///
/// `renamed` is a remote that an earlier step gives another name, and its choice with it.
pub(super) fn default_is<'a>(
    git: &'a dyn GitCtx,
    remote: &str,
    value: &'a str,
    renamed: Option<&str>,
) -> Result<Vec<Local<'a>>> {
    let key = resolved_key(remote);
    let mut before = saved(git)?;
    let check = !before.is_empty();
    // Git does not replace two values with one.
    let twice = before.iter().filter(|(saved, _)| *saved == key).count() > 1;
    let kept = [Some(key.clone()), renamed.map(resolved_key)];
    before.retain(|(other, _)| !kept.contains(&Some(other.clone())));
    before.dedup_by(|a, b| a.0 == b.0);
    let removal = |other: String| Local::<'a> {
        doing: format!("remove the older {other}, which may still be the one that counts"),
        done: format!("the older {other} was removed from .git/config"),
        by: steps::git(None, &["config", "--local", "--unset-all", &other]),
        act: Box::new(move || git.config_unset_local(&other)),
    };
    let mut plan: Vec<Local<'a>> = twice.then(|| removal(key.clone())).into_iter().collect();
    let wrote = key.clone();
    plan.push(Local {
        doing: format!("save the default repository on remote {remote}"),
        done: format!("the default repository was saved on remote {remote}"),
        by: steps::git(None, &["config", "--local", &key, value]),
        act: Box::new(move || git.config_set_local(&wrote, value)),
    });
    plan.extend(before.into_iter().map(|(other, _)| removal(other)));
    if check {
        plan.push(Local {
            doing: "leave no other default".to_owned(),
            done: "it is the only one".to_owned(),
            by: where_it_is(),
            act: Box::new(move || none_left(git, Some((&key, value)))),
        });
    }
    Ok(plan)
}

/// The command that says which file each choice is in.
fn where_it_is() -> Carried {
    let pattern = saved_pattern();
    steps::git(None, &["config", "--show-origin", "--get-regexp", &pattern])
}

/// Refuse to call it done while git still reads a choice other than `only` from a file this
/// command does not write: `config.worktree`, or the configuration of the user.
fn none_left(git: &dyn GitCtx, only: Option<(&str, &str)>) -> Result<()> {
    let left = saved(git)?.into_iter().find(|(key, value)| Some((&**key, &**value)) != only);
    match left {
        None => Ok(()),
        Some((key, value)) => Err(usage(format!(
            "{key} is still {value}, in a file other than this checkout's .git/config; remove it \
             there"
        ))),
    }
}

/// Save `value` on `remote` as this checkout's only default.
fn save(rt: &Runtime, remote: &str, value: &str) -> Result<()> {
    Steps::default().take(default_is(rt.git(), remote, value, None)?)
}

fn unset(rt: &Runtime) -> Result<()> {
    let existing = saved(rt.git())?;
    if existing.is_empty() {
        support::note(rt.term(), "no default repository saved for this checkout");
        return Ok(());
    }
    let mut steps = Steps::default();
    for (key, _) in &existing {
        rt.git().config_unset_local(key)?;
    }
    steps.done("no default is left in this checkout's .git/config");
    none_left(rt.git(), None).map_err(|e| steps.failed("leave no default", e, [where_it_is()]))?;
    support::note(rt.term(), "unset the default repository of this checkout");
    Ok(())
}

/// Every remote, with the repository its URL names, best-scoring first.
fn candidates(rt: &Runtime) -> Result<Vec<Candidate>> {
    let mut out: Vec<Candidate> = Vec::new();
    for remote in rt.git().remotes()? {
        let url = remote.fetch.clone().or_else(|| remote.push.clone()).unwrap_or_default();
        out.push(Candidate {
            score: remote_score(&remote.name),
            on: rt.host().remote_on(&remote),
            base: rt.base_of(&remote),
            remote: remote.name,
            url,
        });
    }
    // Same ordering as the resolver's, so the picker's first entry is the one that would have been
    // chosen automatically. A picker that offered them in a different order would quietly teach the
    // user the wrong mental model.
    out.sort_by(|a, b| b.score.cmp(&a.score).then_with(|| a.remote.cmp(&b.remote)));
    Ok(out)
}

/// Write the choice for `slug`, using the narrowest form that works.
///
/// `base` when a remote's URL already names the repository — self-maintaining, because it keeps
/// working after `git remote set-url`. Else the name goes on a remote that is on this instance, or
/// on one whose URL does not say where it is, which is the SSH-alias case. Of several, the
/// best-scoring one, because the resolver walks remotes in score order. `owner/name` alone is
/// looked up on the instance a command here is about without `--host`, so when that is another
/// one it is `host/owner/name`. A checkout with remotes on other instances only is refused.
pub(crate) fn record(rt: &Runtime, candidates: &[Candidate], slug: &RepoSlug) -> Result<()> {
    if let Some(c) = candidates.iter().find(|c| c.base.as_ref() == Some(slug)) {
        save(rt, &c.remote, RESOLVED_BASE)?;
        support::note(
            rt.term(),
            &format!("{slug} recorded: remote {} is the base repository", c.remote),
        );
        return Ok(());
    }

    if candidates.is_empty() {
        return Err(usage(format!(
            "this checkout has no Git remotes. Add one or pass -R {slug} with each command."
        )));
    }
    let this = candidates.iter().find(|c| matches!(c.on, RemoteOn::This(_)));
    let unsaid = || candidates.iter().find(|c| matches!(c.on, RemoteOn::Unsaid(_)));
    let Some(fallback) = this.or_else(unsaid) else {
        return Err(no_remote_there(rt.host(), candidates, slug));
    };
    let value =
        if rt.is_the_checkouts_host() { slug.to_string() } else { format!("{}/{slug}", rt.host()) };
    save(rt, &fallback.remote, &value)?;
    support::note(
        rt.term(),
        &format!(
            "{slug} saved for remote {}.\n\
             The repository name is stored explicitly because no remote's URL gives it.",
            fallback.remote
        ),
    );
    if !candidates.iter().any(|c| c.on.is(slug)) {
        support::warn(&format!(
            "warning: no remote of this checkout is {slug}, so commands that go by the branch \
             checked out here (`fjo pr view`, `fjo ci`) will ask for the branch or number instead"
        ));
    }
    Ok(())
}

/// The picker. The last entry is `NONE`, which is not padding.
///
/// Without it, a user in a checkout with no Forgejo remote is asked the same unanswerable question
/// on every command. `NONE` is a real answer, the resolver honours it by stopping rather than
/// falling through to scoring, and its error then says "you opted out for this remote" instead of
/// re-listing the same candidates.
fn pick(rt: &Runtime, globals: &GlobalOpts, candidates: &[Candidate]) -> Result<()> {
    let name_it = support::Reach::of(globals).command("repo set-default").operand("OWNER/NAME");
    if !support::can_prompt(rt) {
        return Err(usage(format!(
            "fjo cannot show a picker ({}); name the repository \
             (`{name_it}`), or use --view / --unset",
            support::interact::why_not_asked_rt(rt)
        )));
    }
    if candidates.is_empty() {
        return Err(usage("this checkout has no Git remotes".to_owned()));
    }

    let mut labels: Vec<String> = candidates.iter().map(Candidate::label).collect();
    labels.push("none (disable automatic repository selection)".to_owned());

    let chosen = support::interact::select(
        support::interact::Needed::Value("the repository to use (pass it as `owner/name`)"),
        "Which repository should fjo commands act on?",
        &labels,
    )?;
    if chosen == candidates.len() {
        // On the best-scoring remote, because that is the first one the resolver looks at, and an
        // opt-out the resolver reaches only after scoring would not stop anything.
        save(rt, &candidates[0].remote, RESOLVED_NONE)?;
        support::note(
            rt.term(),
            &format!(
                "recorded {RESOLVED_NONE} on remote {}; fjo will stop guessing here",
                candidates[0].remote
            ),
        );
        return Ok(());
    }
    match candidates[chosen].slug() {
        Some(slug) => record(rt, candidates, slug),
        None => Err(no_repository(&candidates[chosen], rt.host(), &name_it)),
    }
}

fn no_remote_there(
    host: &forgejo_core::config::HostKey,
    candidates: &[Candidate],
    slug: &RepoSlug,
) -> Error {
    let theirs: Vec<String> = candidates
        .iter()
        .filter_map(|c| match &c.on {
            RemoteOn::Another(there) => Some(format!("{} is on {there}", c.remote)),
            RemoteOn::This(_) | RemoteOn::Unsaid(_) => None,
        })
        .collect();
    let each = forgejo_core::error::render::command("COMMAND", Some(host.as_str()), Some(slug));
    usage(format!(
        "no remote of this checkout is on {host} ({}), so {slug} there cannot be its default; add \
         a remote for it, or name it with each command, as in `{each}`",
        theirs.join(", ")
    ))
}

fn no_repository(
    chosen: &Candidate,
    host: &forgejo_core::config::HostKey,
    name_it: &forgejo_core::error::render::Command,
) -> Error {
    usage(format!(
        "remote {} ({}) does not identify a repository on {host}. Run `{name_it}`.",
        chosen.remote,
        redact::typed(&chosen.url)
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn candidate(remote: &str, slug: Option<&str>) -> Candidate {
        Candidate {
            remote: remote.to_owned(),
            url: format!("https://git.example.org/{}", slug.unwrap_or("weird/thing")),
            score: remote_score(remote),
            on: RemoteOn::This(slug.map(|s| s.parse().expect("a slug"))),
            base: slug.map(|s| s.parse().expect("a slug")),
        }
    }

    /// Bug this prevents: the picker printing the password in a remote's URL.
    #[test]
    fn a_candidate_is_named_without_its_password() {
        let url = "https://me:12\"s3cret@git.example.org/weird".to_owned();
        let chosen = Candidate { url, ..candidate("origin", None) };
        let host = forgejo_core::config::HostKey::parse("git.example.org").unwrap();
        let name_it = forgejo_core::error::render::Command::new("repo set-default");
        for said in [chosen.label(), no_repository(&chosen, &host, &name_it).to_string()] {
            assert!(said.contains("@git.example.org/weird") && !said.contains("s3cret"), "{said}");
        }
    }

    /// Bug this prevents: a new default that an older one, on a remote with a better name, still
    /// wins over.
    #[test]
    fn a_new_default_is_the_only_one() {
        use std::{cell::RefCell, rc::Rc, sync::Arc};

        use crate::cmd::support::testing;
        use crate::runtime::testing::watch_git;

        for (argv, saved, removed) in [
            (&["repo", "set-default", "me/fork"][..], "mine", ["origin", "upstream"]),
            (&["repo", "fork", "o/r", "--remote", "--upstream-name", "zz"], "zz", ["upstream", ""]),
        ] {
            let ran: Rc<RefCell<Vec<String>>> = Rc::default();
            let seen = Rc::clone(&ran);
            watch_git(Some(Rc::new(move |_, words| {
                if words[0] == "config" && words.len() == 4 {
                    seen.borrow_mut().push(words[2..].join(" "));
                }
                None
            })));
            let fork = r#"{"id":10,"name":"r","full_name":"me/r","html_url":"https://forge.test/me/r","clone_url":"https://forge.test/me/r.git"}"#;
            let server = testing::on(
                testing::transport(),
                "POST",
                "/api/v1/repos/o/r/forks",
                forgejo_core::http::transport::Canned::json(202, fork),
            );
            let done = testing::run_argv(argv, Arc::new(server), || {
                testing::checkout()
                    .with_remote("upstream", "https://forge.test/them/proj.git")
                    .with_remote("mine", "https://forge.test/me/fork.git")
                    .with_config(&resolved_key("origin"), "x/y")
                    .with_config(&resolved_key("upstream"), RESOLVED_BASE)
            });
            watch_git(None);
            done.unwrap_or_else(|e| panic!("{argv:?}: {e:?}"));
            let removed = removed.iter().filter(|r| !r.is_empty());
            let removed = removed.map(|r| format!("--unset-all {}", resolved_key(r)));
            let wanted: Vec<String> =
                std::iter::once(format!("{} {RESOLVED_BASE}", resolved_key(saved)))
                    .chain(removed)
                    .collect();
            assert_eq!(*ran.borrow(), wanted, "{argv:?}");
        }
    }

    /// Bug this prevents: a picker whose first entry is not the choice the resolver would have made
    /// on its own, which teaches the user a wrong model of how resolution works.
    #[test]
    fn candidates_are_ordered_the_way_the_resolver_walks_remotes() {
        let mut cs = [
            candidate("origin", Some("me/fork")),
            candidate("zzz", Some("other/thing")),
            candidate("upstream", Some("them/proj")),
        ];
        cs.sort_by(|a, b| b.score.cmp(&a.score).then_with(|| a.remote.cmp(&b.remote)));
        assert_eq!(
            cs.iter().map(|c| c.remote.as_str()).collect::<Vec<_>>(),
            ["upstream", "origin", "zzz"]
        );
    }

    /// The label has to say *why* an entry cannot be chosen, or the picker looks broken.
    #[test]
    fn an_unparseable_remote_says_so_in_the_picker() {
        let label = candidate("weird", None).label();
        assert!(label.contains("not a repository URL"), "{label}");
        assert!(label.contains("weird"), "{label}");
    }

    #[test]
    fn a_parseable_remote_is_labelled_by_its_repository() {
        assert_eq!(candidate("upstream", Some("them/proj")).label(), "them/proj  (upstream)");
    }

    /// `--view` and `--unset` and a repository argument are three different requests; accepting two
    /// at once would make one of them silently win.
    #[test]
    fn the_three_modes_are_mutually_exclusive() {
        #[derive(clap::Parser)]
        struct Harness {
            #[command(flatten)]
            args: Args,
        }
        for words in [
            &["fjo", "--view", "--unset"][..],
            &["fjo", "--view", "o/r"][..],
            &["fjo", "--unset", "o/r"][..],
        ] {
            assert!(<Harness as clap::Parser>::try_parse_from(words).is_err(), "{words:?}");
        }
    }
}
