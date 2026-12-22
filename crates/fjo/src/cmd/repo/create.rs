//! `fjo repo create` — the only place three irreversible Forgejo choices can be made.
//!
//! `--mirror-from`, `--object-format` and `--trust-model` are all **creation-time only**:
//! `PATCH /repos/{owner}/{repo}` cannot turn an ordinary repository into a pull mirror, cannot
//! rewrite its object format, and cannot change its trust model. Putting them anywhere else would
//! be offering the user a flag that silently does nothing, so they live here and the module doc
//! says why.
//!
//! Everything else this command does is orchestration: one API call, then up to four `git`
//! invocations for `--source`, `--push` and `--clone`.

use std::path::{Path, PathBuf};

use clap::Args as ClapArgs;
use forgejo_client::Api;
use forgejo_core::Result;
use forgejo_core::context::RemoteOn;
use forgejo_core::context::git::{CloneSpec, PushSpec};
use forgejo_core::http::redact;
use forgejo_core::types::{RepoRef, RepoSlug};
use forgejo_model::{
    CreateRepoOption, CreateRepoOptionTrustModel, GenerateRepoOption, MigrateRepoOptions,
    ObjectFormatName, Repository,
};

use super::protocol::ProtocolArgs;
use crate::args::{DefaultOwner, RepoArg, known_enum};
use crate::cmd::support::resolve::same_name_ci;
use crate::cmd::support::steps::{self, Local, Steps};
use crate::cmd::support::usage;
use crate::cmd::support::{self, Emit};
use crate::runtime::Runtime;

/// The visibility values the interactive picker offers, in the order it offers them.
const VISIBILITY: &[&str] = &["Public", "Private"];

#[derive(Debug, ClapArgs)]
#[command(long_about = "\
Create a repository.

Choose --public or --private, or answer the visibility prompt.
--mirror-from, --object-format, and --trust-model can only be set at creation.

  fjo repo create my-thing --private --add-readme --license MIT
  fjo repo create acme/service --public --clone
  fjo repo create --source . --push --private
  fjo repo create backup --private --mirror-from https://github.com/o/r")]
pub struct Args {
    /// `owner/name`, or a bare name in your own account
    #[arg(value_name = "OWNER/NAME")]
    pub name: Option<RepoArg>,

    /// Anyone can read it
    #[arg(long, conflicts_with = "private")]
    pub public: bool,

    /// Only you and your collaborators can read it
    #[arg(long)]
    pub private: bool,

    /// One-line description
    #[arg(long, value_name = "TEXT")]
    pub description: Option<String>,

    /// Clone the new repository into the current directory
    #[arg(long, conflicts_with = "source")]
    pub clone: bool,

    /// Use this existing local repository as the source, adding a remote for the new one
    #[arg(short = 's', long, value_name = "PATH")]
    pub source: Option<PathBuf>,

    /// Push the source repository's current branch after creating
    #[arg(long, requires = "source")]
    pub push: bool,

    /// Name for the git remote that is added to --source
    #[arg(short = 'r', long, value_name = "NAME", default_value = "origin")]
    pub remote: String,

    #[command(flatten)]
    pub protocol: ProtocolArgs,

    /// Add a README, so the repository is not empty
    #[arg(long, conflicts_with_all = ["source", "mirror_from"])]
    pub add_readme: bool,

    /// Gitignore template(s) to seed, comma-separated (`fjo raw misc list-gitignores-templates`)
    #[arg(long, value_name = "NAME", conflicts_with_all = ["source", "mirror_from"])]
    pub gitignore: Option<String>,

    /// Licence template to seed (`fjo raw misc list-license-templates`)
    #[arg(long, value_name = "NAME", conflicts_with_all = ["source", "mirror_from"])]
    pub license: Option<String>,

    /// Create from a template repository. Spelled `--from-template` because `--template` is the
    /// global Go-template flag
    #[arg(long = "from-template", value_name = "OWNER/NAME", conflicts_with = "mirror_from")]
    pub from_template: Option<RepoRef>,

    /// Create as a pull mirror of this URL. Only possible at creation time — Forgejo cannot
    /// convert an existing repository into a pull mirror
    #[arg(long, value_name = "URL")]
    pub mirror_from: Option<String>,

    /// Git object format. Forgejo-only, and permanent
    #[arg(long, value_name = "FORMAT", value_parser = known_enum::<ObjectFormatName>())]
    pub object_format: Option<ObjectFormatName>,

    /// Signature trust model. Forgejo-only, and permanent
    #[arg(long, value_name = "MODEL", value_parser = known_enum::<CreateRepoOptionTrustModel>())]
    pub trust_model: Option<CreateRepoOptionTrustModel>,

    /// Name of the initial branch
    #[arg(long, value_name = "BRANCH", value_parser = crate::args::ref_name)]
    pub default_branch: Option<String>,
}

pub async fn run(rt: &Runtime, args: &Args, emit: &mut Emit) -> Result<()> {
    let api = support::api(rt);
    if let Some(source) = &args.source {
        // Before the repository exists, so a mistyped directory leaves none behind. Refusing
        // rather than running `git init` ourselves: `git init` in the wrong directory is a mess
        // to undo, and a directory the user believed was a repository not being one is worth
        // knowing about.
        if rt.git_in(source).git_dir()?.is_none() {
            return Err(usage(format!(
                "{} is not a git repository; run `git init` and make a commit there first",
                source.display()
            )));
        }
    }
    let repo = create(rt, &api, args).await?;
    after(rt, args, &repo)?;
    report(emit, &repo)
}

/// Refuse a `--remote` that `source` has already for another repository, which `--push` would push
/// to and which without it would leave the new one with no remote.
fn remote_is_free(rt: &Runtime, source: &Path, remote: &str, new: &RepoSlug) -> Result<()> {
    let git = rt.git_in(source);
    let names_new = |url: &str| matches!(rt.host().url_on(url), RemoteOn::This(Some(there)) if there.same_repo(new));
    let there = git.remotes()?.into_iter().find(|r| r.name == remote);
    let free = match &there {
        Some(there) => there.urls().all(names_new),
        None => !git.remote_exists(remote)?,
    };
    if free {
        return Ok(());
    }
    let is = there.as_ref().and_then(|r| r.urls().find(|url| !names_new(url)));
    let is =
        is.map_or_else(|| "another repository".to_owned(), |url| redact::url(url).into_owned());
    Err(usage(format!(
        "{} has a remote called {remote} already, for {is}, and the new repository is {new}; pass \
         --remote with another name",
        source.display()
    )))
}

/// The one API call, and the interaction that has to happen before it.
async fn create(rt: &Runtime, api: &Api, args: &Args) -> Result<Repository> {
    let (slug, named_owner) = name_for(rt, api, args).await?;
    if let Some(source) = &args.source {
        remote_is_free(rt, source, &args.remote, &slug)?;
    }
    if args.clone {
        let instead = "move it away, run this in another directory, or leave --clone out";
        super::clone::can_land_in(&slug.name, instead)?;
    }
    let private = visibility(rt, args)?;

    if let Some(url) = &args.mirror_from {
        // A pull mirror is `POST /repos/migrate` with `mirror: true`, not `POST /user/repos`.
        // Everything else here would be silently ignored by that endpoint, so the flags that
        // cannot apply are `conflicts_with`ed on the argument instead of dropped quietly.
        let body = MigrateRepoOptions {
            clone_addr: url.clone(),
            repo_name: slug.name.clone(),
            repo_owner: Some(slug.owner.clone()),
            description: args.description.clone(),
            mirror: Some(true),
            private: Some(private),
            ..MigrateRepoOptions::default()
        };
        return api.repo().migrate(&body).await;
    }

    if let Some(template) = &args.from_template {
        let template = rt.host().slug_of(&format!("--from-template {template}"), template)?;
        let body = GenerateRepoOption {
            name: slug.name.clone(),
            owner: slug.owner.clone(),
            description: args.description.clone(),
            default_branch: args.default_branch.clone(),
            private: Some(private),
            // A template that copies nothing is a template nobody wanted; `git_content` is the
            // whole point of the feature and `gh repo create --template` implies it.
            git_content: Some(true),
            labels: Some(true),
            topics: Some(true),
            ..GenerateRepoOption::default()
        };
        return api.repo().generate_repo(&template.owner, &template.name, &body).await;
    }

    let body = repo_option(args, &slug.name, private);
    post(api, named_owner.as_deref(), &body).await
}

/// Create from scratch. The owner decides the endpoint: `POST /user/repos` for your own account,
/// `POST /orgs/{org}/repos` for anyone else's. Asking who we are costs one request and is only
/// paid when an owner was actually named — `fjo repo create thing` never asks.
///
/// Compared ignoring case, as Forgejo compares user names: `Alice` is the account `alice`.
async fn post(api: &Api, named_owner: Option<&str>, body: &CreateRepoOption) -> Result<Repository> {
    if let Some(owner) = named_owner
        && !same_name_ci(owner, &crate::args::user::me(api).await?)
    {
        return api.org().create_org_repo(owner, body).await;
    }
    api.repo().create_current_user_repo(body).await
}

/// The `CreateRepoOption` for a from-scratch repository.
///
/// Split out and `pub(crate)` for its unit test: the `auto_init` coupling below is the kind of
/// thing that is easy to get wrong and impossible to notice, because the repository is created
/// either way — just empty.
pub(crate) fn repo_option(args: &Args, name: &str, private: bool) -> CreateRepoOption {
    // Forgejo only writes a README, a .gitignore or a LICENSE when `auto_init` is set, and it
    // ignores those three fields entirely without it. So asking for any of them implies it;
    // otherwise `--license MIT` would be accepted and produce a repository with no licence.
    let seeded = args.add_readme || args.gitignore.is_some() || args.license.is_some();
    CreateRepoOption {
        name: name.to_owned(),
        description: args.description.clone(),
        private: Some(private),
        auto_init: Some(seeded),
        // The name of the README *template*, not a filename. Forgejo rejects `auto_init` with an
        // empty one.
        readme: seeded.then(|| "Default".to_owned()),
        gitignores: args.gitignore.clone(),
        license: args.license.clone(),
        default_branch: args.default_branch.clone(),
        object_format_name: args.object_format.clone(),
        trust_model: args.trust_model.clone(),
        ..CreateRepoOption::default()
    }
}

/// `--public` / `--private`, or the prompt, or an error naming both flags.
///
/// Deliberately no default. A default of public eventually publishes somebody's private work; a
/// default of private surprises the other half of users. `gh` prompts for exactly this reason and
/// refuses non-interactively, and so do we.
fn visibility(rt: &Runtime, args: &Args) -> Result<bool> {
    if args.private {
        return Ok(true);
    }
    if args.public {
        return Ok(false);
    }
    if !support::can_prompt(rt) {
        return Err(usage(format!(
            "visibility is not guessed, and fjo cannot ask ({}); pass --public or --private",
            support::interact::why_not_asked_rt(rt)
        )));
    }
    let labels: Vec<String> = VISIBILITY.iter().map(|s| (*s).to_owned()).collect();
    Ok(support::interact::select(
        support::interact::Needed::Flag("--public or --private"),
        "Visibility",
        &labels,
    )? == 1)
}

/// The repository to create: the argument, the `--source` directory's name, or a prompt. And its
/// owner, when one was named.
async fn name_for(rt: &Runtime, api: &Api, args: &Args) -> Result<(RepoSlug, Option<String>)> {
    if let Some(arg) = &args.name {
        return named(rt, api, arg).await;
    }
    // `--source .` is the common shape, and `.` has no useful basename, so the *canonical* path
    // is what gets read. Without this the repository would be called ".".
    if let Some(source) = &args.source {
        // Relative to `--cwd`, like every path that names a checkout.
        let source = crate::session::checkout_path(Some(source))
            .map_or_else(|| source.clone(), crate::session::ResolvedPath::into_path_buf);
        let canonical = source.canonicalize().unwrap_or_else(|_| source.clone());
        if let Some(name) = canonical.file_name().and_then(|s| s.to_str()) {
            return Ok((RepoSlug::new(crate::args::user::me(api).await?, name), None));
        }
    }
    if !support::can_prompt(rt) {
        return Err(support::missing("a name (or -s/--source)", "the repository name"));
    }
    let name = support::interact::ask(
        support::interact::Needed::Value("the repository name"),
        "Repository name",
        None,
    )?;
    named(rt, api, &name.parse()?).await
}

/// What `arg` names, on this instance: yours, unless it says whose.
async fn named(rt: &Runtime, api: &Api, arg: &RepoArg) -> Result<(RepoSlug, Option<String>)> {
    let slug = arg.complete(rt.host(), api, DefaultOwner::Me).await?;
    Ok((slug, arg.owner().map(str::to_owned)))
}

/// `--source`, `--push` and `--clone`, in the only order that works.
///
/// The repository exists by now, so what fails says that, and how to do the rest.
fn after(rt: &Runtime, args: &Args, repo: &Repository) -> Result<()> {
    rt.learn_instance_root(repo);
    let remote = args.remote.as_str();
    let url = args.protocol.url_of(rt, repo);
    let url = url.as_str();
    let mut plan: Vec<Local<'_>> = Vec::new();
    if let Some(source) = args.source.as_deref() {
        plan.push(Local {
            doing: format!("add remote {remote}"),
            done: format!("remote {remote} is there"),
            by: steps::git(Some(source), &["remote", "add", remote, url]),
            act: Box::new(move || {
                let git = rt.git_in(source);
                let said = if git.remote_exists(remote)? {
                    format!("remote {remote} already exists; leaving it alone")
                } else {
                    git.remote_add(remote, url)?;
                    format!("added remote {remote} -> {url}")
                };
                support::note(rt.term(), &said);
                Ok(())
            }),
        });
        if args.push {
            plan.push(Local {
                doing: format!("push to {remote}"),
                done: format!("HEAD was pushed to {remote}"),
                by: steps::git(Some(source), &["push", "-u", remote, "HEAD"]),
                // `HEAD` rather than a branch name, so this works on a repository whose initial
                // branch is `master`, `main`, or anything else — and `-u` so the next bare
                // `git push` in that clone knows where to go.
                act: Box::new(move || {
                    let push = PushSpec::new(remote).with_refspec("HEAD").setting_upstream(true);
                    rt.git_in(source).push_or_fail(&push.with_progress()).map(|_| ())
                }),
            });
        }
    }
    if args.clone {
        plan.push(Local {
            doing: "clone it".to_owned(),
            done: "it was cloned".to_owned(),
            by: support::command("repo clone")
                .flags(args.protocol.as_given())
                .operand(&repo.full_name)
                .into(),
            act: Box::new(move || {
                rt.git().clone_repo(&CloneSpec::new(url).into_dir(&repo.name))?;
                Ok(())
            }),
        });
    }
    let mut steps = Steps::default();
    steps.done(format!("{} was created ({})", repo.full_name, repo.html_url));
    steps.take(plan)
}

fn report(emit: &mut Emit, repo: &Repository) -> Result<()> {
    if emit.machine() {
        return emit.json(repo);
    }
    // The URL and nothing else, on stdout: it is the one piece of output a script wants to
    // capture, and `gh repo create` prints the same thing.
    emit.line(&repo.html_url)
}

#[cfg(test)]
mod tests {
    use super::*;
    use clap::Parser;

    #[derive(Parser)]
    struct Harness {
        #[command(flatten)]
        args: Args,
    }

    fn parse(words: &[&str]) -> Args {
        Harness::try_parse_from(words).unwrap_or_else(|e| panic!("{words:?}: {e}")).args
    }

    /// Bug this prevents: `fjo repo create Alice/thing`, signed in as `alice`, going to the
    /// organisation endpoint and failing, because the owner differed from the login only in
    /// case. Forgejo's user names are case-insensitive.
    #[tokio::test]
    async fn your_own_name_in_another_case_creates_in_your_account() {
        use crate::cmd::support::testing;
        let repo = r#"{"id":1,"name":"thing","full_name":"alice/thing"}"#;
        let fake = testing::on(
            testing::transport(),
            "GET",
            "/api/v1/user",
            forgejo_core::http::transport::Canned::json(200, r#"{"id":1,"login":"alice"}"#),
        );
        let fake = testing::on(
            fake,
            "POST",
            "/api/v1/user/repos",
            forgejo_core::http::transport::Canned::json(201, repo),
        );
        let api = testing::api(std::sync::Arc::new(fake));
        let body = repo_option(&parse(&["fjo", "Alice/thing"]), "thing", false);
        let made = post(&api, Some("Alice"), &body).await.expect("created in the account");
        assert_eq!(made.full_name, "alice/thing");
    }

    /// Bug this prevents: `--license MIT` being accepted and producing a repository with no
    /// LICENSE file, because Forgejo ignores `license` unless `auto_init` is also set. The
    /// repository is created either way, so nothing fails — the licence is just missing.
    #[test]
    fn asking_for_a_licence_turns_on_auto_init() {
        let args = parse(&["fjo", "thing", "--private", "--license", "MIT"]);
        let body = repo_option(&args, "thing", true);
        assert_eq!(
            body.auto_init,
            Some(true),
            "license without auto_init is silently dropped by Forgejo"
        );
        assert_eq!(body.license.as_deref(), Some("MIT"));
        assert_eq!(
            body.readme.as_deref(),
            Some("Default"),
            "auto_init with an empty readme template is rejected"
        );

        // ...and a plain create stays empty, which is what `gh repo create` does. The field is
        // *omitted* rather than sent as `""`: an unset flag is not a value, and every
        // `Some(String::new())` in a request body is one more way to overwrite something by
        // accident — the whole point of the `skip_serializing_if` the model already carries.
        let args = parse(&["fjo", "thing", "--private"]);
        let body = repo_option(&args, "thing", true);
        assert_eq!(body.auto_init, Some(false));
        assert_eq!(body.readme, None);
    }

    #[test]
    fn a_gitignore_or_readme_also_turns_on_auto_init() {
        for words in [
            &["fjo", "t", "--public", "--add-readme"][..],
            &["fjo", "t", "--public", "--gitignore", "Rust"][..],
        ] {
            assert_eq!(repo_option(&parse(words), "t", false).auto_init, Some(true), "{words:?}");
        }
    }

    /// The two Forgejo-only permanent choices must reach the wire as the API's own strings.
    #[test]
    fn object_format_and_trust_model_round_trip() {
        let args = parse(&[
            "fjo",
            "t",
            "--public",
            "--object-format",
            "sha256",
            "--trust-model",
            "committer",
        ]);
        let body = repo_option(&args, "t", false);
        let json = serde_json::to_value(&body).expect("serialisable");
        assert_eq!(json["object_format_name"], "sha256");
        assert_eq!(json["trust_model"], "committer");
    }

    /// Bug this prevents: `--mirror-from` quietly co-existing with flags `POST /repos/migrate`
    /// does not implement, so `--license MIT --mirror-from …` looks accepted and does nothing.
    #[test]
    fn mirror_from_refuses_the_flags_it_cannot_honour() {
        for words in [
            &["fjo", "t", "--public", "--mirror-from", "https://x/y", "--license", "MIT"][..],
            &["fjo", "t", "--public", "--mirror-from", "https://x/y", "--add-readme"][..],
            &["fjo", "t", "--public", "--mirror-from", "https://x/y", "--from-template", "a/b"][..],
        ] {
            assert!(Harness::try_parse_from(words).is_err(), "{words:?} should be refused");
        }
    }

    /// `--push` without `--source` has nothing to push, and accepting it would do nothing.
    #[test]
    fn push_requires_a_source() {
        assert!(Harness::try_parse_from(["fjo", "t", "--public", "--push"]).is_err());
    }

    #[test]
    fn public_and_private_are_mutually_exclusive() {
        assert!(Harness::try_parse_from(["fjo", "t", "--public", "--private"]).is_err());
    }

    /// Bug this prevents: a repository's URL sent whole as the name of the new one, and one with
    /// a password in it printed in the refusal of `--from-template`.
    #[test]
    fn a_url_is_the_repository_it_names_on_this_instance() {
        use crate::cmd::support::testing;
        use forgejo_core::http::transport::Canned;

        let run = |argv: &[&str]| {
            let made = r#"{"id":1,"name":"r","full_name":"acme/r"}"#;
            let mut fake = testing::on(
                testing::transport(),
                "GET",
                "/api/v1/user",
                Canned::json(200, r#"{"id":1,"login":"alice"}"#),
            );
            for path in ["user/repos", "orgs/acme/repos", "repos/t/base/generate"] {
                fake =
                    testing::on(fake, "POST", &format!("/api/v1/{path}"), Canned::json(201, made));
            }
            let fake = std::sync::Arc::new(fake);
            let argv = [&["repo", "create", "--private"], argv].concat();
            let done = testing::run_argv(&argv, fake.clone(), testing::checkout);
            let sent: Vec<_> = fake.calls().into_iter().filter(|c| c.method == *"POST").collect();
            (done, sent)
        };

        for name in ["acme/r", "https://me:s3cret@forge.test/acme/r.git", "forge.test/acme/r"] {
            let (done, sent) = run(&[name]);
            done.expect(name);
            assert_eq!(sent[0].path, "/api/v1/orgs/acme/repos", "{name}");
            let body: serde_json::Value = serde_json::from_str(&sent[0].body_str()).unwrap();
            assert_eq!(body["name"], "r", "{name}");
        }
        for template in ["t/base", "https://me:s3cret@forge.test/t/base"] {
            let (done, sent) = run(&["r", "--from-template", template]);
            done.expect(template);
            assert_eq!(sent[0].path, "/api/v1/repos/t/base/generate", "{template}");
        }
        for argv in [
            &["https://me:s3cret@other.test/acme/r"][..],
            &["r", "--from-template", "https://me:s3cret@other.test/t/base"],
        ] {
            let (done, sent) = run(argv);
            let e = done.expect_err("another instance");
            assert_eq!(e.exit_code(), 2, "{e}");
            assert!(e.to_string().contains("--host other.test"), "{e}");
            assert!(!e.to_string().contains("s3cret"), "{e}");
            assert!(sent.is_empty());
        }
        for argv in [
            &["fjo", "https://me:s3cret@forge.test/r"][..],
            &["fjo", "r", "--from-template", "https://me:s3cret@forge.test/base"],
            &["fjo", "r", "--from-template", "base"],
        ] {
            let e = Harness::try_parse_from(argv).map(|_| ()).expect_err("no repository");
            let e = crate::args::Refusal::of_clap(&e).expect("a refused value");
            assert!(!e.to_string().contains("s3cret"), "{e}");
        }
    }
}
