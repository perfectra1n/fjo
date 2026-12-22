//! `fjo repo clone` — clone, then wire up the remotes a contributor actually needs.
//!
//! `git clone` on its own is one command and needs no wrapper. What earns this its place is the
//! part everybody does by hand afterwards, and half of them get wrong: when the thing you cloned
//! is a **fork**, add an `upstream` remote pointing at the parent and record that `upstream` — not
//! `origin` — is the repository `fjo` commands are about.
//!
//! That last step is the one that matters. Without it `fjo pr create` in a fresh fork clone
//! targets the fork, opening a pull request from a branch to itself; the resolver's remote-name
//! scoring (`upstream` 3, `origin` 1, see `forgejo_core::context`) is what fixes it, and this
//! command is what puts the `upstream` remote there for it to score.

use std::ffi::OsString;
use std::path::{Path, PathBuf};

use clap::Args as ClapArgs;
use forgejo_core::context::git::{CloneSpec, FetchSpec, GitCtx};
use forgejo_core::context::{RESOLVED_BASE, resolved_key};
use forgejo_core::{Result, types::RepoSlug};
use forgejo_model::Repository;

use super::protocol::ProtocolArgs;
use crate::args::{DefaultOwner, RepoArg};
use crate::cmd::support;
use crate::cmd::support::steps::{self, Local, Steps};
use crate::runtime::Runtime;

#[derive(Debug, ClapArgs)]
#[command(long_about = "\
Clone a repository.

Accepts owner/name, a name in your account, or a URL. For forks, adds the parent
as `upstream` and uses it as the default base for pull requests.
Arguments after -- are passed to git clone.

  fjo repo clone forgejo/forgejo
  fjo repo clone my-thing ~/src/my-thing
  fjo repo clone forgejo/forgejo -- --depth 1 --filter=blob:none")]
pub struct Args {
    /// `owner/name`, a bare name in your own account, or a URL
    #[arg(value_name = "REPOSITORY")]
    pub repo: RepoArg,

    /// Directory to clone into. Defaults to the repository name
    #[arg(value_name = "DIRECTORY")]
    pub directory: Option<PathBuf>,

    /// Name for the remote added for a fork's parent
    #[arg(long, value_name = "NAME", default_value = "upstream")]
    pub upstream_name: String,

    #[command(flatten)]
    pub protocol: ProtocolArgs,

    /// Extra arguments for `git clone`
    #[arg(last = true, value_name = "GIT-ARGS")]
    pub git_args: Vec<OsString>,
}

pub async fn run(rt: &Runtime, args: &Args) -> Result<()> {
    let api = support::api(rt);
    let slug = args.repo.complete(rt.host(), &api, DefaultOwner::Me).await?;
    let repo = api.repo().get(&slug.owner, &slug.name).await?;
    clone(rt, args, &slug, &repo)
}

fn clone(rt: &Runtime, args: &Args, slug: &RepoSlug, repo: &Repository) -> Result<()> {
    // The directory is always passed to `git clone` explicitly, even when it is the one git
    // would have chosen anyway. That is what makes the work tree's location *known* rather than
    // guessed: `-- --bare` and `-- --separate-git-dir` move where a clone lands, and wiring
    // remotes into the wrong directory would be worse than not wiring them at all.
    let url = args.protocol.url_of(rt, repo);
    let spec = CloneSpec::new(&url)
        .into_dir(args.directory.clone().unwrap_or_else(|| PathBuf::from(&repo.name)))
        .with_extra(args.git_args.iter().cloned());
    rt.learn_instance_root(repo);
    let dir = rt.git().clone_repo(&spec)?;
    let git = rt.git_in(&dir);

    if !repo.fork {
        return Ok(());
    }
    // `parent` is only populated on a single-repository GET, which is why this command fetches
    // the repository rather than trusting whatever the caller already had.
    let Some(parent) = repo.parent.as_deref() else {
        support::note(rt.term(), &format!("{slug} is a fork, but the API did not name its parent"));
        return Ok(());
    };

    // The clone is there by now, so a step that fails says that, and how to do the rest.
    let mut done = Steps::default();
    done.done(format!("{slug} was cloned into {}", dir.display()));
    let upstream = args.upstream_name.as_str();
    let url = args.protocol.url_of(rt, parent);
    let mut plan: Vec<Local<'_>> = Vec::new();
    if git.remote_exists(upstream)? {
        support::note(rt.term(), &format!("remote {upstream} already exists; leaving it alone"));
    } else {
        plan.push(Local {
            doing: format!("add remote {upstream}"),
            done: format!("remote {upstream} was added"),
            by: steps::git(Some(&dir), &["remote", "add", upstream, &url]),
            act: Box::new(|| add_upstream(rt, git.as_ref(), upstream, &url)),
        });
    }
    // The point of the whole exercise: pull requests belong to the parent.
    plan.push(super::fork::base_is(&dir, upstream, || {
        git.config_set_local(&resolved_key(upstream), RESOLVED_BASE)
    }));
    done.take(plan)?;
    support::note(
        rt.term(),
        &format!(
            "{} added as {upstream}, and set as the base repository for fjo commands",
            parent.full_name
        ),
    );
    Ok(())
}

fn add_upstream(rt: &Runtime, git: &dyn GitCtx, upstream: &str, url: &str) -> Result<()> {
    git.remote_add(upstream, url)?;
    // `--filter=blob:none` style clones do not want a full upstream fetch, and a `git fetch`
    // that fails must not fail the clone: the remote is configured either way, and the next
    // `git fetch upstream` will report the problem in context. Captured rather than shown,
    // because a progress meter followed by "could not fetch" reads as a crash.
    if git.fetch(&FetchSpec::new(upstream).quiet()).is_err() {
        support::note(rt.term(), &format!("could not fetch {upstream}; the remote is configured"));
    }
    Ok(())
}

/// Refuse `dir` as the place of a clone when git would: it is there, and not an empty directory.
/// Asked by a command that makes the repository first.
pub(super) fn can_land_in(dir: &str, instead: &str) -> Result<()> {
    let at = crate::session::checkout_path(Some(Path::new(dir)))
        .map_or_else(|| PathBuf::from(dir), crate::session::ResolvedPath::into_path_buf);
    let free = match std::fs::read_dir(&at) {
        Ok(mut entries) => entries.next().is_none(),
        Err(e) => e.kind() == std::io::ErrorKind::NotFound,
    };
    if free {
        return Ok(());
    }
    Err(support::usage(format!(
        "the clone would go to {}, which is there already and is not an empty directory; {instead}",
        at.display()
    )))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Bug this prevents: `fjo repo clone o/r -- --depth 1` treating `--depth` as one of our own
    /// flags and failing with "unexpected argument".
    #[test]
    fn git_arguments_after_a_double_dash_are_passed_through() {
        #[derive(clap::Parser)]
        struct Harness {
            #[command(flatten)]
            args: Args,
        }
        let h = <Harness as clap::Parser>::try_parse_from([
            "fjo",
            "o/r",
            "dir",
            "--",
            "--depth",
            "1",
            "--filter=blob:none",
        ])
        .expect("parses");
        assert_eq!(h.args.repo.to_string(), "o/r");
        assert_eq!(h.args.directory.as_deref(), Some(std::path::Path::new("dir")));
        assert_eq!(h.args.git_args, ["--depth", "1", "--filter=blob:none"]);
    }
}
