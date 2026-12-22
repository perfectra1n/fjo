//! `fjo repo create` — the only place three irreversible Forgejo choices can be made.
//!
//! `--mirror-from`, `--object-format` and `--trust-model` are all **creation-time only**:
//! `PATCH /repos/{owner}/{repo}` cannot turn an ordinary repository into a pull mirror, cannot
//! rewrite its object format, and cannot change its trust model. Putting them anywhere else would
//! be offering the user a flag that silently does nothing, so they live here and the module doc
//! says why.
//!
//! Everything else this command does is orchestration: one API call that makes the repository,
//! one each for `--team` and a generated repository's `--as-template`, then up to four `git`
//! invocations for `--source`, `--push` and `--clone`. Whatever can be looked up is looked up
//! before the first of them.

use std::path::{Path, PathBuf};

use clap::Args as ClapArgs;
use forgejo_client::Api;
use forgejo_core::context::RemoteOn;
use forgejo_core::context::git::{CloneSpec, GitCtx, PushSpec};
use forgejo_core::http::redact;
use forgejo_core::types::RepoSlug;
use forgejo_core::{ErrorKind, Result};
use forgejo_model::{
    CreateRepoOption, CreateRepoOptionTrustModel, EditRepoOption, GenerateRepoOption,
    MigrateRepoOptionsService, ObjectFormatName, Repository, Team,
};

use super::{
    migrate,
    protocol::{ProtocolArgs, warn_unfindable},
};
use crate::args::{CloneUrl, DefaultOwner, Refusal, RepoArg, known_enum};
use crate::cmd::support::resolve::same_name_ci;
use crate::cmd::support::steps::{self, Local, Steps, Undone};
use crate::cmd::support::usage;
use crate::cmd::support::{self, Compare, Emit, SetEdit};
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
  fjo repo create backup --private --mirror-from https://github.com/o/r
  fjo repo create acme/service --private --team developers --label-set Default
  fjo repo create svc --private --from-template acme/tmpl --no-copy labels --copy webhooks")]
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
    // A pull mirror refuses pushes.
    #[arg(long, requires = "source", conflicts_with = "mirror_from")]
    pub push: bool,

    /// Name for the git remote that is added to --source
    #[arg(short = 'r', long, value_name = "NAME", default_value = "origin")]
    pub remote: String,

    #[command(flatten)]
    pub protocol: ProtocolArgs,

    /// Add a README, so the repository is not empty
    #[arg(long, conflicts_with_all = ["source", "mirror_from", "from_template"])]
    pub add_readme: bool,

    /// Gitignore template(s) to seed, comma-separated (`fjo repo gitignore list`)
    #[arg(long, value_name = "NAME", conflicts_with_all = ["source", "mirror_from", "from_template"])]
    pub gitignore: Option<String>,

    /// Licence template to seed (`fjo repo license list`)
    #[arg(long, value_name = "NAME", conflicts_with_all = ["source", "mirror_from", "from_template"])]
    pub license: Option<String>,

    /// Create from a template repository. Spelled `--from-template` because `--template` is the
    /// global Go-template flag
    #[arg(
        long = "from-template",
        value_name = "OWNER/NAME",
        value_parser = crate::args::with_owner,
        conflicts_with = "mirror_from"
    )]
    pub from_template: Option<RepoArg>,

    /// Create as a pull mirror of this URL. Only possible at creation time — Forgejo cannot
    /// convert an existing repository into a pull mirror
    #[arg(long, value_name = "URL", value_parser = mirror_source)]
    pub mirror_from: Option<CloneUrl>,

    /// Git object format, `sha1` unless --source has the other. Forgejo-only, and permanent
    #[arg(
        long,
        value_name = "FORMAT",
        value_parser = known_enum::<ObjectFormatName>(),
        conflicts_with_all = ["mirror_from", "from_template"]
    )]
    pub object_format: Option<ObjectFormatName>,

    /// Signature trust model. Forgejo-only, and permanent
    #[arg(
        long,
        value_name = "MODEL",
        value_parser = known_enum::<CreateRepoOptionTrustModel>(),
        conflicts_with_all = ["mirror_from", "from_template"]
    )]
    pub trust_model: Option<CreateRepoOptionTrustModel>,

    /// Name of the initial branch
    #[arg(
        long,
        value_name = "BRANCH",
        value_parser = crate::args::ref_name,
        conflicts_with = "mirror_from"
    )]
    pub default_branch: Option<String>,

    /// Seed the issue labels from this label set (`fjo repo label-set list`)
    #[arg(long = "label-set", value_name = "NAME", conflicts_with_all = ["mirror_from", "from_template"])]
    pub label_set: Option<String>,

    /// Give this team of the owning organization access (the owner must be an organization)
    #[arg(long, value_name = "TEAM", conflicts_with = "mirror_from")]
    pub team: Option<String>,

    /// Make the new repository a template. Spelled `--as-template` because `--template` is the
    /// global Go-template flag
    #[arg(long = "as-template", conflicts_with = "mirror_from")]
    pub as_template: bool,

    /// Also copy this from the template (content, labels and topics are copied by default);
    /// repeatable
    // `requires` alone lets --mirror-from in: clap does not ask for a flag that conflicts with
    // one that is there.
    #[arg(
        long = "copy",
        value_name = "ITEM",
        value_enum,
        requires = "from_template",
        conflicts_with = "mirror_from"
    )]
    pub copy: Vec<TemplateItem>,

    /// Do not copy this from the template; repeatable
    #[arg(
        long = "no-copy",
        value_name = "ITEM",
        value_enum,
        requires = "from_template",
        conflicts_with = "mirror_from"
    )]
    pub no_copy: Vec<TemplateItem>,
}

/// What `--from-template` copies into the new repository: one `GenerateRepoOption` switch each.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, clap::ValueEnum)]
pub enum TemplateItem {
    // The files: the default branch's tree (Forgejo's `git_content`).
    Content,
    Labels,
    Topics,
    GitHooks,
    Avatar,
    Webhooks,
    ProtectedBranches,
}

impl TemplateItem {
    /// What `create` copies when neither `--copy` nor `--no-copy` says otherwise: a template that
    /// copies nothing is a template nobody wanted, and `gh repo create --template` copies the
    /// content.
    const DEFAULT: &'static [Self] = &[Self::Content, Self::Labels, Self::Topics];

    /// The word on the command line.
    fn as_str(self) -> &'static str {
        match self {
            Self::Content => "content",
            Self::Labels => "labels",
            Self::Topics => "topics",
            Self::GitHooks => "git-hooks",
            Self::Avatar => "avatar",
            Self::Webhooks => "webhooks",
            Self::ProtectedBranches => "protected-branches",
        }
    }

    /// Ask for this item in `body`. What is not asked for is not copied.
    fn copy_with(self, body: &mut GenerateRepoOption) {
        let field = match self {
            Self::Content => &mut body.git_content,
            Self::Labels => &mut body.labels,
            Self::Topics => &mut body.topics,
            Self::GitHooks => &mut body.git_hooks,
            Self::Avatar => &mut body.avatar,
            Self::Webhooks => &mut body.webhooks,
            Self::ProtectedBranches => &mut body.protected_branch,
        };
        *field = Some(true);
    }
}

impl AsRef<str> for TemplateItem {
    fn as_ref(&self) -> &str {
        self.as_str()
    }
}

impl std::fmt::Display for TemplateItem {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.as_str())
    }
}

/// The checks that need no runtime: a contradictory `--copy`/`--no-copy` pair, a `--push` into a
/// repository the template fills, and a `--team` for a repository that will be yours.
pub(crate) fn check(args: &Args) -> Result<()> {
    copy_switches(args).validate_flags("--copy", "--no-copy", Compare::Exact)?;
    if args.from_template.is_some() {
        let items = template_items(args);
        // Forgejo's own rule (`GenerateRepoOptions.IsValid`), said with the flags that broke it.
        if items.is_empty() {
            return Err(usage(
                "--no-copy leaves nothing to copy from the template; keep at least one item, or \
                 add one with --copy ITEM",
            ));
        }
        // A generated repository starts with a commit of its own, which the local branch does
        // not have, so git could only refuse the push.
        if args.push && items.contains(&TemplateItem::Content) {
            return Err(usage(
                "--push sends your branch into a repository --from-template has already filled, \
                 which git refuses as unrelated history; add --no-copy content, or drop --push",
            ));
        }
    }
    // A bare name is in your own account. One typed at the prompt is looked at once it is known.
    if args.team.is_some() && args.name.as_ref().is_some_and(|name| name.owner().is_none()) {
        return Err(team_needs_an_organization());
    }
    Ok(())
}

fn copy_switches(args: &Args) -> SetEdit<'_, TemplateItem> {
    SetEdit::new(&args.copy, &args.no_copy)
}

/// The items `--from-template` copies: [`TemplateItem::DEFAULT`], edited by `--copy`/`--no-copy`.
fn template_items(args: &Args) -> Vec<TemplateItem> {
    copy_switches(args).apply(TemplateItem::DEFAULT.to_vec(), Compare::Exact)
}

/// `--mirror-from`'s address. Credentials in it are refused as `repo migrate` refuses them, but
/// this command has no flags to carry them: an authenticated pull mirror is `repo migrate`'s job.
fn mirror_source(s: &str) -> std::result::Result<CloneUrl, Refusal> {
    CloneUrl::parse_or(s, || {
        "--mirror-from's address carries credentials, which do not belong in it; drop them, and \
         make a mirror that needs them with `repo migrate` and --mirror, which takes --auth-user \
         and --auth-password-file"
            .to_owned()
    })
}

fn team_needs_an_organization() -> forgejo_core::Error {
    usage("only an organization has teams, so --team needs one as the owner: name it ORG/NAME")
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
    let made = create(rt, &api, args).await?;
    // The repository is there whatever failed after it, so it is printed before the error.
    let (repo, done) = after(rt, &api, args, made).await;
    support::print_and_end(done, || report(emit, &repo))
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

/// A repository just made, and the team that is to be given access to it.
struct Made {
    repo: Repository,
    slug: RepoSlug,
    team: Option<Team>,
    /// Whether it was to be private.
    private: bool,
}

/// The API call that makes the repository, and everything that has to be known, or asked, before
/// it.
async fn create(rt: &Runtime, api: &Api, args: &Args) -> Result<Made> {
    let (slug, named_owner) = name_for(rt, api, args).await?;
    let mut format = args.object_format.clone();
    if let Some(source) = &args.source {
        remote_is_free(rt, source, &args.remote, &slug)?;
        // The new repository is made for this history, and git pushes none across formats.
        let local = checkout_format(rt.git_in(source).as_ref())?;
        if args.push {
            head_can_be_pushed(rt.git_in(source).as_ref(), source)?;
            can_be_pushed(rt, api, args, &local).await?;
        }
        if format.is_none() && local == ObjectFormatName::Sha256 {
            format = Some(local);
        }
    }
    if args.clone {
        let instead = "move it away, run this in another directory, or leave --clone out";
        super::clone::can_land_in(&slug.name, instead)?;
    }
    let template = match &args.from_template {
        Some(template) => {
            Some(template.complete(rt.host_of(template)?, api, DefaultOwner::Me).await?)
        }
        None => None,
    };
    // Only these two depend on whose the repository is.
    let from_scratch = args.mirror_from.is_none() && template.is_none();
    let mine = match &named_owner {
        Some(owner) if from_scratch || args.team.is_some() => {
            // Ignoring case, as Forgejo compares user names: `Alice` is the account `alice`.
            same_name_ci(owner, &crate::args::user::me(api).await?)
        }
        Some(_) => false,
        None => true,
    };
    let team = match &args.team {
        Some(_) if mine => return Err(team_needs_an_organization()),
        Some(name) => Some(support::resolve::team(api, &slug.owner, name).await?),
        None => None,
    };
    let private = visibility(rt, args.public, args.private)?;

    let repo = if let Some(url) = &args.mirror_from {
        // A pull mirror is `POST /repos/migrate` with `mirror: true`, not `POST /user/repos`:
        // `repo migrate --mirror`'s body. Everything else here would be silently ignored by that
        // endpoint, so the flags that cannot apply are `conflicts_with`ed on the argument
        // instead of dropped quietly.
        let opts = migrate::MigrateOpts {
            service: &MigrateRepoOptionsService::Git,
            description: args.description.as_deref(),
            mirror: true,
            interval: None,
            items: migrate::Items::default(),
            lfs: false,
            lfs_endpoint: None,
            auth: &migrate::SourceAuth::None,
        };
        migrate::post(api, &migrate::body(&(&slug).into(), url, private, &opts)).await?
    } else if let Some(template) = template {
        let mut body = GenerateRepoOption {
            name: slug.name.clone(),
            owner: slug.owner.clone(),
            description: args.description.clone(),
            default_branch: args.default_branch.clone(),
            private: Some(private),
            ..GenerateRepoOption::default()
        };
        for item in template_items(args) {
            item.copy_with(&mut body);
        }
        api.repo().generate_repo(&template.owner, &template.name, &body).await?
    } else {
        let mut body = repo_option(args, &slug.name, private);
        body.object_format_name = format;
        post(api, (!mine).then_some(slug.owner.as_str()), &body).await?
    };
    Ok(Made { repo, slug, team, private })
}

/// Create from scratch: `POST /orgs/{org}/repos` for an owner that is not you, and
/// `POST /user/repos` in your own account.
async fn post(api: &Api, org: Option<&str>, body: &CreateRepoOption) -> Result<Repository> {
    match org {
        Some(org) => api.org().create_org_repo(org, body).await,
        None => api.repo().create_current_user_repo(body).await,
    }
}

/// The object format of the checkout `git` runs in, which git records only when it is not sha1.
fn checkout_format(git: &dyn GitCtx) -> Result<ObjectFormatName> {
    let recorded = git.config_get("extensions.objectformat")?;
    Ok(recorded.map_or(ObjectFormatName::Sha1, |f| f.to_ascii_lowercase().as_str().into()))
}

/// Refuse a `--push` of a checkout with nothing to push: no commit yet, or no branch for the
/// commit to go to.
fn head_can_be_pushed(git: &dyn GitCtx, source: &Path) -> Result<()> {
    let missing = if git.current_branch()?.is_none() {
        "is on no branch, so --push has none to push to; switch to one"
    } else if !git.rev_exists("HEAD")? {
        "has no commit for --push to push; make one"
    } else {
        return Ok(());
    };
    Err(usage(format!("{} {missing} first, or drop --push", source.display())))
}

/// Refuse a `--push` of a checkout in `local`'s object format into a repository that will have
/// another: git refuses it, and the format cannot be changed once the repository exists.
async fn can_be_pushed(
    rt: &Runtime,
    api: &Api,
    args: &Args,
    local: &ObjectFormatName,
) -> Result<()> {
    let (there, advice) = match (&args.from_template, &args.object_format) {
        // A generated repository takes its template's format, which only the server knows.
        (Some(template), _) => {
            let slug = template.complete(rt.host_of(template)?, api, DefaultOwner::Me).await?;
            let format = api.repo().get(&slug.owner, &slug.name).await?.object_format_name;
            (format, format!("use a {local} template"))
        }
        (None, Some(format)) => (format.clone(), format!("pass --object-format {local}")),
        (None, None) => return Ok(()),
    };
    // An empty one is the default.
    let there = if there.as_str().is_empty() { ObjectFormatName::Sha1 } else { there };
    if there == *local {
        return Ok(());
    }
    Err(usage(format!(
        "--source is a {local} repository, and git pushes none of it into a {there} one; drop \
         --push, or {advice}"
    )))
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
        issue_labels: args.label_set.clone(),
        template: args.as_template.then_some(true),
    }
}

/// `--public` / `--private`, or the prompt, or an error naming both flags.
///
/// Deliberately no default. A default of public eventually publishes somebody's private work; a
/// default of private surprises the other half of users. `gh` prompts for exactly this reason and
/// refuses non-interactively, and so do we.
///
/// Shared with `repo migrate`, which takes the same pair.
pub(crate) fn visibility(rt: &Runtime, public: bool, private: bool) -> Result<bool> {
    if private {
        return Ok(true);
    }
    if public {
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
        rt.repository_host()?;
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
    let slug = arg.complete(rt.host_of(arg)?, api, DefaultOwner::Me).await?;
    Ok((slug, arg.owner().map(str::to_owned)))
}

/// What is done with the repository once it is there: `--team`, `--as-template` for a generated
/// one, then `--source`, `--push` and `--clone` in the only order that works. The new repository
/// as it is then, and what became of the rest.
///
/// What fails says that the repository exists, and how to do the rest. The first two and the git
/// steps do not need one another, so one that fails does not stop the others.
async fn after(
    rt: &Runtime,
    api: &Api,
    args: &Args,
    Made { mut repo, slug, team, private }: Made,
) -> (Repository, Result<()>) {
    rt.learn_instance_root(&repo);
    let mut steps = Steps::default();
    steps.done(format!("{} was created ({})", repo.full_name, repo.html_url));
    let mut undone: Vec<Undone> =
        super::applied::forced_private(private, &repo).into_iter().collect();
    // A team with access to all of its organization's repositories has it already, and Forgejo
    // answers 422 when it is given twice.
    if let Some(team) = team.filter(|team| !team.includes_all_repositories) {
        match give_access(api, &slug, &team).await {
            Ok(()) => {
                support::note(rt.term(), &format!("gave team {} access", team.name));
                steps.done(format!("team {} was given access", team.name));
            }
            Err(e) => undone.push(Undone {
                doing: format!("give team {} access", team.name),
                why: e,
                by: steps::put_by_api(&slug, "teams", &team.name),
            }),
        }
    }
    // `GenerateRepoOption` has no field for it, so a generated repository is made a template by a
    // request of its own.
    if args.as_template && args.from_template.is_some() {
        let mark = EditRepoOption { template: Some(true), ..EditRepoOption::default() };
        match super::edit::patch_repo(rt, api, &slug, &mark).await {
            Ok(marked) => {
                steps.done("it was made a template");
                repo = marked;
            }
            Err(e) => undone.push(Undone {
                doing: "make it a template".to_owned(),
                why: e,
                by: Some(
                    support::command("repo edit")
                        .operand(&slug.to_string())
                        .flag("--as-template")
                        .into(),
                ),
            }),
        }
    }
    let url = args.protocol.url_of(rt, &repo);
    undone.extend(steps.attempt(local_steps(rt, args, &repo, &url)));
    let done = steps.finish(undone);
    (repo, done)
}

/// Give `team` access to the new repository.
///
/// Forgejo answers 422 for a team that has it already, and a PUT whose answer was lost is sent
/// again: that refusal is then the first one's success. So a refused team is looked up among the
/// repository's, and one that is there has what was asked for.
async fn give_access(api: &Api, slug: &RepoSlug, team: &Team) -> Result<()> {
    let Err(refused) = api.repo().add_team(&slug.owner, &slug.name, &team.name).await else {
        return Ok(());
    };
    if matches!(refused.kind(), ErrorKind::Validation { .. })
        && let Ok(teams) = api.repo().list_teams(&slug.owner, &slug.name).await
        && teams.iter().any(|there| there.id == team.id)
    {
        return Ok(());
    }
    Err(refused)
}

/// `--source`, `--push` and `--clone`, each of which needs the one before. `url` is what the
/// remote gets.
fn local_steps<'a>(
    rt: &'a Runtime,
    args: &'a Args,
    repo: &'a Repository,
    url: &'a str,
) -> Vec<Local<'a>> {
    let remote = args.remote.as_str();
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
                    warn_unfindable(rt, url);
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
                warn_unfindable(rt, url);
                Ok(())
            }),
        });
    }
    plan
}

/// The new repository: its document, or its address on stdout. Shared with `repo migrate`.
pub(crate) fn report(emit: &mut Emit, repo: &Repository) -> Result<()> {
    if emit.machine() {
        return emit.json(repo);
    }
    // The URL and nothing else, on stdout: it is the one piece of output a script wants to
    // capture, and `gh repo create` prints the same thing.
    emit.line(&repo.html_url)
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use clap::Parser;
    use forgejo_core::context::git::FakeGit;
    use forgejo_core::http::FakeTransport;
    use forgejo_core::http::transport::Canned;

    use super::*;
    use crate::cmd::support::testing as t;

    #[derive(Parser)]
    struct Harness {
        #[command(flatten)]
        args: Args,
    }

    fn parse(words: &[&str]) -> Args {
        Harness::try_parse_from(words).unwrap_or_else(|e| panic!("{words:?}: {e}")).args
    }

    const TEAMS: &str = r#"[{"id":9,"name":"devs"},{"id":7,"name":"Dev Team"},{"id":1,"name":"Owners","includes_all_repositories":true}]"#;

    fn made(owner: &str) -> Canned {
        let at = format!("https://forge.test/{owner}/x");
        let repo = serde_json::json!({
            "id": 3, "name": "x", "full_name": format!("{owner}/x"), "owner": {"login": owner},
            "html_url": at, "clone_url": format!("{at}.git"),
        });
        Canned::json(201, repo.to_string())
    }

    /// A server that knows who you are (`me`) and the organization `acme` with its teams, and
    /// answers every create and the template routes.
    fn server() -> FakeTransport {
        let fake = t::on(
            t::transport(),
            "GET",
            "/api/v1/user",
            Canned::json(200, r#"{"id":1,"login":"me"}"#),
        );
        let fake = t::on(fake, "GET", "/api/v1/orgs/acme/teams", t::one_page(TEAMS));
        let fake = t::on(fake, "GET", "/api/v1/orgs/nope/teams", t::one_page("[]"));
        let fake = t::on(fake, "POST", "/api/v1/orgs/acme/repos", made("acme"));
        let fake = t::on(fake, "POST", "/api/v1/orgs/nope/repos", made("nope"));
        let fake = t::on(fake, "PUT", "/api/v1/repos/acme/x/teams/devs", t::empty());
        let fake = t::on(fake, "POST", "/api/v1/user/repos", made("me"));
        let fake = t::on(fake, "POST", "/api/v1/repos/acme/tmpl/generate", made("me"));
        t::on(fake, "PATCH", "/api/v1/repos/me/x", made("me"))
    }

    /// `fjo repo create --private <argv>` against `fake` in the checkout `git`, what it printed
    /// and the server.
    fn created_on(
        fake: FakeTransport,
        git: fn() -> FakeGit,
        argv: &[&str],
    ) -> (Result<()>, String, Arc<FakeTransport>) {
        let fake = Arc::new(fake);
        let words = [&["repo", "create", "--private"], argv].concat();
        let (result, out) = t::run_captured(&words, Arc::clone(&fake), git);
        (result, out, fake)
    }

    fn created(argv: &[&str]) -> (Result<()>, Arc<FakeTransport>) {
        let (result, _, fake) = created_on(server(), t::checkout, argv);
        (result, fake)
    }

    /// The writes among the requests `fake` answered.
    fn writes(fake: &FakeTransport) -> Vec<String> {
        t::requests(fake).into_iter().filter(|r| !r.starts_with("GET ")).collect()
    }

    /// Bug this prevents: `fjo repo create Alice/thing`, signed in as `alice`, going to the
    /// organisation endpoint and failing, because the owner differed from the login only in
    /// case. Forgejo's user names are case-insensitive.
    #[test]
    fn your_own_name_in_another_case_creates_in_your_account() {
        for (name, to) in
            [("Me/x", "user/repos"), ("x", "user/repos"), ("acme/x", "orgs/acme/repos")]
        {
            let (result, fake) = created(&[name]);
            result.unwrap_or_else(|e| panic!("{name}: {e:?}"));
            assert_eq!(writes(&fake), [format!("POST /api/v1/{to}")], "{name}");
        }
    }

    #[test]
    fn a_source_that_is_not_a_checkout_creates_nothing() {
        let (result, _, fake) =
            created_on(server(), FakeGit::not_a_repo, &["x", "--source", "/src/x"]);
        assert_eq!(result.expect_err("refused").exit_code(), 2);
        assert!(t::requests(&fake).is_empty(), "{:?}", t::requests(&fake));
    }

    /// Bug this prevents: a setting the chosen route has no field for (a template's generate
    /// body, a migration's) accepted and dropped, leaving a permanent setting not as asked.
    #[test]
    fn a_setting_the_route_cannot_carry_is_refused() {
        let mirror = ["--mirror-from", "https://h/o/r"];
        let template = ["--from-template", "acme/tmpl"];
        for (route, extra) in [
            (&template, &["--license", "MIT"][..]),
            (&template, &["--gitignore", "Rust"]),
            (&template, &["--add-readme"]),
            (&template, &["--object-format", "sha256"]),
            (&template, &["--trust-model", "committer"]),
            (&template, &["--label-set", "Default"]),
            (&mirror, &["--object-format", "sha256"]),
            (&mirror, &["--trust-model", "committer"]),
            (&mirror, &["--default-branch", "dev"]),
            (&mirror, &["--source", ".", "--push"]),
            (&mirror, &["--label-set", "Default"]),
            (&mirror, &["--team", "devs"]),
            (&mirror, &["--as-template"]),
            (&mirror, &["--copy", "labels"]),
            (&mirror, &["--no-copy", "labels"]),
        ] {
            let words = [&["fjo", "acme/x"], &route[..], extra].concat();
            assert!(Harness::try_parse_from(&words).is_err(), "{words:?} parsed");
        }
    }

    /// Bug this prevents: a create that fills the repository from a template and then pushes
    /// unrelated history into it, failing after the repository exists.
    #[test]
    fn pushing_into_a_template_filled_repository_is_refused_first() {
        let argv = ["x", "--from-template", "acme/tmpl", "--source", "/src/x", "--push"];
        let (result, fake) = created(&argv);
        let e = result.expect_err("refused");
        assert_eq!(e.exit_code(), 2, "{e}");
        assert!(e.to_string().contains("--no-copy content"), "{e}");
        assert!(t::requests(&fake).is_empty(), "{:?}", t::requests(&fake));
    }

    /// Bug this prevents: a permanent repository in one object format made for a checkout in the
    /// other, whose push git then refuses every time.
    #[test]
    fn the_new_repository_has_the_object_format_of_what_is_pushed_to_it() {
        fn sha1() -> FakeGit {
            FakeGit::repo().with_branch("main").with_rev("HEAD")
        }
        fn sha256() -> FakeGit {
            sha1().with_config("extensions.objectformat", "SHA256")
        }
        let format = |git: fn() -> FakeGit, argv: &[&str]| {
            let argv = [&["x", "--source", "/src/x"], argv].concat();
            let (result, _, fake) = created_on(server(), git, &argv);
            result.map(|()| {
                t::body(&fake, "POST", "/api/v1/user/repos")["object_format_name"].clone()
            })
        };
        assert_eq!(format(sha1, &["--push"]).unwrap(), serde_json::Value::Null);
        assert_eq!(format(sha256, &["--push"]).unwrap(), "sha256");
        // Without --push the two need not agree, but the remote is there to be pushed to.
        assert_eq!(format(sha256, &[]).unwrap(), "sha256");
        assert_eq!(format(sha256, &["--object-format", "sha1"]).unwrap(), "sha1");
        let e = format(sha256, &["--push", "--object-format", "sha1"]).unwrap_err();
        assert_eq!(e.exit_code(), 2, "{e}");
        assert!(e.to_string().contains("--object-format sha256"), "{e}");

        // A template's format is the server's to say.
        let argv = [
            "x",
            "--from-template",
            "acme/tmpl",
            "--no-copy",
            "content",
            "--source",
            "/src/x",
            "--push",
        ];
        for (theirs, ok) in [("sha1", false), ("", false), ("sha256", true)] {
            let repo = serde_json::json!({"id": 4, "object_format_name": theirs}).to_string();
            let fake = t::on(server(), "GET", "/api/v1/repos/acme/tmpl", Canned::json(200, repo));
            let (result, _, fake) = created_on(fake, sha256, &argv);
            assert_eq!(result.is_ok(), ok, "{theirs}: {result:?}");
            assert_eq!(writes(&fake).is_empty(), !ok, "{theirs}: {:?}", writes(&fake));
        }
    }

    /// Bug this prevents: `git init && fjo repo create --source . --push` making the repository,
    /// then failing with git's "src refspec HEAD does not match any".
    #[test]
    fn a_checkout_with_nothing_to_push_is_refused_before_anything_is_created() {
        let unborn: fn() -> FakeGit = || FakeGit::repo().with_branch("main");
        let detached: fn() -> FakeGit = || FakeGit::repo().with_rev("HEAD");
        for (git, says) in [(unborn, "no commit"), (detached, "no branch")] {
            let argv = ["x", "--source", "/src/x", "--push"];
            let (result, _, fake) = created_on(server(), git, &argv);
            let e = result.expect_err("refused");
            assert_eq!(e.exit_code(), 2, "{e}");
            assert!(e.to_string().contains(says), "{e}");
            assert!(writes(&fake).is_empty(), "{:?}", writes(&fake));
            // The remote can be added all the same.
            created_on(server(), git, &argv[..3]).0.expect(says);
        }
    }

    #[test]
    fn label_set_is_sent_as_issue_labels() {
        let (result, fake) = created(&["x", "--label-set", "Default"]);
        result.unwrap();
        let body = t::body(&fake, "POST", "/api/v1/user/repos");
        assert_eq!(body["issue_labels"], "Default");
        assert_eq!(body["auto_init"], false, "a label set does not need a first commit");
    }

    #[test]
    fn team_is_granted_after_the_repository_is_created() {
        let (result, fake) = created(&["acme/x", "--team", "DEVS"]);
        result.unwrap();
        assert_eq!(
            t::requests(&fake),
            [
                // Who you are is asked once, for the team check and the endpoint alike.
                "GET /api/v1/user",
                "GET /api/v1/orgs/acme/teams",
                "POST /api/v1/orgs/acme/repos",
                "PUT /api/v1/repos/acme/x/teams/devs",
            ]
        );
    }

    /// Bug this prevents: a create that ends in Forgejo's 422 "team is already added to repo",
    /// for a team that has every repository of its organization.
    #[test]
    fn a_team_that_has_every_repository_is_not_given_one() {
        let (result, fake) = created(&["acme/x", "--team", "owners"]);
        result.unwrap();
        assert_eq!(writes(&fake), ["POST /api/v1/orgs/acme/repos"]);
    }

    /// Bug this prevents: a team reported as not given access because the answer to the first PUT
    /// was lost and the second is told that the team is there. One that is not there stays refused.
    #[test]
    fn a_team_that_has_access_after_a_lost_answer_was_given_it() {
        for (teams, given) in
            [(r#"[{"id":7,"name":"Dev Team"}]"#, true), (r#"[{"id":8,"name":"ops"}]"#, false)]
        {
            // The answer to the PUT sent again: a test's client repeats nothing itself.
            let path = "/api/v1/repos/acme/x/teams/Dev%20Team";
            let again = Canned::json(422, r#"{"message":"team is already added to repo"}"#);
            let fake = t::on(server(), "PUT", path, again);
            let fake = t::on(fake, "GET", "/api/v1/repos/acme/x/teams", Canned::json(200, teams));
            let argv = ["acme/x", "--team", "dev team"];
            let (result, ..) = created_on(fake, t::checkout, &argv);
            match result {
                Ok(()) => assert!(given, "{teams}"),
                Err(e) => {
                    assert!(!given, "{teams}: {e}");
                    let ErrorKind::PartlyDone { failed, .. } = e.kind() else { panic!("{e:?}") };
                    let said = failed[0].1.server_message.as_deref().unwrap_or_default();
                    assert!(said.contains("already added"), "{failed:?}");
                }
            }
        }
    }

    /// Bug this prevents: nothing on standard output for a repository that was made, so that
    /// `URL=$(fjo repo create …)` loses it when a step after it fails.
    #[test]
    fn a_repository_that_was_made_is_printed_when_a_later_step_fails() {
        let team = &["acme/x", "--team", "dev team"][..];
        for (more, out) in
            [(&[][..], "https://forge.test/acme/x\n"), (&["--json", "name"], "{\"name\":\"x\"}\n")]
        {
            let refused = Canned::json(403, r#"{"message":"not allowed"}"#);
            let path = "/api/v1/repos/acme/x/teams/Dev%20Team";
            let fake = t::on(server(), "PUT", path, refused);
            let (result, printed, _) = created_on(fake, t::checkout, &[team, more].concat());
            let e = result.expect_err("the team was refused");
            assert!(matches!(e.kind(), ErrorKind::PartlyDone { .. }), "{e:?}");
            assert_eq!(printed, out);
        }
        // One made private by the instance is no less there.
        let private = r#"{"name":"x","full_name":"me/x","private":true,"html_url":"https://forge.test/me/x"}"#;
        let fake =
            t::on(t::transport(), "GET", "/api/v1/user", Canned::json(200, r#"{"login":"me"}"#));
        let fake = Arc::new(t::on(fake, "POST", "/api/v1/user/repos", Canned::json(201, private)));
        let (result, printed) =
            t::run_captured(&["repo", "create", "x", "--public"], fake, t::checkout);
        assert_eq!(
            (result.unwrap_err().exit_code(), printed.as_str()),
            (1, "https://forge.test/me/x\n")
        );
    }

    /// Bug this prevents: a mistyped team, or an owner that has none, discovered only after the
    /// repository exists.
    #[test]
    fn a_team_that_cannot_be_given_it_is_refused_before_anything_is_created() {
        let (result, fake) = created(&["nope/x", "--team", "devs"]);
        let e = result.unwrap_err();
        assert!(e.to_string().contains("devs"), "{e}");
        assert!(writes(&fake).is_empty(), "{:?}", writes(&fake));
        let (result, fake) = created(&["me/x", "--team", "devs"]);
        let e = result.unwrap_err();
        assert_eq!(e.exit_code(), 2);
        assert!(e.to_string().contains("ORG/NAME"), "{e}");
        assert!(writes(&fake).is_empty(), "{:?}", writes(&fake));
        // A bare name is your own account, refused before any request.
        let (result, fake) = created(&["x", "--team", "devs"]);
        assert_eq!(result.unwrap_err().exit_code(), 2);
        assert!(t::requests(&fake).is_empty());
    }

    /// Bug this prevents: a refused team leaving the repository it was for not cloned, or the
    /// whole of it reported as a failure that made nothing.
    #[test]
    fn a_failed_step_still_runs_the_rest_and_names_its_retry() {
        let refused = Canned::json(403, r#"{"message":"forbidden"}"#);
        let fake = t::on(server(), "PUT", "/api/v1/repos/acme/x/teams/Dev%20Team", refused);
        let argv = ["acme/x", "--team", "dev team", "--clone", "--sudo", "bob"];
        let (result, _, _) = created_on(fake, || FakeGit::repo().with_branch("main"), &argv);
        let e = result.unwrap_err();
        assert_eq!(e.exit_code(), 1, "{e}");
        let ErrorKind::PartlyDone { done, retry, .. } = e.kind() else { panic!("{e:?}") };
        assert!(done.iter().any(|d| d == "it was cloned"), "{done:?}");
        let retry: Vec<String> = retry.iter().map(ToString::to_string).collect();
        assert_eq!(
            retry,
            ["fjo api -X PUT repos/acme/x/teams/Dev%20Team --host forge.test --sudo bob"]
        );
    }

    /// `repo create` has no flags for source credentials, so the refusal points at the command
    /// that has them.
    #[test]
    fn mirror_from_with_credentials_points_at_repo_migrate() {
        for address in ["https://u:hunter2@h/o/r.git", "https://h/o/r.git?token=hunter2"] {
            let e = Harness::try_parse_from(["fjo", "x", "--mirror-from", address])
                .map(|_| ())
                .expect_err("refused");
            let e = crate::args::Refusal::of_clap(&e).expect("a refused value");
            let said = e.to_string();
            assert!(said.contains("`repo migrate`"), "{said}");
            assert!(said.contains("--auth-password-file"), "{said}");
            assert!(!said.contains("hunter2"), "{said}");
        }
    }

    #[test]
    fn as_template_is_part_of_a_create_and_follows_a_generate() {
        let (result, fake) = created(&["x", "--as-template"]);
        result.unwrap();
        assert_eq!(t::body(&fake, "POST", "/api/v1/user/repos")["template"], true);
        assert_eq!(writes(&fake), ["POST /api/v1/user/repos"]);

        let (result, fake) = created(&["x", "--from-template", "acme/tmpl", "--as-template"]);
        result.unwrap();
        let edit = t::body(&fake, "PATCH", "/api/v1/repos/me/x");
        assert_eq!(edit, serde_json::json!({"template": true}));
    }

    /// Bug this prevents: `--no-copy` of the items copied by default read as `copy nothing else`,
    /// or an item sent under another one's field.
    #[test]
    fn copy_switches_edit_the_default_set() {
        let copied = |argv: &[&str]| {
            let argv = [&["x", "--from-template", "acme/tmpl"], argv].concat();
            let (result, fake) = created(&argv);
            result.unwrap_or_else(|e| panic!("{argv:?}: {e}"));
            let body = t::body(&fake, "POST", "/api/v1/repos/acme/tmpl/generate");
            let all = body.as_object().unwrap().clone().into_iter();
            let mut on: Vec<String> =
                all.filter(|(k, v)| k != "private" && *v == true).map(|(k, _)| k).collect();
            on.sort();
            on
        };
        assert_eq!(copied(&[]), ["git_content", "labels", "topics"]);
        assert_eq!(
            copied(&["--no-copy", "topics", "--copy", "webhooks"]),
            ["git_content", "labels", "webhooks"]
        );
        let only = ["--no-copy", "content", "--no-copy", "labels", "--no-copy", "topics", "--copy"];
        for (item, field) in [
            ("git-hooks", "git_hooks"),
            ("avatar", "avatar"),
            ("webhooks", "webhooks"),
            ("protected-branches", "protected_branch"),
        ] {
            assert_eq!(copied(&[&only[..], &[item]].concat()), [field], "{item}");
        }
        for (argv, says) in
            [(&only[..6], "--copy ITEM"), (&["--copy", "labels", "--no-copy", "labels"], "labels")]
        {
            let argv = [&["x", "--from-template", "acme/tmpl"], argv].concat();
            let (result, fake) = created(&argv);
            let e = result.unwrap_err();
            assert_eq!(e.exit_code(), 2);
            assert!(e.to_string().contains(says), "{e}");
            assert!(t::requests(&fake).is_empty());
        }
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
