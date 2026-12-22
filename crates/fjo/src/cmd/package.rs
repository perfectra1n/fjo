//! `fjo package` — the package registry.
//!
//! `gh` has no package commands and neither does `tea`, so there is no precedent to copy. Two
//! properties of Forgejo's registry shape everything below, and both are things users get wrong.
//!
//! # A package belongs to an owner, not to a repository
//!
//! The route is `/packages/{owner}/{type}/{name}/{version}`. There is no repository in it. A
//! package may be *linked* to one — `Package.repository` — and the web UI shows it on that
//! repository's page, which is where the misconception comes from, but the link is metadata. Two
//! consequences:
//!
//! * deleting the repository does not delete its packages, and they keep counting against the
//!   owner's quota (see [`crate::cmd::quota`]);
//! * `fjo package list` has to decide *whose* packages to list. It infers the owner from the
//!   repository when there is one, because a checkout of `acme/thing` almost always means "the
//!   packages `acme` publishes" — and says which owner it used, so the inference is never silent.
//!
//! # Packages are immutable
//!
//! There is no PATCH. A published version cannot be edited — not its files, not its metadata, not
//! its description. The only way to change one is to delete it and publish again, usually under a
//! new version, because most registries also refuse to accept a version number they have already
//! seen.
//!
//! So this group deliberately has **no `edit` subcommand**. Offering one that could only ever
//! fail would be worse than not having it: the user would spend the round trip and then read a
//! server error instead of the explanation, which is in `--help` where they will look first.
//!
//! Publishing is likewise absent for every registry but one, and that is *not* an oversight: each
//! of the 23 registry types has its own upload protocol (`cargo publish`, `npm publish`,
//! `docker push`, …) and Forgejo's REST API deliberately does not abstract over them. `fjo` has
//! nothing better to offer than the native tool, so it says so rather than wrapping one of them
//! badly.
//!
//! The exception is the **generic** registry: a plain HTTP `PUT` of a file to
//! `/api/packages/{owner}/generic/{name}/{version}/{file}`, with no native client at all. So
//! `fjo package upload` is that client, and uploads to the generic registry only. The route is
//! outside `/api/v1`, so it goes through `forgejo_core`'s [`RootPath`] and `Client::root_empty`,
//! which keep the host check, error classification and dry-run seam of every other request, and
//! send each `PUT` once, never retried: a registry upload is not idempotent. A failure is read
//! against the version's own listing, where a file with the same size and SHA-256 is this file.

use std::path::PathBuf;

use clap::{Args as ClapArgs, Subcommand};
use forgejo_client::Api;
use forgejo_core::error::render::Command;
use forgejo_core::error::{
    Error, ErrorKind, NotFound, Resource, Result, StepFailure, TargetsPhase,
};
use forgejo_core::http::redact;
use forgejo_core::http::{Body, Method, RootPath, Source};
use forgejo_model::Package;

use crate::args::{PackageType, UserArg, YesArg, open_enum};
use crate::cmd::support::resolve::same_name_ci;
use crate::cmd::support::{self, Emit, FieldTable, Prepared, Shown, Window, usage};
use crate::global::GlobalOpts;
use crate::output::{Table, Term};
use crate::runtime::Runtime;

const PACKAGE_FIELDS: FieldTable = FieldTable::Model(forgejo_client::fields::FIELDS_PACKAGE);
const FILE_FIELDS: FieldTable = FieldTable::Model(forgejo_client::fields::FIELDS_PACKAGE_FILE);

const LONG_ABOUT: &str = "\
Manage package versions.

Packages belong to a user or organization, not to a repository. Linking a package
to a repository does not change its owner. Deleting the linked repository does not
delete the package.

Published packages cannot be edited. Publish new versions with the registry's own
tools, such as cargo publish, npm publish, or docker push. Files of the generic
registry, which has no tool of its own, are uploaded with fjo package upload.

The owner defaults to the current repository's owner, or your account outside a checkout.

  fjo package list
  fjo package list acme --type container
  fjo package list --linked            # only packages linked to this repository
  fjo package view mycrate 1.2.3
  fjo package files mycrate 1.2.3
  fjo package versions mycrate
  fjo package link mycrate thing
  fjo package upload tool 1.0 dist/tool-linux dist/tool-darwin
  fjo package delete mycrate 1.2.3
  fjo package delete mycrate --all";

#[derive(Debug, ClapArgs)]
#[command(long_about = LONG_ABOUT)]
pub struct Args {
    #[command(subcommand)]
    pub command: Cmd,
}

#[derive(Debug, Subcommand)]
pub enum Cmd {
    /// List an owner's packages
    List(ListArgs),
    /// Show one package version
    View(SelectArgs),
    /// A package version's files
    Files(SelectArgs),
    /// List a package's versions
    Versions(PackageArgs),
    /// Link a package to a repository of its owner
    Link(LinkArgs),
    /// Unlink a package from its repository
    Unlink(PackageArgs),
    /// Upload files to a generic package
    Upload(UploadArgs),
    /// Delete a package version, or every version with --all
    Delete(DeleteArgs),
}

#[derive(Debug, ClapArgs)]
#[command(long_about = "\
List packages belonging to a user or organization.

The owner defaults to the current repository's owner, or your account outside a
checkout. The selected owner is reported on stderr.

  fjo package list
  fjo package list acme
  fjo package list --type container
  fjo package list --name mycrate
  fjo package list --linked")]
pub struct ListArgs {
    /// User or organization; inferred from the repository, or you, when omitted
    #[arg(value_name = "OWNER")]
    pub owner: Option<UserArg>,

    /// Only this registry type: cargo, npm, container, generic, …
    #[arg(long, value_name = "TYPE", value_parser = open_enum::<PackageType>(), hide_possible_values = true)]
    pub r#type: Option<PackageType>,

    /// Only packages whose name contains this
    #[arg(long, value_name = "TEXT")]
    pub name: Option<String>,

    /// Only packages linked to the repository you are in
    #[arg(long)]
    pub linked: bool,
}

#[derive(Debug, ClapArgs)]
#[command(long_about = "\
Show a package version.

The type and version are selected automatically when only one matches.
If several match, specify one from the listed candidates.")]
pub struct SelectArgs {
    /// Package name
    #[arg(value_name = "NAME")]
    pub name: String,

    /// Version; inferred when the package has only one
    #[arg(value_name = "VERSION")]
    pub version: Option<String>,

    /// User or organization; inferred as for `list`
    #[arg(long, value_name = "OWNER")]
    pub owner: Option<UserArg>,

    /// Registry type; inferred when unambiguous
    #[arg(long, value_name = "TYPE", value_parser = open_enum::<PackageType>(), hide_possible_values = true)]
    pub r#type: Option<PackageType>,
}

/// A package, every version of it: the name, and whose and which registry's it is.
#[derive(Debug, ClapArgs)]
#[command(long_about = "\
Act on a package as a whole, every version of it.

The type is selected automatically when only one registry has a package of this
name. If several do, pass --type.")]
pub struct PackageArgs {
    /// Package name
    #[arg(value_name = "NAME")]
    pub name: String,

    /// User or organization; inferred as for `list`
    #[arg(long, value_name = "OWNER")]
    pub owner: Option<UserArg>,

    /// Registry type; inferred when unambiguous
    #[arg(long, value_name = "TYPE", value_parser = open_enum::<PackageType>(), hide_possible_values = true)]
    pub r#type: Option<PackageType>,
}

#[derive(Debug, ClapArgs)]
#[command(long_about = "\
Link a package to a repository, so the repository's page lists it.

The repository must belong to the package's owner. Linking changes neither the
package's owner nor what deleting the repository does to it.

  fjo package link mycrate thing
  fjo package link mycrate acme/thing --type cargo")]
pub struct LinkArgs {
    /// Package name
    #[arg(value_name = "NAME")]
    pub name: String,

    /// The repository: NAME (under the package's owner) or OWNER/NAME
    #[arg(value_name = "REPO")]
    pub repo: String,

    /// User or organization; inferred as for `list`
    #[arg(long, value_name = "OWNER")]
    pub owner: Option<UserArg>,

    /// Registry type; inferred when unambiguous
    #[arg(long, value_name = "TYPE", value_parser = open_enum::<PackageType>(), hide_possible_values = true)]
    pub r#type: Option<PackageType>,
}

#[derive(Debug, ClapArgs)]
#[command(long_about = "\
Upload files to a version of a package in the generic registry.

Each file is stored under its base name. A version cannot change once a file is in
it: a name the version already holds with other content is refused before anything
is sent, and one it holds with the same content is skipped as already stored.
Upload a change as a new version instead. Names the generic registry refuses (a
package name beyond letters, digits and -_+., a file name beyond those and
=:;()[]{}~!@#$%^& and spaces, a name or version with leading or trailing space,
or one starting with -)
are refused before any request too.

Other registry types are published with their own tools (cargo publish, npm
publish, docker push). The token needs the write:package scope.

  fjo package upload tool 1.0 dist/tool-linux dist/tool-darwin
  fjo package upload tool 1.0 tool.tar.gz --owner acme")]
pub struct UploadArgs {
    /// Package name
    #[arg(value_name = "NAME")]
    pub name: GenericName,

    /// Version
    #[arg(value_name = "VERSION")]
    pub version: GenericVersion,

    /// Files to upload; each is stored under its base name
    #[arg(required = true, value_name = "FILE")]
    pub files: Vec<PathBuf>,

    /// User or organization; inferred as for `list`
    #[arg(long, value_name = "OWNER")]
    pub owner: Option<UserArg>,
}

#[derive(Debug, ClapArgs)]
#[command(long_about = "\
Delete a package version, or with --all every version of the package. This cannot be undone.

Some registries refuse to reuse deleted version numbers. Check before deleting
if you intend to publish a replacement. Deletion reduces the owner's storage usage.")]
pub struct DeleteArgs {
    /// Package name
    #[arg(value_name = "NAME")]
    pub name: String,

    /// Version; inferred when the package has only one
    #[arg(value_name = "VERSION")]
    pub version: Option<String>,

    /// Delete every version of the package
    #[arg(long, conflicts_with = "version")]
    pub all: bool,

    /// User or organization; inferred as for `list`
    #[arg(long, value_name = "OWNER")]
    pub owner: Option<UserArg>,

    /// Registry type; inferred when unambiguous
    #[arg(long, value_name = "TYPE", value_parser = open_enum::<PackageType>(), hide_possible_values = true)]
    pub r#type: Option<PackageType>,

    #[command(flatten)]
    pub yes: YesArg,
}

impl Cmd {
    fn fields(&self) -> FieldTable {
        match self {
            Self::List(_) | Self::View(_) | Self::Versions(_) => PACKAGE_FIELDS,
            Self::Files(_) => FILE_FIELDS,
            Self::Upload(_) => FieldTable::Prose("`package upload` prints the version's address"),
            Self::Link(_) | Self::Unlink(_) | Self::Delete(_) => FieldTable::REPORTS,
        }
    }
}

pub fn run(globals: &GlobalOpts, args: &Args) -> Result<()> {
    let Prepared::Ready(emit) = Emit::prepare(globals, args.command.fields())? else {
        return Ok(());
    };
    // Checked before the runtime, so a typo in a path is a usage error before any credential.
    let uploads = match &args.command {
        Cmd::Upload(a) => {
            // Refused before any request (the client refuses each registry write too): Forgejo
            // reads `Sudo` only on /api/v1, so the upload would be the token owner's, and a
            // partial run under --sudo would print a retry that fails the same way.
            if let Some(user) = &globals.sudo {
                return Err(usage(format!(
                    "package upload does not take --sudo: Forgejo's package registry acts as the \
                     token's own user, not {}; run it with their own token instead",
                    user
                )));
            }
            upload_files(&a.files)?
        }
        Cmd::List(_)
        | Cmd::View(_)
        | Cmd::Files(_)
        | Cmd::Versions(_)
        | Cmd::Link(_)
        | Cmd::Unlink(_)
        | Cmd::Delete(_) => Vec::new(),
    };
    support::in_runtime(globals, emit, async |rt, emit| {
        let api = support::api(rt);
        match &args.command {
            Cmd::List(a) => list(rt, &api, globals, a, emit).await,
            Cmd::View(a) => view(rt, &api, globals, a, emit).await,
            Cmd::Files(a) => files(rt, &api, globals, a, emit).await,
            Cmd::Versions(a) => versions(rt, &api, globals, a, emit).await,
            Cmd::Link(a) => link(rt, &api, globals, a).await,
            Cmd::Unlink(a) => unlink(rt, &api, globals, a).await,
            Cmd::Upload(a) => upload(rt, &api, globals, a, &uploads, emit).await,
            Cmd::Delete(a) => delete(rt, &api, globals, a).await,
        }
    })
}

// -------------------------------------------------------------------------------------- list

async fn list(
    rt: &Runtime,
    api: &Api,
    globals: &GlobalOpts,
    args: &ListArgs,
    emit: &mut Emit,
) -> Result<()> {
    let owner = owner_for(rt, api, globals, args.owner.as_ref(), Purpose::List).await?;
    if let Some(t) = &args.r#type {
        warn_unknown_type(rt, t);
    }
    let window = Window::new(globals);
    // `--linked` is applied here, so the window has to come after it.
    let scan = if args.linked { Window::ALL } else { window };
    let kind = args.r#type.as_ref().map(PackageType::as_str);
    let mut packages = fetch(api, scan, &owner, kind, args.name.as_deref())
        .await
        .map_err(|e| explain(e, &owner))?;

    if args.linked {
        // The API has no "linked to this repository" filter, so it is applied here. Named
        // `--linked` rather than `--repo` because `-R/--repo` is a global with a different job.
        let slug = &rt.repo(globals)?.slug;
        packages.retain(|p| p.repository.as_ref().is_some_and(|r| slug.is_full_name(&r.full_name)));
        window.apply_vec(&mut packages);
    }

    let shown = Shown::counted("packages")
        .when_empty(nothing(&support::Reach::of(globals), &owner, args))
        .window(window);
    emit.list(&packages, shown, |t| fill_list(t, &packages))
}

/// The `list` table.
pub(crate) fn fill_list(t: &mut Table, packages: &[Package]) {
    t.headers(["NAME", "VERSION", "TYPE", "LINKED REPO", "CREATED"]);
    for p in packages {
        t.row([
            p.name.clone(),
            support::render::dash(&p.version),
            support::render::dash(&p.r#type),
            support::render::dash(
                &p.repository.as_ref().map(|r| r.full_name.clone()).unwrap_or_default(),
            ),
            support::render::when(p.created_at),
        ]);
    }
}

fn nothing(reach: &support::Reach<'_>, owner: &str, args: &ListArgs) -> String {
    let mut filters: Vec<String> = Vec::new();
    if let Some(t) = &args.r#type {
        filters.push(format!("type {t}"));
    }
    if let Some(n) = &args.name {
        filters.push(format!("name containing {:?}", redact::name(n)));
    }
    if args.linked {
        filters.push("linked to this repository".to_owned());
    }
    let suffix = if filters.is_empty() {
        String::new()
    } else {
        format!(" matching {}", filters.join(" and "))
    };
    format!(
        "{owner} has no packages{suffix}. Publish with the registry's own tool, such as cargo publish, npm publish, or docker push, or upload to the generic registry with {}.",
        // `upload` refuses --sudo, so the command it names leaves it out.
        reach.without_sudo("package upload")
    )
}

// ---------------------------------------------------------------------------- view / files

async fn view(
    rt: &Runtime,
    api: &Api,
    globals: &GlobalOpts,
    args: &SelectArgs,
    emit: &mut Emit,
) -> Result<()> {
    let owner = owner_for(rt, api, globals, args.owner.as_ref(), Purpose::Read).await?;
    let reach = &support::Reach::of(globals);
    let found = resolve(
        api,
        Verb::View,
        reach,
        &owner,
        &args.name,
        args.version.as_deref(),
        args.r#type.as_ref().map(PackageType::as_str),
    )
    .await?;

    emit.one_text(&found, |term| render_view(term, reach, &found))
}

/// The `view` detail.
///
/// The immutability note is printed every time rather than only on an attempted change, because
/// "how do I edit this" is the next question and the answer — you cannot — is not the one people
/// expect from a registry.
pub(crate) fn render_view(term: &Term, reach: &support::Reach<'_>, p: &Package) -> String {
    // `let _ =` throughout: `fmt::Write` on a `String` cannot fail.
    use std::fmt::Write as _;
    let mut o = String::new();
    let repo = p.repository.as_ref().map(|r| r.full_name.as_str()).unwrap_or("");
    if !term.tty {
        let _ = writeln!(o, "{}\t{}\t{}\t{}\t{}", p.name, p.version, p.r#type, repo, p.html_url);
        return o;
    }
    let _ = writeln!(o, "{} {}", p.name, p.version);
    let _ = writeln!(o);
    let _ = writeln!(o, "type      {}", support::render::dash(&p.r#type));
    let _ = writeln!(
        o,
        "owner     {}",
        support::render::dash(p.owner.as_ref().map(|u| u.login.as_str()).unwrap_or(""))
    );
    let _ = writeln!(
        o,
        "creator   {}",
        support::render::dash(p.creator.as_ref().map(|u| u.login.as_str()).unwrap_or(""))
    );
    let _ = writeln!(o, "linked to {}", support::render::dash(repo));
    let _ = writeln!(o, "created   {}", support::render::when(p.created_at));
    let _ = writeln!(o, "url       {}", support::render::dash(&p.html_url));
    let _ = writeln!(o);
    let owner = p.owner.as_ref().map(|u| u.login.as_str());
    let _ = writeln!(
        o,
        "This version cannot be edited. Publish a new version to make changes.\n\
         List its files with `{}`.",
        package_command(reach, "files", owner, p)
    );
    o
}

/// `fjo package <verb> NAME VERSION [--owner O] --type T` for `p`, through the shared builder:
/// on the instance this command ran against, with each value quoted, and with `--` before a name
/// that starts with `-`.
fn package_command(
    reach: &support::Reach<'_>,
    verb: &str,
    owner: Option<&str>,
    p: &Package,
) -> String {
    let cmd = reach.command(&format!("package {verb}")).operand(&p.name).operand(&p.version);
    let cmd = match owner.filter(|o| !o.is_empty()) {
        Some(owner) => cmd.flag_value("--owner", owner),
        None => cmd,
    };
    cmd.flag_value("--type", &p.r#type).to_string()
}

async fn files(
    rt: &Runtime,
    api: &Api,
    globals: &GlobalOpts,
    args: &SelectArgs,
    emit: &mut Emit,
) -> Result<()> {
    let owner = owner_for(rt, api, globals, args.owner.as_ref(), Purpose::Read).await?;
    let reach = &support::Reach::of(globals);
    let found = resolve(
        api,
        Verb::Files,
        reach,
        &owner,
        &args.name,
        args.version.as_deref(),
        args.r#type.as_ref().map(PackageType::as_str),
    )
    .await?;
    let mut files = api
        .package()
        .list_package_files(&owner, &found.r#type, &found.name, &found.version)
        .await
        .map_err(|e| explain(e, &owner))?;
    // A version's files arrive whole.
    let (window, all) = (Window::whole(globals), files.len() as u64);
    window.apply_vec(&mut files);

    let shown = Shown::counted("files")
        .total(Some(all))
        .when_empty(format!("{} {} has no files recorded", found.name, found.version))
        .window(window);
    emit.list(&files, shown, |t| fill_files(t, &files))?;
    if emit.machine() || files.is_empty() {
        return Ok(());
    }
    let total: i64 = files.iter().map(|f| f.size).sum();
    emit.done(&format!(
        "{} of quota usage. Check `{}`.",
        crate::args::bytes::human(total),
        support::Reach::of(globals).command("quota status")
    ));
    Ok(())
}

/// The `files` table.
pub(crate) fn fill_files(t: &mut Table, files: &[forgejo_model::PackageFile]) {
    t.headers(["NAME", "SIZE", "SHA256"]);
    for f in files {
        t.row([
            f.name.clone(),
            crate::args::bytes::human(f.size),
            // Twelve characters: enough to recognise, short enough not to eat the terminal. The
            // full digest is one `--json sha256` away.
            f.sha256.chars().take(12).collect::<String>(),
        ]);
    }
}

// -------------------------------------------------------------------------- versions / links

/// A package's versions: Forgejo has no route for them, but its listing of an owner's packages is
/// one of versions, so they are picked out of that ([`whole`]).
async fn versions(
    rt: &Runtime,
    api: &Api,
    globals: &GlobalOpts,
    args: &PackageArgs,
    emit: &mut Emit,
) -> Result<()> {
    let owner = owner_for(rt, api, globals, args.owner.as_ref(), Purpose::Read).await?;
    let reach = support::Reach::of(globals);
    let cmd = reach.command("package versions").operand(&args.name);
    let again = Again { reach: &reach, cmd, purpose: Purpose::Read };
    let found = whole(api, &owner, &args.name, args.r#type.as_ref(), &again).await?;
    // The name and type are matched here, so the window has to come after that.
    let fetched = Window::new(globals).of_whole(found.versions);
    let shown = fetched.counted("versions");
    emit.list(&fetched.items, shown, |t| fill_versions(t, &fetched.items))
}

/// The `versions` table.
pub(crate) fn fill_versions(t: &mut Table, versions: &[Package]) {
    t.headers(["VERSION", "CREATED", "CREATOR"]);
    for p in versions {
        t.row([
            p.version.clone(),
            support::render::when(p.created_at),
            support::render::dash(p.creator.as_ref().map(|u| u.login.as_str()).unwrap_or("")),
        ]);
    }
}

async fn link(rt: &Runtime, api: &Api, globals: &GlobalOpts, args: &LinkArgs) -> Result<()> {
    let owner = owner_for(rt, api, globals, args.owner.as_ref(), Purpose::Write).await?;
    let repo = link_target(&owner, &args.repo)?;
    let reach = &support::Reach::of(globals);
    let package = whole(
        api,
        &owner,
        &args.name,
        args.r#type.as_ref(),
        &Again {
            reach,
            cmd: reach.command("package link").operand(&args.name).operand(&args.repo),
            purpose: Purpose::Write,
        },
    )
    .await?;
    let shown = &package.name;
    let wanted = format!("{owner}/{repo}");
    match package.linked_to() {
        Some(current) if current.eq_ignore_ascii_case(&wanted) => {
            support::note(rt.term(), &format!("{shown} is already linked to {}", current));
            return Ok(());
        }
        Some(current) => {
            return Err(usage(format!(
                "{shown} is already linked to {}; unlink it first with `{}`",
                current,
                package.again(reach.command("package unlink"), &owner)
            )));
        }
        None => {}
    }
    api.package().link_package(&owner, &package.r#type, &package.name, repo).await.map_err(
        |e| {
            if forgejo_core::dry_run::withheld(&e) {
                e
            } else if e.is_not_found() {
                e.with_hint(format!(
                    "{owner} has no repository {repo:?}, or the package {shown} is gone. List the \
                     repositories with `{}`.",
                    reach.command("repo list").operand(&owner)
                ))
            } else if e.ctx.status == Some(400) {
                // No version showed a link, yet Forgejo refuses a package that has one: it is
                // linked to a repository the caller cannot see.
                e.with_hint(format!(
                    "{shown} is already linked to a repository of {owner} you cannot access; \
                     someone with write access to it (an owner of {owner}, or a site \
                     administrator) can unlink it with `{}`",
                    package.again(reach.for_another("package unlink"), &owner)
                ))
            } else {
                e
            }
        },
    )?;
    support::note(rt.term(), &format!("Linked {shown} to {wanted}"));
    Ok(())
}

async fn unlink(rt: &Runtime, api: &Api, globals: &GlobalOpts, args: &PackageArgs) -> Result<()> {
    let owner = owner_for(rt, api, globals, args.owner.as_ref(), Purpose::Write).await?;
    let reach = &support::Reach::of(globals);
    let package = whole(
        api,
        &owner,
        &args.name,
        args.r#type.as_ref(),
        &Again {
            reach,
            cmd: reach.command("package unlink").operand(&args.name),
            purpose: Purpose::Write,
        },
    )
    .await?;
    // Sent even when no version shows a link: Forgejo leaves the repository out of a package it
    // links to one the caller cannot see, so "no link shown" is not "not linked". Forgejo refuses
    // to unlink a package with no link, which, when none was shown, is the answer: a 400 in its own
    // words, since a proxy that cannot take the address answers one too.
    let current = package.linked_to().map(str::to_owned);
    let shown = &package.name;
    match api.package().unlink_package(&owner, &package.r#type, &package.name).await {
        Ok(()) => {}
        Err(e) if current.is_none() && refused_as_unlinked(&e) => {
            support::note(rt.term(), &format!("{shown} is not linked to a repository"));
            return Ok(());
        }
        // Refused on a link no version showed: to a repository the caller cannot access.
        Err(e) if current.is_none() && e.ctx.status == Some(403) => {
            return Err(e.with_hint(format!(
                "{shown} is linked to a repository of {owner} you cannot access; someone with \
                 write access to it (an owner of {owner}, or a site administrator) can unlink it \
                 with `{}`",
                package.again(reach.for_another("package unlink"), &owner)
            )));
        }
        Err(e) => return Err(e),
    }
    support::note(
        rt.term(),
        &match current {
            Some(repo) => format!("Unlinked {shown} from {repo}"),
            None => format!("Unlinked {shown} (it showed no repository you can see)"),
        },
    );
    Ok(())
}

/// Forgejo's refusal to unlink a package that has no link (`util.ErrInvalidArgument`, which its
/// route answers for nothing else).
fn refused_as_unlinked(e: &Error) -> bool {
    e.ctx.status == Some(400)
        && e.kind().server_message().is_some_and(|said| said.contains("invalid argument"))
}

/// The repository name `link` sends: `NAME`, or `OWNER/NAME` whose owner is the package's.
///
/// Forgejo links a package only to a repository of the same owner, and the route carries only the
/// repository's name, so a different owner would silently be read as the package owner's
/// repository of that name. Refused before any request instead.
fn link_target<'a>(owner: &str, given: &'a str) -> Result<&'a str> {
    let name = match given.split_once('/') {
        Some((repo_owner, name)) if repo_owner.is_empty() || name.is_empty() => {
            return Err(usage(format!("{given:?} is not a repository; pass NAME or OWNER/NAME")));
        }
        None => given,
        Some((repo_owner, name)) if repo_owner.eq_ignore_ascii_case(owner) => name,
        Some((repo_owner, _)) => {
            return Err(usage(format!(
                "a package can only be linked to a repository of its own owner ({owner}), not \
                 {repo_owner}'s; pass the repository as NAME or {owner}/NAME"
            )));
        }
    };
    if name.is_empty() || name.contains('/') {
        return Err(usage(format!("{given:?} is not a repository; pass NAME or OWNER/NAME")));
    }
    Ok(name)
}

// ------------------------------------------------------------------------------------ delete

async fn delete(rt: &Runtime, api: &Api, globals: &GlobalOpts, args: &DeleteArgs) -> Result<()> {
    let owner = owner_for(rt, api, globals, args.owner.as_ref(), Purpose::Write).await?;
    if args.all {
        return delete_all(rt, api, &owner, &support::Reach::of(globals), args).await;
    }
    let reach = &support::Reach::of(globals);
    let found = resolve(
        api,
        Verb::Delete,
        reach,
        &owner,
        &args.name,
        args.version.as_deref(),
        args.r#type.as_ref().map(PackageType::as_str),
    )
    .await?;
    support::confirm(
        args.yes,
        support::Action::Question(&format!(
            "Delete {} {} ({}) from {owner}? Most registries will refuse to accept that version \
             number again.",
            found.name, found.version, found.r#type
        )),
    )?;
    api.package()
        .delete_package(&owner, &found.r#type, &found.name, &found.version)
        .await
        .map_err(|e| explain(e, &owner))?;
    support::note(rt.term(), &format!("Deleted {} {} from {owner}", found.name, found.version));
    Ok(())
}

/// `delete --all`: Forgejo deletes one version at a time, so some can be gone when one fails. The
/// error then names each version deleted, and the command that deletes the rest is this one again:
/// it reads what is left. A version that is not there any more is what was asked for, but a 404
/// says so only once a new listing leaves it out: a reverse proxy that refuses the address answers
/// one too, with nothing deleted.
///
/// Confirmed by typing `owner/name`, as `repo delete` is, because there is no undo, a `y` is typed
/// by reflex, and the owner may not be the one the reader had in mind.
async fn delete_all(
    rt: &Runtime,
    api: &Api,
    owner: &str,
    reach: &support::Reach<'_>,
    args: &DeleteArgs,
) -> Result<()> {
    let again = Again {
        reach,
        cmd: reach.command("package delete").operand(&args.name).flag("--all"),
        purpose: Purpose::Write,
    };
    let package = whole(api, owner, &args.name, args.r#type.as_ref(), &again).await?;
    let (name, kind) = (&package.name, &package.r#type);
    let versions: Vec<String> = package.versions.iter().map(|v| v.version.clone()).collect();
    let all = format!(
        "all {} version{} of {name} ({kind}) from {owner}",
        versions.len(),
        support::page::plural_s(versions.len() as u64)
    );
    if !args.yes.given() && !crate::session::previews_writes() && support::may_prompt() {
        support::note(rt.term(), &format!("This deletes {all}, with no undo."));
    }
    let expected = format!("{owner}/{name}");
    support::interact::confirm_typed(
        args.yes,
        &expected,
        format!(
            "deleting {all} cannot be undone, and fjo cannot ask you to type {expected} to \
             confirm ({}); pass --yes",
            support::interact::why_not_asked(None)
        ),
    )?;
    let mut steps = support::steps::Steps::default();
    let mut failed: Vec<(String, Error)> = Vec::new();
    let mut gone: Vec<(&String, Error)> = Vec::new();
    let mut withheld = None;
    let mut left = versions.iter();
    for version in left.by_ref() {
        match api.package().delete_package(owner, kind, name, version).await {
            Ok(()) => {
                support::note(rt.term(), &format!("Deleted {name} {version} from {owner}"));
                steps.done(format!("{name} {version} was deleted"));
            }
            Err(e) if e.not_found() == Some(NotFound::Object) => gone.push((version, e)),
            // A dry run withholds each delete; carry on so the report lists every one.
            Err(e) if forgejo_core::dry_run::withheld(&e) => {
                withheld.get_or_insert(e);
            }
            Err(e) => {
                let stop = e.stops_a_batch();
                failed.push((format!("delete {name} {version}"), not_deleted(e, name)));
                if stop {
                    break;
                }
            }
        }
    }
    if !gone.is_empty() {
        match fetch(api, Window::ALL, owner, Some(kind), Some(name)).await {
            Ok(rows) => {
                for (version, e) in gone {
                    if rows.iter().any(|p| p.name == *name && p.version == *version) {
                        failed.push((format!("delete {name} {version}"), not_deleted(e, name)));
                    } else {
                        support::note(rt.term(), &format!("{name} {version} was already gone"));
                        steps.done(format!("{name} {version} was already gone"));
                    }
                }
            }
            Err(e) => {
                let versions: Vec<&str> = gone.iter().map(|(v, _)| v.as_str()).collect();
                failed.push((format!("check that {name} {} is gone", versions.join(", ")), e));
            }
        }
    }
    if failed.is_empty() {
        return withheld.map_or(Ok(()), Err);
    }
    let untried: Vec<&str> = left.map(String::as_str).collect();
    if !untried.is_empty() {
        support::warn(&format!("not tried: {name} {}", untried.join(", ")));
    }
    let retry = package.again(reach.command("package delete"), owner).flag("--all");
    let retry = if args.yes.given() { retry.flag("--yes") } else { retry };
    Err(steps.several(failed, [retry.clone().into()]).unwrap_or_else(|mut failed| {
        match failed.pop() {
            Some((_, only)) if failed.is_empty() => only,
            last => Error::new(ErrorKind::TargetsFailed {
                phase: TargetsPhase::Act,
                failed: failed
                    .into_iter()
                    .chain(last)
                    .map(|(step, e)| (step, StepFailure::from(&e)))
                    .collect(),
                total: versions.len(),
                retry: Some(retry),
            }),
        }
    }))
}

/// A failure to delete a version Forgejo lists: a 404 is then not about the version.
fn not_deleted(e: Error, name: &str) -> Error {
    if !e.is_not_found() {
        return e;
    }
    let slash = if name.contains('/') { ", here for the `/` in the name, sent as %2F" } else { "" };
    e.with_hint(format!(
        "Forgejo lists this version, so the 404 is not about it: a reverse proxy in front of \
         Forgejo may refuse the address{slash}"
    ))
}

// ------------------------------------------------------------------------------------ upload

/// A package name the generic registry accepts: ASCII letters, digits and `-_+.`, not `..`, and a
/// single character only when it is a letter or digit (Forgejo's `isValidPackageName`). Checked at
/// the command line, so a name the registry would refuse never starts an upload.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GenericName(String);

impl GenericName {
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl std::str::FromStr for GenericName {
    type Err = crate::args::Refusal;

    fn from_str(s: &str) -> std::result::Result<Self, Self::Err> {
        let word = |c: char| c.is_ascii_alphanumeric() || "-_+.".contains(c);
        let lone_symbol = s.chars().count() == 1 && !s.chars().all(|c| c.is_ascii_alphanumeric());
        if s.is_empty() || !s.chars().all(word) || s == ".." || lone_symbol {
            return Err(crate::args::Refusal::new(format!(
                "{s:?} is not a name the generic registry accepts: use ASCII letters, digits and \
                 -_+. (a one-character name must be a letter or digit)"
            )));
        }
        // The registry would take it, but every command fjo prints naming it would be read as a
        // flag.
        if s.starts_with('-') {
            return Err(crate::args::Refusal::new(format!(
                "{s:?} starts with '-', which every command naming it would read as a flag; \
                 start it with a letter, digit or '_'"
            )));
        }
        Ok(Self(s.to_owned()))
    }
}

/// A version the generic registry accepts: not empty, `.` or `..`, with no `/` and no leading or
/// trailing space (one path segment, as the registry's route takes it).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GenericVersion(String);

impl GenericVersion {
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl std::str::FromStr for GenericVersion {
    type Err = crate::args::Refusal;

    fn from_str(s: &str) -> std::result::Result<Self, Self::Err> {
        if s.is_empty()
            || s.trim() != s
            || forgejo_core::http::encode::refuse_dots(s).is_err()
            || s.contains('/')
            || s.starts_with('-')
        {
            return Err(crate::args::Refusal::new(format!(
                "{s:?} is not a version fjo can upload: it must not be empty, `.` or `..`, hold a \
                 `/`, start with `-` (every command naming it would read it as a flag), or start \
                 or end with a space"
            )));
        }
        Ok(Self(s.to_owned()))
    }
}

/// Whether the generic registry stores a file under `name` (Forgejo's `isValidFileName`): ASCII
/// letters, digits, `_`, spaces and `-+=:;.()[]{}~!@#$%^&`, no leading or trailing space, and
/// not `.` or `..`.
fn generic_file_name_ok(name: &str) -> bool {
    let allowed = |c: char| c.is_ascii_alphanumeric() || "-_+=:;.()[]{}~!@#$%^& ".contains(c);
    !name.is_empty()
        && name.chars().all(allowed)
        && name.trim() == name
        && name != "."
        && name != ".."
}

/// One file `upload` sends, checked before the runtime exists.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Upload {
    path: PathBuf,
    /// The name the registry stores it under: the path's last component.
    name: String,
    size: u64,
    /// The file's SHA-256, lower-case hex, as the registry reports a stored file's. `None` on a
    /// dry run, which never opens a file it would upload: it may be large, or not readable until
    /// the real run.
    sha256: Option<String>,
}

/// What the version already holds under an upload's name (compared ignoring case, as Forgejo
/// does).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Held {
    /// Nothing: the file is to be sent.
    Absent,
    /// This very file: same size and SHA-256. Nothing to send; a re-run converges.
    Same,
    /// Another file under the same name: the version cannot take this one.
    Different,
    /// A file of the same name and size, whose content a dry run did not read: the real run
    /// compares it.
    Unread,
}

impl Upload {
    /// This file as it is now: its size and SHA-256 read again (on a dry run, which never opens
    /// the file, it stays as it was checked).
    fn reread(&self) -> Result<Self> {
        if self.sha256.is_none() {
            return Ok(self.clone());
        }
        let (size, sha256) =
            digest(&self.path).map_err(|e| usage(format!("{}: {e}", self.path.display())))?;
        Ok(Self { size, sha256: Some(sha256), ..self.clone() })
    }

    fn held_in(&self, files: &[forgejo_model::PackageFile]) -> Held {
        let Some(f) = files.iter().find(|f| f.name.to_lowercase() == self.name.to_lowercase())
        else {
            return Held::Absent;
        };
        if u64::try_from(f.size).ok() != Some(self.size) {
            return Held::Different;
        }
        match &self.sha256 {
            Some(sha256) if f.sha256.eq_ignore_ascii_case(sha256) => Held::Same,
            Some(_) => Held::Different,
            None => Held::Unread,
        }
    }
}

/// The files of `upload`, refused before any request when one is missing, unreadable, not a
/// file, named as the generic registry refuses, or would be stored under the same name as
/// another. Forgejo compares file names in a
/// version ignoring case, so two names that differ only in case clash too. Each file is read
/// once, streaming, for its SHA-256, which is what tells "already stored" from "a different file
/// under the same name" — except on a dry run, which takes the size from the file's metadata and
/// never opens it.
fn upload_files(paths: &[PathBuf]) -> Result<Vec<Upload>> {
    let mut out: Vec<Upload> = Vec::with_capacity(paths.len());
    for path in paths {
        let Some(name) = path.file_name().and_then(|n| n.to_str()) else {
            return Err(usage(format!(
                "{} has no file name fjo can upload under; name a file whose name is UTF-8",
                path.display()
            )));
        };
        if path.to_string_lossy().chars().any(char::is_control) {
            return Err(usage(format!(
                "{} holds a control character; rename it before uploading",
                path.to_string_lossy()
            )));
        }
        // A name that decodes to `.` or `..` would address another route; refused here, before
        // any file is sent, rather than part-way through the upload.
        forgejo_core::http::encode::refuse_dots(name)?;
        if !generic_file_name_ok(name) {
            return Err(usage(format!(
                "the generic registry cannot store a file named {name:?}: a name may hold ASCII \
                 letters, digits, spaces and -_+=:;.()[]{{}}~!@#$%^&, with no leading or trailing \
                 space; copy {} to such a name and upload that",
                path.display()
            )));
        }
        let meta =
            std::fs::metadata(path).map_err(|e| usage(format!("{}: {e}", path.display())))?;
        if !meta.is_file() {
            return Err(usage(format!(
                "{} is not a file; upload files one by one",
                path.display()
            )));
        }
        if let Some(earlier) = out.iter().find(|u| u.name.to_lowercase() == name.to_lowercase()) {
            return Err(usage(format!(
                "{} and {} would both be stored as {name}, ignoring case as Forgejo does; rename \
                 one of them",
                earlier.path.display(),
                path.display()
            )));
        }
        // Read now: an unreadable file is refused before earlier files are in the version,
        // which cannot be undone.
        let (size, sha256) = if crate::session::previews_writes() {
            (meta.len(), None)
        } else {
            let (size, sha256) =
                digest(path).map_err(|e| usage(format!("{}: {e}", path.display())))?;
            (size, Some(sha256))
        };
        out.push(Upload { path: path.clone(), name: name.to_owned(), size, sha256 });
    }
    Ok(out)
}

/// The file's size and SHA-256 (lower-case hex), read in fixed-size chunks.
fn digest(path: &std::path::Path) -> std::io::Result<(u64, String)> {
    use sha2::{Digest, Sha256};
    use std::io::Read as _;
    let mut file = std::fs::File::open(path)?;
    let mut hasher = Sha256::new();
    let mut buf = vec![0u8; 64 * 1024];
    let mut size = 0u64;
    loop {
        let n = file.read(&mut buf)?;
        if n == 0 {
            break;
        }
        hasher.update(&buf[..n]);
        size += n as u64;
    }
    let hex = hasher.finalize().iter().map(|b| format!("{b:02x}")).collect();
    Ok((size, hex))
}

/// The version's files, or none when the version does not exist yet (which the first upload
/// creates).
async fn version_files(api: &Api, target: &Target<'_>) -> Result<Vec<forgejo_model::PackageFile>> {
    let Target { owner, name, version } = *target;
    match api.package().list_package_files(owner, GENERIC, name, version).await {
        Ok(files) => Ok(files),
        Err(e) if e.is_not_found() => Ok(Vec::new()),
        Err(e) => Err(explain(e, owner)),
    }
}

async fn upload(
    rt: &Runtime,
    api: &Api,
    globals: &GlobalOpts,
    args: &UploadArgs,
    files: &[Upload],
    emit: &mut Emit,
) -> Result<()> {
    // Before the version is looked at, as for --sudo above.
    rt.client().registry_takes_login()?;
    let owner = owner_for(rt, api, globals, args.owner.as_ref(), Purpose::Write).await?;
    let target = Target { owner: &owner, name: args.name.as_str(), version: args.version.as_str() };
    let reach = &support::Reach::of(globals);

    // A version keeps its files. A name it holds with this very content is skipped, so a re-run
    // after a partial upload converges; a name it holds with other content is refused before
    // anything is sent, rather than stopping halfway with some files in.
    let existing = version_files(api, &target).await?;
    let mut done: Vec<String> = Vec::new();
    let mut to_send: Vec<&Upload> = Vec::new();
    for file in files {
        match file.held_in(&existing) {
            Held::Absent => to_send.push(file),
            Held::Same => {
                support::note(
                    rt.term(),
                    &format!(
                        "{} is already stored in {}, unchanged; skipping it",
                        file.name,
                        target.describe()
                    ),
                );
                done.push(format!("{} already stored", file.name));
            }
            Held::Different => {
                return Err(immutable(
                    reach,
                    target.owner,
                    target.name,
                    target.version,
                    &file.name,
                ));
            }
            Held::Unread => {
                support::note(
                    rt.term(),
                    &format!(
                        "{} already holds a file named {} of the same size; the real run compares \
                         their SHA-256 and skips it if they match",
                        target.describe(),
                        file.name
                    ),
                );
                to_send.push(file);
            }
        }
    }

    let mut previewed = false;
    for (i, &checked) in to_send.iter().enumerate() {
        // Read again right before the PUT: what is sent is the file as it is now, and the
        // recovery check after a failed PUT compares the version with that, not with the
        // earlier read.
        let fresh = match checked.reread() {
            Ok(fresh) => fresh,
            Err(e) => {
                let rest = &to_send[i..];
                return Err(partly_uploaded(e, &target, &done, rest, reach, Rerun::Converges));
            }
        };
        let file = &fresh;
        let path = RootPath::new([
            "api",
            "packages",
            target.owner,
            GENERIC,
            target.name,
            target.version,
            &file.name,
        ])?;
        let body = Body::Octets {
            mime: "application/octet-stream".to_owned(),
            src: Source::Path(file.path.clone()),
        };
        // Sent once (`root_empty` never retries a registry PUT): what a failure means is decided
        // here, against the registry's own listing.
        match rt.client().root_empty(Method::PUT, &path, body, WRITE_PACKAGE, STORED).await {
            Ok(()) => {}
            // A dry run withholds each PUT; carry on so the report lists every one.
            Err(e) if forgejo_core::dry_run::withheld(&e) => {
                previewed = true;
                continue;
            }
            Err(e) => {
                // Whatever failed, the version may hold the file anyway (a proxy timing out on
                // a PUT that landed): read what it holds before saying what happened.
                let now = version_files(api, &target).await.unwrap_or_default();
                match file.held_in(&now) {
                    Held::Same => support::warn(&format!(
                        "note: the upload of {} reported a failure, but the version holds it \
                         with the same size and SHA-256; taking it as uploaded",
                        file.name
                    )),
                    held => {
                        // Another file now under that name: rerunning cannot store this one.
                        let redirected = e.ctx.status.is_some_and(|s| (300..400).contains(&s));
                        let next = if held == Held::Different
                            || e.ctx.status == Some(409)
                            || over_file_limit(&e)
                        {
                            Rerun::Futile
                        } else if redirected || quota(&e, &owner).is_some() {
                            Rerun::Never
                        } else {
                            Rerun::Converges
                        };
                        let e = upload_failed(api, e, reach, &target, file, held).await;
                        return Err(partly_uploaded(e, &target, &done, &to_send[i..], reach, next));
                    }
                }
            }
        }
        emit.done(&format!(
            "uploaded {} ({}) to {}",
            file.name,
            crate::args::bytes::human(i64::try_from(file.size).unwrap_or(i64::MAX)),
            target.describe()
        ));
        done.push(format!("stored {}", file.name));
    }
    // The address is that of a version that holds the files, which a preview makes no claim to.
    if previewed {
        return Ok(());
    }
    let address = support::WebUrl::root(rt)
        .segment(target.owner)?
        .segment("-")?
        .segment("packages")?
        .segment(GENERIC)?
        .segment(target.name)?
        .segment(target.version)?;
    emit.line(address.as_str())
}

/// The version an upload writes to.
#[derive(Debug, Clone, Copy)]
struct Target<'a> {
    owner: &'a str,
    name: &'a str,
    version: &'a str,
}

impl Target<'_> {
    /// `acme/generic/tool 1.0`.
    fn describe(&self) -> String {
        format!("{}/{GENERIC}/{} {}", self.owner, self.name, self.version)
    }
}

/// What a failed upload means, in the registry's terms, given what the version now holds under
/// the file's name.
///
/// Another file there (whatever the status said, a 409 included) is the immutability refusal.
/// The registry answers a token without the `write:package` scope, or without write access to
/// the owner's packages, with a 401 — which would otherwise read as "your token was rejected"
/// and send the user to replace a token that works; a `GET /user` tells the two apart.
async fn upload_failed(
    api: &Api,
    e: Error,
    reach: &support::Reach<'_>,
    target: &Target<'_>,
    file: &Upload,
    held: Held,
) -> Error {
    let Target { owner, name, version } = *target;
    if held == Held::Different || e.ctx.status == Some(409) {
        return immutable(reach, owner, name, version, &file.name);
    }
    if let Some(hint) = quota(&e, owner) {
        return e.with_hint(hint);
    }
    match e.ctx.status {
        Some(401) if token_works(api).await => {
            let client = api.client();
            Error::new(ErrorKind::InsufficientScope {
                host: client.host().to_owned(),
                needed: vec![WRITE_PACKAGE.to_owned()],
                have: None,
                settings_url: client.settings_url(),
            })
            .with_ctx(*e.ctx)
            .with_hint(format!(
                "uploading to {owner}'s packages needs write access to them and a token with the \
                 write:package scope"
            ))
        }
        Some(404) => e.with_hint(format!(
            "check the owner {owner:?}, and that this instance has its package registry switched on"
        )),
        _ => explain(e, owner),
    }
}

/// What to do about an upload refused for its size or for what `owner` stores already, or `None`
/// for any other failure. The registry's own limits are a 403 told apart by its message
/// (Forgejo's `ErrQuotaTypeSize`, `ErrQuotaTotalSize` and `ErrQuotaTotalCount`), which without
/// this reads as a missing permission.
fn quota(e: &Error, owner: &str) -> Option<String> {
    let said = e.kind().server_message().unwrap_or_default();
    match e.ctx.status {
        Some(413) => Some(format!(
            "Forgejo answers 413 when {owner} is over its storage quota; so does a reverse proxy in \
             front of it for a file over the proxy's own limit"
        )),
        _ if over_file_limit(e) => Some(
            "the file is larger than this instance takes in a generic package; split it, or ask \
             the site administrator to raise LIMIT_SIZE_GENERIC"
                .to_owned(),
        ),
        Some(403) if said.contains("maximum allowed package storage quota") => Some(format!(
            "the packages of {owner} would take more space than this instance allows one owner; \
             delete versions no longer needed, or ask the site administrator to raise \
             LIMIT_TOTAL_OWNER_SIZE"
        )),
        Some(403) if said.contains("maximum allowed package count") => Some(format!(
            "{owner} has as many package versions as this instance allows one owner; delete \
             versions no longer needed, or ask the site administrator to raise \
             LIMIT_TOTAL_OWNER_COUNT"
        )),
        _ => None,
    }
}

/// Whether the registry refused a file for its own size (`ErrQuotaTypeSize`): the limit is one
/// file's, so the others may still go in.
fn over_file_limit(e: &Error) -> bool {
    e.ctx.status == Some(403)
        && e.kind()
            .server_message()
            .is_some_and(|said| said.contains("maximum allowed package type size"))
}

/// Whether the token signs in at all: `GET /user` answers. A 403 there is a working token
/// without the `read:user` scope (a CI token scoped to packages), not a rejected one.
async fn token_works(api: &Api) -> bool {
    match api.user().get_current().await {
        Ok(_) => true,
        Err(e) => e.ctx.status == Some(403),
    }
}

/// A failure after some files are in the version: a version cannot be changed, so the user is
/// told exactly what it now holds, why the next file failed (with that error's request, hint and
/// exit code), and the command that uploads the rest — which skips anything already stored, so
/// running it converges (unless `next` says it cannot, when no retry is printed). Before anything
/// is in the version, the failure is reported as it is.
///
/// `reach` is [`support::Reach`], so the retry reaches the same instance as the same user.
fn partly_uploaded(
    e: Error,
    target: &Target<'_>,
    done: &[String],
    rest: &[&Upload],
    reach: &support::Reach<'_>,
    next: Rerun,
) -> Error {
    let ([failed, ..], false) = (rest, done.is_empty()) else {
        return match rest {
            [_, after @ ..] if !after.is_empty() && over_file_limit(&e) => {
                let hint = e.ctx.hint.clone().unwrap_or_default();
                let cmd = upload_command(target, after, reach);
                e.with_hint(format!("{hint}. The files after it were not tried: `{cmd}`"))
            }
            _ => e,
        };
    };
    let retry = match next {
        // The failed file cannot go in (its step's hint says what can); the files after it,
        // never attempted, still can.
        Rerun::Futile => match rest {
            [_, after @ ..] if !after.is_empty() => {
                vec![upload_command(target, after, reach).into()]
            }
            _ => Vec::new(),
        },
        Rerun::Never => Vec::new(),
        Rerun::Converges => vec![upload_command(target, rest, reach).into()],
    };
    Error::new(ErrorKind::PartlyDone {
        what: format!(
            "{} of {} files are in {}",
            done.len(),
            done.len() + rest.len(),
            target.describe()
        ),
        done: done.to_vec(),
        failed: vec![(
            format!("upload {}", failed.name),
            forgejo_core::error::StepFailure::from(&e),
        )],
        retry,
    })
}

/// `fjo package upload` of `files` to `target`, ready to paste.
fn upload_command(target: &Target<'_>, files: &[&Upload], reach: &support::Reach<'_>) -> Command {
    let cmd = reach.command("package upload").operand(target.name).operand(target.version);
    files
        .iter()
        .fold(cmd, |cmd, f| cmd.operand(&f.path.display().to_string()))
        .flag_value("--owner", target.owner)
}

/// Whether running the upload again for the files left can finish the version.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Rerun {
    /// A transient failure: the rerun skips what is stored and sends the rest.
    Converges,
    /// The failed file cannot go in, since another is under its name or it is too large; the ones
    /// after it still can.
    Futile,
    /// Over a quota, or redirected: nothing more is taken until that changes.
    Never,
}

/// A file the version already holds: packages are immutable, so the answer is a new version.
fn immutable(
    reach: &support::Reach<'_>,
    owner: &str,
    name: &str,
    version: &str,
    file: &str,
) -> Error {
    usage(format!(
        "{file} already exists in {name} {version}; packages are immutable — upload a new \
         version, or delete this one with `{}`",
        reach
            .command("package delete")
            .operand(name)
            .operand(version)
            .flag_value("--owner", owner)
            .flag("--type generic")
    ))
}

// ------------------------------------------------------------------------------------ shared

/// Whether a command reads an owner's packages or writes to them, which the note naming an
/// inferred owner says: for a write it is the only sign of where the change lands.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Purpose {
    /// `list`, which takes the owner as a positional argument.
    List,
    /// A read that takes `--owner`.
    Read,
    /// A write, which takes `--owner`.
    Write,
}

impl Purpose {
    fn lead(self) -> &'static str {
        match self {
            Self::List | Self::Read => "Showing packages for",
            Self::Write => "Writing to the packages of",
        }
    }

    /// A refused `GET /user` (a token scoped to packages only has no `read:user`), explained:
    /// fjo asked only to default the owner, and naming one skips that request. The error's kind
    /// and exit code stand; anything but a 403 (a missing scope) passes through as it is.
    /// `reach` is how the `list` command the hint names reaches this instance.
    fn owner_needed(self, e: Error, reach: &support::Reach<'_>) -> Error {
        let refused =
            matches!(e.kind(), ErrorKind::InsufficientScope { .. }) || e.ctx.status == Some(403);
        if !refused {
            return e;
        }
        let how = match self {
            Self::List => {
                format!("name the owner: `{}`", reach.command("package list").operand("OWNER"))
            }
            Self::Read | Self::Write => "name the owner with --owner OWNER".to_owned(),
        };
        e.with_hint(format!(
            "outside a checkout, fjo asks the server whose token this is to know whose packages \
             to use, and this token may not ask; {how}"
        ))
    }

    /// How the reader names another owner.
    fn select(self) -> &'static str {
        match self {
            Self::List => "Pass an OWNER to select another.",
            Self::Read | Self::Write => "Pass --owner to select another.",
        }
    }
}

/// Whose packages to act on.
///
/// Explicit wins; then the repository's owner, because a checkout of `acme/thing` almost always
/// means "what `acme` publishes"; then the authenticated user, so the command still works outside
/// a checkout. Which one was used goes to stderr on a terminal — an inference nobody can see is
/// indistinguishable from a bug.
async fn owner_for(
    rt: &Runtime,
    api: &Api,
    globals: &GlobalOpts,
    explicit: Option<&UserArg>,
    purpose: Purpose,
) -> Result<String> {
    if let Some(o) = explicit {
        return o.resolve(api).await;
    }
    let (lead, select) = (purpose.lead(), purpose.select());
    if let Some(ctx) = rt.repo_if_any(globals)? {
        let owner = ctx.slug.owner.clone();
        support::note(rt.term(), &format!("{lead} {owner} (owner of {}). {select}", ctx.slug));
        return Ok(owner);
    }
    let me = api
        .user()
        .get_current()
        .await
        .map_err(|e| purpose.owner_needed(e, &support::Reach::of(globals)))?
        .login;
    support::note(rt.term(), &format!("{lead} {me}. {select}"));
    Ok(me)
}

async fn fetch(
    api: &Api,
    window: Window,
    owner: &str,
    r#type: Option<&str>,
    name: Option<&str>,
) -> Result<Vec<Package>> {
    let query = forgejo_client::query::ListPackagesQuery {
        r#type: r#type.map(str::to_owned),
        q: name.map(str::to_owned),
        ..Default::default()
    };
    window.drain(api.package().list_packages(owner, &query)).await
}

/// Find the one package version the user meant.
///
/// The API's path needs `{type}` and `{version}` as well as the name, and a user reading
/// `fjo package list` knows the name. So an omitted type or version is resolved by listing and
/// insisting the answer is unique — never by picking the first, which would silently delete the
/// wrong version the one time it mattered.
async fn resolve(
    api: &Api,
    verb: Verb,
    reach: &support::Reach<'_>,
    owner: &str,
    name: &str,
    version: Option<&str>,
    r#type: Option<&str>,
) -> Result<Package> {
    // Fully specified: one request, no listing. This is the scripted path and it must not pay for
    // the convenience the interactive path wants.
    if let (Some(v), Some(t)) = (version, r#type) {
        return api
            .package()
            .get_package(owner, t, name, v)
            .await
            .map_err(|e| explain_missing(e, reach, owner, name, Some(v), Some(t)));
    }

    let candidates = named_versions(api, owner, r#type, name, verb.purpose()).await?;
    let candidates = match version {
        None => candidates,
        Some(v) => same_version(candidates, v),
    };

    match <[Package; 1]>::try_from(candidates) {
        Ok([only]) => Ok(only),
        Err(candidates) if candidates.is_empty() => {
            Err(missing(reach, owner, name, version, r#type))
        }
        Err(candidates) => Err(ambiguous(verb, reach, owner, name, &candidates)),
    }
}

/// The registry's own path pieces of a package — `generic` is the only type `upload` speaks.
const GENERIC: &str = "generic";
/// What the generic registry answers for a file it stored, and for nothing else.
const STORED: u16 = 201;
/// The scope every registry write needs.
const WRITE_PACKAGE: &str = "write:package";

/// A package as a whole: every version of one name in one registry, for the verbs that act on
/// all of them (`link`, `unlink`, `delete --all`).
#[derive(Debug)]
struct Whole {
    /// The server's spelling of the name.
    name: String,
    r#type: String,
    versions: Vec<Package>,
}

impl Whole {
    /// The repository the package is linked to. A link belongs to the package, so every version
    /// reports the same one.
    fn linked_to(&self) -> Option<&str> {
        self.versions.iter().find_map(|v| v.repository.as_ref().map(|r| r.full_name.as_str()))
    }

    /// `cmd` (`fjo package <verb>` from [`support::Reach`]) for this package of `owner`.
    fn again(&self, cmd: Command, owner: &str) -> Command {
        cmd.operand(&self.name).flag_value("--owner", owner).flag_value("--type", &self.r#type)
    }
}

/// Every version of package `name` of `owner`, its registry type inferred when it was not given.
///
/// A name in two registries is two packages, and acting on the wrong one is not undoable, so
/// exactly one must have it. `again` is the command to suggest once per registry.
async fn whole(
    api: &Api,
    owner: &str,
    name: &str,
    given: Option<&PackageType>,
    again: &Again<'_>,
) -> Result<Whole> {
    let given = given.map(PackageType::as_str);
    let versions = named_versions(api, owner, given, name, again.purpose).await?;
    let mut kinds: Vec<&str> = versions.iter().map(|p| p.r#type.as_str()).collect();
    kinds.sort_unstable();
    kinds.dedup();
    if let [_, _, ..] = *kinds {
        let lines: String = kinds
            .iter()
            .map(|kind| {
                let cmd = again.cmd.clone();
                let cmd = cmd.flag_value("--owner", owner).flag_value("--type", kind);
                format!("\n  {cmd}")
            })
            .collect();
        return Err(usage(format!(
            "{:?} names a package in {} registries of {owner}, so it is not clear which you \
             mean; pass --type:{lines}",
            redact::name(name),
            kinds.len()
        )));
    }
    match versions.first() {
        Some(p) => Ok(Whole { name: p.name.clone(), r#type: p.r#type.clone(), versions }),
        None => Err(missing(again.reach, owner, name, None, given)),
    }
}

/// The command an ambiguous `--type` refusal suggests once per registry, with `--type` and
/// `--owner` added: `cmd`, such as `fjo package delete tool --all` from `reach`
/// ([`support::Reach`]), which also reaches the commands other refusals name.
struct Again<'a> {
    reach: &'a support::Reach<'a>,
    cmd: Command,
    purpose: Purpose,
}

/// Every package version of `owner` called `name`, in any registry or in `r#type`'s.
///
/// The listing's `q` is a substring match (`mycrate` also finds `mycrate-macros`), so the name is
/// matched here: as typed when some version is spelled exactly so, otherwise ignoring case, which
/// is how Forgejo itself looks a package up, and refused when that finds more than one name in a
/// registry. The whole listing is read, whatever `--limit` says: a version left out could make an
/// ambiguous name look unique, or be left behind by a delete of them all.
///
/// A name found only in another case is good enough to read, with a line saying so. A write is
/// refused: Maven's names keep their case, and without a type Forgejo looks for the name in lower
/// case (`ResolvePackageName`), so on a database that compares case `delete Tool` lists Maven's
/// `tool` and not its `Tool`. In any other registry, once `--type` names it, the two are one name.
async fn named_versions(
    api: &Api,
    owner: &str,
    r#type: Option<&str>,
    name: &str,
    purpose: Purpose,
) -> Result<Vec<Package>> {
    let rows =
        fetch(api, Window::ALL, owner, r#type, Some(name)).await.map_err(|e| explain(e, owner))?;
    let found = named(rows, name);
    // Most registries hold one package per name whatever its case; Maven's holds `Tool` and `tool`
    // as two. Typed as neither, the name is not one of them.
    let mut names: Vec<(&str, &str)> =
        found.iter().map(|p| (p.r#type.as_str(), p.name.as_str())).collect();
    names.sort_unstable();
    names.dedup();
    let each: Vec<String> =
        names.iter().map(|(kind, name)| format!("{} ({kind})", redact::name(name))).collect();
    if names.windows(2).any(|two| two[0].0 == two[1].0) {
        return Err(usage(format!(
            "{:?} is the name of no package of {owner} as it is spelled, and of several that \
             differ from it only in case: {}; pass the one you mean",
            redact::name(name),
            each.join(", ")
        )));
    }
    if !names.is_empty() && names.iter().all(|(_, stored)| *stored != name) {
        let (typed, stored) = (redact::name(name), each.join(", "));
        let sure = r#type.is_some_and(|t| t != PackageType::Maven.as_str());
        if purpose == Purpose::Write && !sure {
            return Err(usage(format!(
                "no package of {owner} is found as {typed:?}, only {stored}. A Maven package keeps \
                 the case of its name, and one of another case may be left out of a listing \
                 without a type. Spell the name as it is stored, or name its registry with --type"
            )));
        }
        support::warn(&format!("note: {typed} is stored as {stored}"));
    }
    Ok(found)
}

/// The versions of `candidates` that are `version`, by the case rule Forgejo's lookup follows: in a
/// package holding that exact spelling, only it; in any other, every version equal ignoring case.
fn same_version(candidates: Vec<Package>, version: &str) -> Vec<Package> {
    let exact: Vec<(String, String)> = candidates
        .iter()
        .filter(|p| p.version == version)
        .map(|p| (p.r#type.clone(), p.name.clone()))
        .collect();
    candidates
        .into_iter()
        .filter(|p| {
            if exact.iter().any(|(t, n)| *t == p.r#type && *n == p.name) {
                p.version == version
            } else {
                same_name_ci(&p.version, version)
            }
        })
        .collect()
}

/// The case rule for package names, applied in each registry on its own (each is its own
/// namespace, and Forgejo looks a name up ignoring case in each): in a registry holding the exact
/// spelling, only that; in any other, every name equal ignoring case. So `tool` with a generic
/// `tool` and an npm `Tool` finds both, and an omitted `--type` is refused as ambiguous.
fn named(rows: Vec<Package>, name: &str) -> Vec<Package> {
    let exact: Vec<String> =
        rows.iter().filter(|p| p.name == name).map(|p| p.r#type.clone()).collect();
    rows.into_iter()
        .filter(|p| {
            if exact.contains(&p.r#type) { p.name == name } else { same_name_ci(&p.name, name) }
        })
        .collect()
}

/// No package by that name (and version, and type), found locally: there was no server reply to
/// quote, so it is a not-found with the advice, never a usage error.
fn missing(
    reach: &support::Reach<'_>,
    owner: &str,
    name: &str,
    version: Option<&str>,
    r#type: Option<&str>,
) -> Error {
    let e = explain_missing(
        Error::new(ErrorKind::ResourceNotFound {
            kind: Resource::Package,
            id: redact::name(name).into_owned(),
            slug: None,
            org: None,
            // Discovered locally: there was no server reply to quote.
            server_message: None,
        }),
        reach,
        owner,
        name,
        version,
        r#type,
    );
    // Forgejo looks for a name in lower case when it is not told the type, and Maven's keep theirs.
    if r#type.is_none() && name.chars().any(char::is_uppercase) {
        let hint = e.ctx.hint.clone().unwrap_or_default();
        return e
            .with_hint(format!("{hint} A Maven package may be found only with `--type maven`."));
    }
    e
}

/// The verb whose candidates an ambiguous name lists, so each line is the command to run next.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Verb {
    View,
    Files,
    Delete,
}

impl Verb {
    fn as_str(self) -> &'static str {
        match self {
            Self::View => "view",
            Self::Files => "files",
            Self::Delete => "delete",
        }
    }

    fn purpose(self) -> Purpose {
        match self {
            Self::View | Self::Files => Purpose::Read,
            Self::Delete => Purpose::Write,
        }
    }
}

/// The refusal when a name matches several versions or types.
///
/// Lists them, because the user's next command is one of these lines and retyping the whole
/// invocation from `--help` is friction they do not need.
/// `reach` is [`support::Reach`], so a pasted line reaches the same instance.
fn ambiguous(
    verb: Verb,
    reach: &support::Reach<'_>,
    owner: &str,
    name: &str,
    candidates: &[Package],
) -> Error {
    let mut lines = String::new();
    for p in candidates.iter().take(20) {
        let cmd = package_command(reach, verb.as_str(), Some(owner), p);
        lines.push_str(&format!("\n  {cmd}"));
    }
    if candidates.len() > 20 {
        lines.push_str(&format!("\n  … and {} more", candidates.len() - 20));
    }
    if verb == Verb::Delete {
        // Every candidate a version of one package: deleting them all is one command.
        let mut kinds: Vec<&str> = candidates.iter().map(|p| p.r#type.as_str()).collect();
        kinds.sort_unstable();
        kinds.dedup();
        if let [kind] = kinds.as_slice() {
            let cmd = reach
                .command("package delete")
                .operand(name)
                .flag("--all")
                .flag_value("--owner", owner)
                .flag_value("--type", kind);
            lines.push_str(&format!("\nor every version at once:\n  {cmd}"));
        }
    }
    usage(format!(
        "{:?} matches {} package versions, so it is not clear which one you mean. Name the \
         version (and --type if the name exists in more than one registry):{lines}",
        name,
        candidates.len()
    ))
}

fn explain_missing(
    e: Error,
    reach: &support::Reach<'_>,
    owner: &str,
    name: &str,
    version: Option<&str>,
    r#type: Option<&str>,
) -> Error {
    match e.not_found() {
        // An answer without a word in it reads as a missing route, and is a missing package.
        Some(NotFound::Route | NotFound::Object) => {}
        Some(NotFound::Unprobed | NotFound::Repository) | None => return e,
    }
    let what = match (version, r#type) {
        (Some(v), Some(t)) => format!("{name} {v} ({t})"),
        (Some(v), None) => format!("{name} {v}"),
        _ => name.to_owned(),
    };
    let list = reach.command("package list").operand(owner);
    e.with_hint(format!(
        "{owner} has no package {what}. Check the user or organization name, then run `{list}`."
    ))
}

/// The 404 of an owner's packages: Forgejo looks up the owner first, and answers with an empty
/// list for one who has none, a registry that is switched off included.
fn explain(e: Error, owner: &str) -> Error {
    if !e.is_not_found() {
        return e;
    }
    e.with_hint(format!(
        "check the owner {owner:?}. Packages belong to a user or an organization, never to a \
         repository."
    ))
}

/// Warn about a `--type` this build does not know, without refusing it.
fn warn_unknown_type(rt: &Runtime, given: &PackageType) {
    let given = given.as_str();
    if !PackageType::from(given.trim().to_ascii_lowercase().as_str()).is_known() {
        support::note(
            rt.term(),
            &format!(
                "note: {given:?} is not a registry type this build knows; sending it anyway. \
                 Known: {}.",
                PackageType::KNOWN.join(", ")
            ),
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::cmd::support::testing::example as testing;
    use clap::{CommandFactory, Parser};
    use forgejo_core::http::transport::{Canned, FakeTransport};
    use std::sync::Arc;

    /// The reach of a command run with no global flags: printed commands name no host.
    fn nowhere() -> support::Reach<'static> {
        support::Reach::of(Box::leak(Box::default()))
    }

    #[derive(Parser)]
    struct Harness {
        #[command(subcommand)]
        _cmd: Cmd,
    }

    /// Bug this prevents — and the property the task asks for: an `edit` subcommand existing.
    /// Packages are immutable, so an `edit` could only ever spend a round trip and return a
    /// server error; the explanation belongs in `--help`, where someone looks first.
    #[test]
    fn there_is_no_edit_subcommand_and_the_help_says_why() {
        let cmd = Harness::command();
        let names: Vec<&str> = cmd.get_subcommands().map(|s| s.get_name()).collect();
        assert_eq!(
            names,
            vec!["list", "view", "files", "versions", "link", "unlink", "upload", "delete"]
        );
        // `upload` exists for the generic registry alone, which has no tool of its own; nothing
        // edits or publishes to the others.
        for forbidden in ["edit", "update", "publish", "create"] {
            assert!(!names.contains(&forbidden), "`package {forbidden}` must not exist: {names:?}");
        }
        // And the group's own help has to explain it, or the absence is just a gap.
        assert!(LONG_ABOUT.contains("cannot be edited"), "{LONG_ABOUT}");
        assert!(LONG_ABOUT.contains("Publish new versions"), "{LONG_ABOUT}");
        // Publishing is absent for a different reason, and that one is stated too.
        assert!(LONG_ABOUT.contains("cargo publish"), "{LONG_ABOUT}");
        assert!(LONG_ABOUT.contains("fjo package upload"), "{LONG_ABOUT}");
    }

    /// The other misconception, asserted on the help text so it cannot be edited away silently:
    /// packages belong to an owner, not a repository.
    #[test]
    fn the_help_states_that_packages_belong_to_an_owner_not_a_repository() {
        assert!(LONG_ABOUT.contains("not to a repository"), "{LONG_ABOUT}");
        assert!(LONG_ABOUT.contains("linked"), "{LONG_ABOUT}");
    }

    const PACKAGES: &str = r#"[
      {"id":1,"name":"mycrate","version":"1.2.3","type":"cargo","created_at":null,
       "html_url":"https://git.example.org/acme/-/packages/cargo/mycrate/1.2.3",
       "repository":{"full_name":"acme/thing","name":"thing","id":9,"owner":{"login":"acme"}}},
      {"id":2,"name":"web","version":"sha-abc","type":"container","created_at":null,
       "html_url":"https://git.example.org/acme/-/packages/container/web/sha-abc",
       "repository":null}
    ]"#;

    fn packages() -> Vec<Package> {
        serde_json::from_str(PACKAGES).expect("the fixture is valid Package JSON")
    }

    /// Bug this prevents: `--type` and `--name` reaching the wire under the wrong parameter names.
    /// The name filter is `q`, not `name`, and a request that sends `name=` is silently unfiltered
    /// — so `fjo package list --name mycrate` would list everything and look like it worked.
    #[tokio::test]
    async fn the_filters_reach_the_wire_as_type_and_q() {
        let fake = Arc::new(FakeTransport::new().on(
            testing::method("GET"),
            "/api/v1/packages/acme",
            testing::one_page(PACKAGES),
        ));
        let api = testing::api(fake.clone());
        let out = fetch(&api, Window::ALL, "acme", Some("cargo"), Some("mycrate")).await.unwrap();
        assert_eq!(out.len(), 2, "the fake answers with the whole fixture");
        let call = &fake.calls_to(&testing::method("GET"), "/api/v1/packages/acme")[0];
        assert_eq!(call.query_param("type"), Some("cargo"));
        assert_eq!(call.query_param("q"), Some("mycrate"));
        // Owner-scoped, with no repository anywhere in the path — the group's central point.
        assert!(!call.path.contains("/repos/"), "{}", call.path);
    }

    /// Bug this prevents: `q` being a substring match, so `fjo package view mycrate` would find
    /// `mycrate-macros` too and either show the wrong package or refuse as ambiguous when it is
    /// not. The exact name is what was asked for.
    #[tokio::test]
    async fn a_substring_match_from_the_server_is_narrowed_to_the_exact_name() {
        let body = r#"[
          {"id":1,"name":"mycrate","version":"1.2.3","type":"cargo","created_at":null},
          {"id":2,"name":"mycrate-macros","version":"1.2.3","type":"cargo","created_at":null}
        ]"#;
        let fake = Arc::new(FakeTransport::new().on(
            testing::method("GET"),
            "/api/v1/packages/acme",
            testing::one_page(body),
        ));
        let api = testing::api(fake);
        let found =
            resolve(&api, Verb::View, &nowhere(), "acme", "mycrate", None, None).await.unwrap();
        assert_eq!(found.name, "mycrate");
        assert_eq!(found.version, "1.2.3");
    }

    /// Bug this prevents: the uniqueness check reading only the first `-L` (30 by default)
    /// packages, so a second version further down the collection went unseen and `package delete
    /// mycrate` deleted the first one it saw instead of refusing as ambiguous.
    #[tokio::test]
    async fn resolution_reads_every_match_past_the_list_window() {
        let item = |id: usize, name: &str, version: &str| {
            format!(r#"{{"id":{id},"name":"{name}","version":"{version}","type":"cargo"}}"#)
        };
        let mut items = vec![item(1, "mycrate", "1.0.0")];
        items.extend((2..=34).map(|id| item(id, "mycrate-macros", &format!("0.{id}.0"))));
        items.push(item(35, "mycrate", "2.0.0"));
        let fake = Arc::new(FakeTransport::new().on(
            testing::method("GET"),
            "/api/v1/packages/acme",
            testing::one_page(&format!("[{}]", items.join(","))),
        ));
        let api = testing::api(fake);
        let e = resolve(&api, Verb::Delete, &nowhere(), "acme", "mycrate", None, None)
            .await
            .unwrap_err();
        assert_eq!(e.exit_code(), 2, "{e}");
        assert!(e.to_string().contains("matches 2 package versions"), "{e}");
    }

    /// Fully specified: one request to the versioned path, and no listing at all. This is the
    /// scripted path and it must not pay for the interactive path's convenience.
    #[tokio::test]
    async fn a_fully_named_package_is_fetched_directly() {
        let fake = Arc::new(FakeTransport::new().on(
            testing::method("GET"),
            "/api/v1/packages/acme/cargo/mycrate/1.2.3",
            Canned::json(200, r#"{"id":1,"name":"mycrate","version":"1.2.3","type":"cargo"}"#),
        ));
        let api = testing::api(fake.clone());
        let found =
            resolve(&api, Verb::View, &nowhere(), "acme", "mycrate", Some("1.2.3"), Some("cargo"))
                .await
                .unwrap();
        assert_eq!(found.version, "1.2.3");
        assert_eq!(fake.call_count(), 1, "no listing request should have been made");
    }

    fn render_list(term: &Term, packages: &[Package]) -> String {
        testing::listed(term, packages, Shown::counted("packages"), |t| fill_list(t, packages))
    }

    #[test]
    fn the_list_table_renders_the_same_data_two_ways() {
        insta::assert_snapshot!("package_list_human", render_list(&testing::term(), &packages()));
        insta::assert_snapshot!("package_list_piped", render_list(&Term::piped(), &packages()));
    }

    #[test]
    fn the_json_output_uses_the_apis_own_field_names() {
        insta::assert_snapshot!(
            "package_list_json",
            testing::as_json(PACKAGE_FIELDS, "id,name,version,type,html_url", &packages())
        );
    }

    /// The detail view, which says out loud that the version cannot be edited.
    #[test]
    fn the_view_states_immutability_every_time() {
        let out = render_view(&testing::term(), &nowhere(), &packages()[0]);
        assert!(out.contains("cannot be edited"), "{out}");
        insta::assert_snapshot!("package_view_human", out);
    }

    fn pkg(name: &str, version: &str, r#type: &str) -> Package {
        Package {
            name: name.to_owned(),
            version: version.to_owned(),
            r#type: r#type.to_owned(),
            ..Default::default()
        }
    }

    /// Bug this prevents: picking the first match when a name is ambiguous. On `view` that shows
    /// the wrong package; on `delete` it destroys the wrong one, unrecoverably.
    #[test]
    fn an_ambiguous_name_refuses_and_lists_the_candidates() {
        let e = ambiguous(
            Verb::View,
            &nowhere(),
            "my org",
            "mycrate",
            &[pkg("mycrate", "1.2.3", "cargo"), pkg("mycrate", "1.3.0", "cargo")],
        );
        assert_eq!(e.exit_code(), 2);
        let msg = e.to_string();
        assert!(msg.contains("1.2.3"), "{msg}");
        assert!(msg.contains("1.3.0"), "{msg}");
        assert!(msg.contains("--owner 'my org' --type cargo"), "{msg}");
    }

    /// A 404 the server answered, with the request it answered.
    fn served_404(kind: ErrorKind) -> Error {
        Error::new(kind).with_ctx(forgejo_core::error::RequestCtx {
            host: Some("forge.test".to_owned()),
            status: Some(404),
            ..Default::default()
        })
    }

    fn rendered(e: &Error) -> String {
        forgejo_core::error::render::render(e, forgejo_core::error::render::Color::Never)
    }

    /// Bug this prevents: a missing package turning into a usage error (exit 2) that has lost
    /// the request, so a script testing for "not found" (exit 5) takes the wrong branch.
    #[test]
    fn a_missing_package_says_where_packages_live() {
        let e = explain_missing(
            served_404(ErrorKind::ResourceNotFound {
                kind: Resource::Package,
                id: "x".to_owned(),
                slug: None,
                org: None,
                server_message: None,
            }),
            &support::Reach::of(&crate::global::GlobalOpts {
                host: Some("forge.test".to_owned()),
                ..Default::default()
            }),
            "acme",
            "mycrate",
            Some("1.0.0"),
            Some("cargo"),
        );
        assert_eq!(e.exit_code(), 5);
        assert!(matches!(*e.kind, ErrorKind::ResourceNotFound { .. }), "{:?}", e.kind);
        assert_eq!(e.ctx.status, Some(404));
        let msg = rendered(&e);
        // The command it names reaches the instance this one ran against.
        assert!(msg.contains("fjo package list acme --host forge.test"), "{msg}");
        assert!(msg.contains("organization name"), "{msg}");
    }

    /// Bug this prevents: a 404 with no words in it, which reads as an endpoint this instance does
    /// not have, blamed on the owner of a package that is the thing missing.
    #[test]
    fn a_package_the_server_has_no_words_for_is_named() {
        use crate::cmd::support::testing;
        let path = "/api/v1/packages/acme/cargo/mycrate/1.0.0";
        let fake = testing::on(testing::transport(), "GET", path, Canned::html(404, "<p>no</p>"));
        let argv = ["package", "view", "mycrate", "1.0.0", "--type", "cargo", "--owner", "acme"];
        let e = testing::run_argv(&argv, Arc::new(fake), testing::checkout).expect_err("missing");
        let msg = rendered(&e);
        assert!(msg.contains("acme has no package mycrate 1.0.0 (cargo)"), "{msg}");
        assert!(!msg.contains("never to a repository"), "{msg}");
    }

    /// The same bug, for the owner-wide listing, through the request that answers it.
    #[test]
    fn a_missing_owner_stays_a_not_found() {
        use crate::cmd::support::testing;
        let missing = Canned::json(404, r#"{"message":"GetUserByName"}"#);
        let fake = testing::on(testing::transport(), "GET", "/api/v1/packages/acme", missing);
        let e = testing::run_argv(&["package", "list", "acme"], Arc::new(fake), testing::checkout)
            .expect_err("no such owner");
        assert_eq!(e.exit_code(), 5);
        assert_eq!(e.to_string(), "there is no user or organization acme (HTTP 404)");
        assert!(rendered(&e).contains("never to a repository"), "{}", rendered(&e));
    }

    #[test]
    fn a_version_with_shell_metacharacters_is_quoted_in_the_hint() {
        let hint = |version: &str| {
            package_command(
                &support::Reach::of(&GlobalOpts::default()),
                "view",
                None,
                &pkg("mycrate", version, "cargo"),
            )
        };
        assert_eq!(
            hint("v1.0.0-rc.1+build"),
            "fjo package view mycrate v1.0.0-rc.1+build --type cargo"
        );
        assert_eq!(hint("1.0 beta"), "fjo package view mycrate '1.0 beta' --type cargo");
        assert_eq!(hint(""), "fjo package view mycrate '' --type cargo");
    }
}

/// `versions`, `link`, `unlink`, `upload` and `delete --all`, run as the binary runs them.
#[cfg(test)]
mod whole_package {
    use std::sync::Arc;

    use forgejo_core::ErrorKind;
    use forgejo_core::context::git::FakeGit;
    use forgejo_core::http::FakeTransport;
    use forgejo_core::http::transport::Canned;

    use crate::cmd::support::testing as t;

    const VERSIONS: &str = r#"[
      {"id":1,"name":"tool","version":"1.1","type":"generic","creator":{"login":"ada"},
       "repository":null},
      {"id":2,"name":"tool","version":"1.0","type":"generic","creator":{"login":"ada"},
       "repository":null}]"#;
    const LINKED: &str = r#"[{"id":1,"name":"tool","version":"1.0","type":"generic",
       "repository":{"full_name":"acme/thing","name":"thing"}}]"#;

    fn run(argv: &[&str], fake: FakeTransport) -> (forgejo_core::Result<()>, Arc<FakeTransport>) {
        let fake = Arc::new(fake);
        let (result, _) = t::run_captured(argv, fake.clone(), FakeGit::not_a_repo);
        (result, fake)
    }

    /// Bug this prevents: `versions` needing `--type` when the name is in only one registry.
    #[test]
    fn versions_infers_the_type() {
        let fake = t::on(t::transport(), "GET", "/api/v1/packages/acme", t::one_page(VERSIONS));
        let fake = Arc::new(fake);
        let (result, out) = t::run_captured(
            &["package", "versions", "tool", "--owner", "acme", "--json", "version"],
            fake.clone(),
            FakeGit::not_a_repo,
        );
        result.unwrap();
        assert_eq!(t::requests(&fake), ["GET /api/v1/packages/acme"]);
        let asked = t::calls(&fake, "GET", "/api/v1/packages/acme");
        assert_eq!(asked[0].query_param("q"), Some("tool"));
        let got: serde_json::Value = serde_json::from_str(&out).unwrap();
        assert_eq!(got, serde_json::json!([{"version":"1.1"},{"version":"1.0"}]));
    }

    /// A name in two registries is two packages: refused, listing the `--type` of each.
    #[test]
    fn versions_refuses_a_name_in_two_registries() {
        let both = r#"[{"id":1,"name":"tool","version":"1.0","type":"generic"},
                       {"id":2,"name":"tool","version":"1.0","type":"npm"}]"#;
        let fake = t::on(t::transport(), "GET", "/api/v1/packages/acme", t::one_page(both));
        let (result, _) = run(&["package", "versions", "tool", "--owner", "acme"], fake);
        let err = result.unwrap_err();
        assert_eq!(err.exit_code(), 2, "{err}");
        let text = err.to_string();
        assert!(text.contains("--type generic") && text.contains("--type npm"), "{text}");
    }

    /// A version is matched as Forgejo looks it up: ignoring case, an exact spelling winning.
    #[test]
    fn a_version_is_found_ignoring_case_without_type() {
        let one = r#"[{"id":1,"name":"tool","version":"v1.0-RC1","type":"generic"}]"#;
        let fake = t::on(t::transport(), "GET", "/api/v1/packages/acme", t::one_page(one));
        let fake = t::on(fake, "DELETE", "/api/v1/packages/acme/generic/tool/v1.0-RC1", t::empty());
        let (result, fake) =
            run(&["package", "delete", "tool", "v1.0-rc1", "--owner", "acme", "--yes"], fake);
        result.unwrap();
        assert_eq!(
            t::requests(&fake).last().map(String::as_str),
            Some("DELETE /api/v1/packages/acme/generic/tool/v1.0-RC1")
        );
    }

    /// Bug this prevents: a destructive suggestion that, pasted, reaches the default instance
    /// rather than the `--host` the command ran against.
    #[test]
    fn suggested_commands_carry_the_host() {
        let both = r#"[{"id":1,"name":"tool","version":"1.0","type":"generic"},
                       {"id":2,"name":"tool","version":"2.0","type":"generic"}]"#;
        let fake = t::on(t::transport(), "GET", "/api/v1/packages/acme", t::one_page(both));
        let (result, _) = run(
            &["package", "delete", "tool", "--owner", "acme", "--host", "forge.test", "--yes"],
            fake,
        );
        let text = result.unwrap_err().to_string();
        assert!(
            text.lines()
                .filter(|l| l.contains("fjo "))
                .all(|l| l.contains("fjo package delete tool") && l.contains(" --host forge.test ")),
            "{text}"
        );
    }

    /// The suggested commands repeat the verb the user ran, not `versions`.
    #[test]
    fn an_ambiguous_type_suggests_the_command_that_was_run() {
        let both = r#"[{"id":1,"name":"tool","version":"1.0","type":"generic"},
                       {"id":2,"name":"tool","version":"1.0","type":"npm"}]"#;
        let fake = t::on(t::transport(), "GET", "/api/v1/packages/acme", t::one_page(both));
        let (result, _) =
            run(&["package", "delete", "tool", "--all", "--owner", "acme", "--yes"], fake);
        let text = result.unwrap_err().to_string();
        assert!(
            text.contains(
                "fjo package delete tool --host forge.test --all --owner acme --type npm"
            ),
            "{text}"
        );
    }

    /// Each registry is its own namespace: a generic `tool` and an npm `Tool` are both what `tool`
    /// can mean (Forgejo finds each ignoring case), so the exact spelling in one does not pick it.
    #[test]
    fn versions_refuses_a_name_two_registries_hold_in_different_case() {
        let both = r#"[{"id":1,"name":"tool","version":"1.0","type":"generic"},
                       {"id":2,"name":"Tool","version":"1.0","type":"npm"},
                       {"id":3,"name":"TOOL","version":"2.0","type":"generic"}]"#;
        let fake = t::on(t::transport(), "GET", "/api/v1/packages/acme", t::one_page(both));
        let (result, _) = run(&["package", "versions", "tool", "--owner", "acme"], fake);
        let err = result.unwrap_err();
        assert_eq!(err.exit_code(), 2, "{err}");
        let text = err.to_string();
        assert!(text.contains("--type generic") && text.contains("--type npm"), "{text}");
    }

    /// Bug this prevents: `link acme-other/thing` silently linking the package to its own
    /// owner's `thing`, since the route carries only the repository's name.
    #[test]
    fn link_refuses_another_owners_repository_without_a_request() {
        let (result, fake) = run(
            &["package", "link", "tool", "other/thing", "--owner", "acme", "--type", "generic"],
            t::transport(),
        );
        let err = result.unwrap_err();
        assert_eq!(err.exit_code(), 2);
        assert!(err.to_string().contains("its own owner (acme)"), "{err}");
        assert!(t::requests(&fake).is_empty(), "{:?}", t::requests(&fake));
    }

    /// An empty owner or name in OWNER/NAME is not a repository, whoever's.
    #[test]
    fn link_refuses_an_empty_owner_or_name() {
        for repo in ["/thing", "acme/", "/"] {
            let (result, fake) = run(
                &["package", "link", "tool", repo, "--owner", "acme", "--type", "generic"],
                t::transport(),
            );
            let err = result.unwrap_err();
            assert!(err.to_string().contains("is not a repository"), "{repo}: {err}");
            assert!(t::requests(&fake).is_empty());
        }
    }

    #[test]
    fn link_sends_the_repository_name_under_the_packages_owner() {
        let fake = t::on(t::transport(), "GET", "/api/v1/packages/acme", t::one_page(VERSIONS));
        let fake =
            t::on(fake, "POST", "/api/v1/packages/acme/generic/tool/-/link/thing", t::empty());
        let (result, fake) = run(
            &["package", "link", "tool", "ACME/thing", "--owner", "acme", "--type", "generic"],
            fake,
        );
        result.unwrap();
        assert_eq!(
            t::requests(&fake).last().map(String::as_str),
            Some("POST /api/v1/packages/acme/generic/tool/-/link/thing")
        );
    }

    /// Linking again is a note with no request; unlinking what shows no link is sent (the link
    /// may be to a repository the caller cannot see), and Forgejo's 400 for "no link" is a note.
    #[test]
    fn a_link_that_is_already_so_sends_nothing() {
        let fake = t::on(t::transport(), "GET", "/api/v1/packages/acme", t::one_page(LINKED));
        let (result, fake) = run(
            &["package", "link", "tool", "thing", "--owner", "acme", "--type", "generic"],
            fake,
        );
        result.unwrap();
        assert_eq!(t::requests(&fake), ["GET /api/v1/packages/acme"]);

        let fake = t::on(t::transport(), "GET", "/api/v1/packages/acme", t::one_page(LINKED));
        let (result, fake) = run(
            &["package", "link", "tool", "other", "--owner", "acme", "--type", "generic"],
            fake,
        );
        let err = result.unwrap_err();
        assert!(err.to_string().contains("unlink it first"), "{err}");
        assert_eq!(t::requests(&fake), ["GET /api/v1/packages/acme"]);

        let fake = t::on(t::transport(), "GET", "/api/v1/packages/acme", t::one_page(VERSIONS));
        // No link shown is not proof of none (Forgejo hides a repository the caller cannot see),
        // so the unlink is sent anyway; Forgejo answers 400 when there is truly none.
        let fake = t::on(
            fake,
            "POST",
            "/api/v1/packages/acme/generic/tool/-/unlink",
            Canned::json(400, r#"{"message":"invalid argument"}"#),
        );
        let (result, fake) =
            run(&["package", "unlink", "tool", "--owner", "acme", "--type", "generic"], fake);
        result.unwrap();
        assert_eq!(
            t::requests(&fake),
            ["GET /api/v1/packages/acme", "POST /api/v1/packages/acme/generic/tool/-/unlink"]
        );
    }

    /// Bug this prevents: "is not linked to a repository", exit 0, for a 400 from something in
    /// front of Forgejo, with the link still there.
    #[test]
    fn a_400_that_is_not_forgejos_does_not_mean_unlinked() {
        for answer in [Canned::html(400, "<h1>400 Bad Request</h1>"), Canned::new(400)] {
            let fake = t::on(t::transport(), "GET", "/api/v1/packages/acme", t::one_page(VERSIONS));
            let fake = t::on(fake, "POST", "/api/v1/packages/acme/generic/tool/-/unlink", answer);
            let (result, _) = run(&["package", "unlink", "tool", "--owner", "acme"], fake);
            assert_eq!(result.unwrap_err().exit_code(), 1);
        }
    }

    /// Bug this prevents: a bare 400 when the package is linked to a repository the caller
    /// cannot see, so no version showed the link.
    #[test]
    fn a_hidden_link_is_explained_on_link() {
        let fake = t::on(t::transport(), "GET", "/api/v1/packages/acme", t::one_page(VERSIONS));
        let fake = t::on(
            fake,
            "POST",
            "/api/v1/packages/acme/generic/tool/-/link/thing",
            Canned::json(400, r#"{"message":"invalid argument"}"#),
        );
        let (result, _) = run(
            &["package", "link", "tool", "thing", "--owner", "acme", "--type", "generic"],
            fake,
        );
        let err = result.unwrap_err();
        let hint = err.ctx.hint.as_deref().unwrap_or_default();
        assert!(
            hint.contains("cannot access") && hint.contains("fjo package unlink tool"),
            "{hint}"
        );
    }

    #[test]
    fn unlink_sends_one_post() {
        let fake = t::on(t::transport(), "GET", "/api/v1/packages/acme", t::one_page(LINKED));
        let fake = t::on(fake, "POST", "/api/v1/packages/acme/generic/tool/-/unlink", t::empty());
        let (result, fake) =
            run(&["package", "unlink", "tool", "--owner", "acme", "--type", "generic"], fake);
        result.unwrap();
        assert_eq!(
            t::requests(&fake).last().map(String::as_str),
            Some("POST /api/v1/packages/acme/generic/tool/-/unlink")
        );
    }

    /// With nobody to type the name, `--all` is refused naming `--yes`; with `--yes`, each version
    /// is deleted on its own, since Forgejo has no route for a whole package, and a version that
    /// cannot be is named without stopping the rest.
    #[test]
    fn delete_all_confirms_by_typed_name_and_deletes_each_version() {
        let argv =
            ["package", "delete", "tool", "--all", "--owner", "acme", "--type", "generic", "--yes"];
        let forge = || t::on(t::transport(), "GET", "/api/v1/packages/acme", t::one_page(VERSIONS));
        let version = |v: &str| format!("/api/v1/packages/acme/generic/tool/{v}");
        let (result, fake) = run(&argv[..argv.len() - 1], forge());
        let err = result.unwrap_err();
        assert_eq!(err.exit_code(), 2);
        let text = err.to_string();
        assert!(text.contains("--yes") && text.contains("all 2 versions of tool"), "{text}");
        assert_eq!(t::requests(&fake), ["GET /api/v1/packages/acme"]);

        let deletes = |fake: &FakeTransport| -> Vec<String> {
            t::requests(fake).into_iter().filter(|r| r.starts_with("DELETE")).collect()
        };
        let both = [format!("DELETE {}", version("1.1")), format!("DELETE {}", version("1.0"))];
        let fake = t::on(forge(), "DELETE", &version("1.1"), t::empty());
        let (result, fake) = run(&argv, t::on(fake, "DELETE", &version("1.0"), t::empty()));
        result.unwrap();
        assert_eq!(deletes(&fake), both);
    }

    const THREE: &str = r#"[{"id":1,"name":"tool","version":"1.2","type":"generic"},
        {"id":2,"name":"tool","version":"1.1","type":"generic"},
        {"id":3,"name":"tool","version":"1.0","type":"generic"}]"#;

    /// `delete tool --all --yes` of [`THREE`], each version's `DELETE` answered in order.
    fn delete_three(answers: [Canned; 3]) -> (forgejo_core::Result<()>, usize) {
        let mut fake = t::on(t::transport(), "GET", "/api/v1/packages/acme", t::one_page(THREE));
        for (version, answer) in ["1.2", "1.1", "1.0"].into_iter().zip(answers) {
            let path = format!("/api/v1/packages/acme/generic/tool/{version}");
            fake = t::on(fake, "DELETE", &path, answer);
        }
        let argv = ["package", "delete", "tool", "--all", "--owner", "acme", "--yes"];
        let (result, fake) = run(&argv, fake);
        (result, t::requests(&fake).iter().filter(|r| r.starts_with("DELETE")).count())
    }

    const AGAIN: &str =
        "fjo package delete tool --host forge.test --owner acme --type generic --all --yes";

    /// Bug this prevents: `delete --all` ending partway without a word of the versions that are
    /// gone for good, whether the failure is one version's or stops them all.
    #[test]
    fn a_delete_all_that_fails_names_the_versions_deleted() {
        let boom = || Canned::json(500, r#"{"message":"RemovePackageVersion"}"#);
        let expired = || Canned::json(401, r#"{"message":"token is expired"}"#);
        for (answers, deleted, sent, exit) in [
            ([t::empty(), boom(), t::empty()], &["1.2", "1.0"][..], 3, 7),
            ([t::empty(), t::empty(), expired()], &["1.2", "1.1"], 3, 4),
            ([t::empty(), expired(), t::empty()], &["1.2"], 2, 4),
        ] {
            let (result, count) = delete_three(answers);
            let err = result.unwrap_err();
            let ErrorKind::PartlyDone { what, done, failed, retry } = err.kind() else {
                panic!("{err:?}")
            };
            let named: Vec<&String> = std::iter::once(what).chain(done).collect();
            let want: Vec<String> =
                deleted.iter().map(|v| format!("tool {v} was deleted")).collect();
            assert_eq!(named, want.iter().collect::<Vec<_>>());
            assert_eq!(failed.len(), 1, "{failed:?}");
            assert_eq!(retry[0].to_string(), AGAIN);
            assert_eq!((count, err.exit_code()), (sent, exit), "{err:?}");
        }
    }

    /// Nothing deleted: each version's failure, and the same command to run again.
    #[test]
    fn a_delete_all_that_deletes_nothing_lists_each_failure() {
        let boom = || Canned::json(500, r#"{"message":"RemovePackageVersion"}"#);
        let (result, _) = delete_three([boom(), boom(), boom()]);
        let err = result.unwrap_err();
        let ErrorKind::TargetsFailed { failed, total, retry, .. } = err.kind() else {
            panic!("{err:?}")
        };
        let names: Vec<&str> = failed.iter().map(|(step, _)| step.as_str()).collect();
        assert_eq!(names, ["delete tool 1.2", "delete tool 1.1", "delete tool 1.0"]);
        assert_eq!((*total, retry.as_ref().map(ToString::to_string).as_deref()), (3, Some(AGAIN)));
    }

    /// Bug this prevents: a listed version someone else deleted meanwhile failing the command
    /// that wanted it gone, and a 404 taken for that while the version is still there: from a
    /// proxy that refuses the `/` in a container's name, or of a version listed again.
    #[test]
    fn a_404_is_a_version_gone_only_when_a_new_listing_leaves_it_out() {
        const APP: &str = r#"[{"id":1,"name":"team/app","version":"1.0","type":"container"}]"#;
        let absent = || Canned::json(404, r#"{"message":"package does not exist"}"#);
        let page = || Canned::html(404, "<h1>404 Not Found</h1>");
        let listed = || t::one_page(APP);
        for (answer, again, lists, code) in [
            (absent(), t::one_page("[]"), 2, 0),
            (absent(), listed(), 2, 5),
            (absent(), Canned::json(403, r#"{"message":"no"}"#), 2, 1),
            (page(), t::one_page("[]"), 1, 5),
        ] {
            let list = "/api/v1/packages/acme";
            let fake = t::transport().on_sequence(t::method("GET"), list, vec![listed(), again]);
            let fake = t::on(fake, "DELETE", &format!("{list}/container/team%2Fapp/1.0"), answer);
            let argv = ["package", "delete", "team/app", "--all", "--owner", "acme", "--yes"];
            let (result, fake) = run(&argv, fake);
            assert_eq!(t::calls(&fake, "GET", list).len(), lists);
            assert_eq!(result.as_ref().map_or_else(|e| e.exit_code(), |()| 0), code, "{result:?}");
            if code == 5 {
                let hint = result.unwrap_err().ctx.hint.clone().unwrap_or_default();
                assert!(hint.contains("proxy") && hint.contains("%2F"), "{hint}");
            }
        }
    }

    /// Bug this prevents: `delete TOOL --all` counting the versions of two Maven packages, `Tool`
    /// and `tool`, as one and sending each `DELETE` to the first of them.
    #[test]
    fn names_that_differ_only_in_case_are_not_one_package() {
        let two = r#"[{"id":1,"name":"Tool","version":"1.0","type":"maven"},
                      {"id":2,"name":"tool","version":"2.0","type":"maven"}]"#;
        let forge = |rows| t::on(t::transport(), "GET", "/api/v1/packages/acme", t::one_page(rows));
        for rest in [
            &["delete", "TOOL", "--all", "--yes"][..],
            &["delete", "TOOL", "1.0", "--yes"],
            &["link", "TOOL", "thing"],
            &["unlink", "TOOL"],
            &["versions", "TOOL"],
            &["view", "TOOL"],
        ] {
            let argv = [&["package"], rest, &["--owner", "acme"]].concat();
            let (result, fake) = run(&argv, forge(two));
            let err = result.unwrap_err();
            assert_eq!(err.exit_code(), 2, "{argv:?}: {err:?}");
            assert!(err.to_string().contains("Tool (maven), tool (maven)"), "{argv:?}: {err}");
            assert_eq!(t::requests(&fake), ["GET /api/v1/packages/acme"], "{argv:?}");
        }

        // Typed as it is spelled, it is that one.
        for how in ["--all", "2.0"] {
            let path = "/api/v1/packages/acme/maven/tool/2.0";
            let fake = t::on(forge(two), "DELETE", path, t::empty());
            let argv = ["package", "delete", "tool", how, "--owner", "acme", "--yes"];
            let (result, fake) = run(&argv, fake);
            result.unwrap();
            let want = ["GET /api/v1/packages/acme".to_owned(), format!("DELETE {path}")];
            assert_eq!(t::requests(&fake), want);
        }
    }

    /// The listing as Forgejo filters it on a database that compares case: `q` against the stored
    /// lookup name, both in lower case but for Maven's, whose `q` keeps its case only with a type.
    fn registry(packages: &'static [(&str, &str)]) -> FakeTransport {
        t::on_fn(t::transport(), "GET", "/api/v1/packages/acme", move |call| {
            let asked = |key| call.query_param(key).unwrap_or_default().to_owned();
            let (kind, q) = (asked("type"), asked("q"));
            let resolved = |name: &str, kind: &str| match kind {
                "maven" => name.to_owned(),
                _ => name.to_lowercase(),
            };
            let rows: Vec<_> = packages
                .iter()
                .filter(|(of, _)| kind.is_empty() || *of == kind)
                .filter(|(of, name)| resolved(name, of).contains(&resolved(&q, &kind)))
                .map(|(of, name)| serde_json::json!({"name": name, "type": of, "version": "1.0"}))
                .collect();
            t::one_page(&serde_json::to_string(&rows).unwrap())
        })
    }

    /// Bug this prevents: `delete Tool` deleting Maven's `tool` for good, because the listing
    /// without a type left Maven's `Tool` out.
    #[test]
    fn a_write_does_not_settle_for_a_name_in_another_case() {
        const TWO: &[(&str, &str)] = &[("maven", "Tool"), ("maven", "tool")];
        const GENERIC: &[(&str, &str)] = &[("generic", "tool")];
        let writes: [&[&str]; 4] = [
            &["delete", "Tool", "--all", "--yes"],
            &["delete", "Tool", "1.0", "--yes"],
            &["link", "Tool", "thing"],
            &["unlink", "Tool"],
        ];
        for (packages, stored) in [(TWO, "tool (maven)"), (GENERIC, "tool (generic)")] {
            for write in writes {
                let argv = [&["package"], write, &["--owner", "acme"]].concat();
                let (result, fake) = run(&argv, registry(packages));
                let err = result.unwrap_err();
                assert_eq!(err.exit_code(), 2, "{argv:?}: {err:?}");
                let text = err.to_string();
                assert!(text.contains(stored) && text.contains("--type"), "{argv:?}: {text}");
                assert_eq!(t::requests(&fake), ["GET /api/v1/packages/acme"], "{argv:?}");
            }
            for read in [&["versions", "Tool"][..], &["view", "Tool"], &["files", "Tool"]] {
                let path = "/api/v1/packages/acme/generic/tool/1.0/files";
                let fake = t::on(registry(packages), "GET", path, Canned::json(200, "[]"));
                let path = "/api/v1/packages/acme/maven/tool/1.0/files";
                let fake = t::on(fake, "GET", path, Canned::json(200, "[]"));
                let argv = [&["package"], read, &["--owner", "acme"]].concat();
                run(&argv, fake).0.unwrap();
            }
        }

        // With its type, Maven's `Tool` is found, and a generic one has no other spelling.
        for (packages, kind, path) in [
            (TWO, "maven", "/api/v1/packages/acme/maven/Tool/1.0"),
            (GENERIC, "generic", "/api/v1/packages/acme/generic/tool/1.0"),
        ] {
            let fake = t::on(registry(packages), "DELETE", path, t::empty());
            let argv = ["package", "delete", "Tool", "--all", "--owner", "acme", "--yes", "--type"];
            let (result, fake) = run(&[&argv[..], &[kind]].concat(), fake);
            result.unwrap();
            assert_eq!(t::calls(&fake, "DELETE", path).len(), 1);
        }

        // Left out altogether, the refusal says where to look.
        let (result, _) =
            run(&["package", "view", "Tool", "--owner", "acme"], registry(&[("maven", "Tool")]));
        let err = result.unwrap_err();
        assert_eq!(err.exit_code(), 5);
        assert!(err.ctx.hint.as_deref().is_some_and(|h| h.contains("--type maven")), "{err:?}");
    }

    #[test]
    fn all_and_a_version_conflict() {
        use clap::Parser as _;
        #[derive(clap::Parser)]
        struct Harness {
            #[command(flatten)]
            args: super::DeleteArgs,
        }
        let err = Harness::try_parse_from(["fjo", "tool", "1.0", "--all"]).err().expect("conflict");
        assert_eq!(err.kind(), clap::error::ErrorKind::ArgumentConflict);
    }

    /// A delete naming no version of a package with several learns about `--all`.
    #[test]
    fn a_delete_of_several_versions_names_all() {
        let fake = t::on(t::transport(), "GET", "/api/v1/packages/acme", t::one_page(VERSIONS));
        let (result, _) = run(&["package", "delete", "tool", "--owner", "acme", "--yes"], fake);
        let err = result.unwrap_err();
        // Every suggested command names the owner, the destructive `--all` one above all: run
        // from another checkout, without it, it would act on a different owner's package.
        let msg = err.to_string();
        assert!(
            msg.contains(
                "fjo package delete tool --host forge.test --all --owner acme --type generic"
            ),
            "{msg}"
        );
        assert!(
            msg.lines().filter(|l| l.contains("fjo package")).all(|l| l.contains("--owner acme")),
            "{msg}"
        );
    }

    fn files_in(dir: &tempfile::TempDir, names: &[&str]) -> Vec<String> {
        names
            .iter()
            .map(|n| {
                let p = dir.path().join(n);
                std::fs::write(&p, format!("{n} payload")).unwrap();
                p.display().to_string()
            })
            .collect()
    }

    fn upload_argv(files: &[String]) -> Vec<&str> {
        let mut argv = vec!["package", "upload", "tool", "1.0"];
        argv.extend(files.iter().map(String::as_str));
        argv.extend(["--owner", "acme"]);
        argv
    }

    const NO_VERSION: &str = r#"{"message":"package does not exist"}"#;

    #[test]
    fn upload_puts_each_file_under_api_packages() {
        let dir = tempfile::tempdir().unwrap();
        let files = files_in(&dir, &["a.bin", "b.bin"]);
        let fake = t::on(
            t::transport(),
            "GET",
            "/api/v1/packages/acme/generic/tool/1.0/files",
            Canned::json(404, NO_VERSION),
        );
        let fake =
            t::on(fake, "PUT", "/api/packages/acme/generic/tool/1.0/a.bin", Canned::new(201));
        let fake =
            t::on(fake, "PUT", "/api/packages/acme/generic/tool/1.0/b.bin", Canned::new(201));
        let fake = Arc::new(fake);
        let (result, out) =
            t::run_captured(&upload_argv(&files), fake.clone(), FakeGit::not_a_repo);
        result.unwrap();
        let puts: Vec<String> =
            t::requests(&fake).into_iter().filter(|r| r.starts_with("PUT")).collect();
        assert_eq!(
            puts,
            [
                "PUT /api/packages/acme/generic/tool/1.0/a.bin",
                "PUT /api/packages/acme/generic/tool/1.0/b.bin"
            ]
        );
        assert!(out.trim_end().ends_with("/acme/-/packages/generic/tool/1.0"), "{out}");
    }

    /// Bug this prevents: half a version uploaded and then a refusal, which cannot be undone
    /// file by file. A name the version holds is refused before the first PUT, ignoring case.
    #[test]
    fn an_existing_file_is_refused_before_any_put() {
        let dir = tempfile::tempdir().unwrap();
        let files = files_in(&dir, &["new.bin", "A.bin"]);
        let fake = t::on(
            t::transport(),
            "GET",
            "/api/v1/packages/acme/generic/tool/1.0/files",
            Canned::json(200, r#"[{"id":1,"name":"a.bin","Size":3}]"#),
        );
        let (result, fake) = run(&upload_argv(&files), fake);
        let err = result.unwrap_err();
        assert_eq!(err.exit_code(), 2);
        let text = err.to_string();
        assert!(text.contains("A.bin already exists") && text.contains("immutable"), "{text}");
        assert!(
            text.contains(
                "fjo package delete tool 1.0 --host forge.test --owner acme --type generic"
            ),
            "{text}"
        );
        assert!(!t::requests(&fake).iter().any(|r| r.starts_with("PUT")));
    }

    #[test]
    fn duplicate_base_names_are_refused() {
        let one = tempfile::tempdir().unwrap();
        let two = tempfile::tempdir().unwrap();
        let mut files = files_in(&one, &["tool.bin"]);
        files.extend(files_in(&two, &["TOOL.bin"]));
        let (result, fake) = run(&upload_argv(&files), t::transport());
        let err = result.unwrap_err();
        assert_eq!(err.exit_code(), 2);
        assert!(err.to_string().contains("would both be stored as"), "{err}");
        assert!(fake.calls().is_empty(), "refused before the runtime");
    }

    #[test]
    fn a_missing_file_is_refused_before_any_request() {
        let (result, fake) =
            run(&upload_argv(&["/nonexistent/fjo/tool.bin".to_owned()]), t::transport());
        assert_eq!(result.unwrap_err().exit_code(), 2);
        assert!(fake.calls().is_empty());
    }

    /// A 409 (a file that arrived between the check and the PUT) reads as the same immutability
    /// refusal, naming the delete that frees the version.
    #[test]
    fn a_409_reads_as_immutable_with_the_delete_command() {
        let dir = tempfile::tempdir().unwrap();
        let files = files_in(&dir, &["a.bin"]);
        let fake = t::on(
            t::transport(),
            "GET",
            "/api/v1/packages/acme/generic/tool/1.0/files",
            Canned::json(404, NO_VERSION),
        );
        let fake = t::on(
            fake,
            "PUT",
            "/api/packages/acme/generic/tool/1.0/a.bin",
            Canned::json(409, r#"{"message":"package file already exists"}"#),
        );
        let (result, _) = run(&upload_argv(&files), fake);
        let err = result.unwrap_err();
        assert_eq!(err.exit_code(), 2);
        assert!(err.to_string().contains("immutable"), "{err}");
        assert!(err.to_string().contains("fjo package delete tool 1.0"), "{err}");
    }

    /// The SHA-256 of what `files_in` writes for `name`.
    fn sha_of(name: &str) -> String {
        use sha2::{Digest, Sha256};
        Sha256::digest(format!("{name} payload")).iter().map(|b| format!("{b:02x}")).collect()
    }

    /// The listing a version holding `name` (as `files_in` wrote it) answers with.
    fn holding(name: &str) -> String {
        format!(
            r#"[{{"name":"{name}","Size":{},"sha256":"{}"}}]"#,
            format!("{name} payload").len(),
            sha_of(name)
        )
    }

    /// Any failure (here a 502 for a PUT that landed) is read against the version's listing: the
    /// same name, size and SHA-256 is this file, so the upload succeeded.
    #[test]
    fn a_failed_put_whose_file_is_stored_after_all_is_success() {
        let dir = tempfile::tempdir().unwrap();
        let files = files_in(&dir, &["a.bin"]);
        let fake = t::transport().on_sequence(
            t::method("GET"),
            "/api/v1/packages/acme/generic/tool/1.0/files",
            vec![Canned::json(404, NO_VERSION), Canned::json(200, holding("a.bin"))],
        );
        let fake = t::on(
            fake,
            "PUT",
            "/api/packages/acme/generic/tool/1.0/a.bin",
            Canned::json(502, r#"{"message":"bad gateway"}"#),
        );
        let (result, fake) = run(&upload_argv(&files), fake);
        result.unwrap();
        assert_eq!(t::calls(&fake, "PUT", "/api/packages/acme/generic/tool/1.0/a.bin").len(), 1);
    }

    /// Bug this prevents: a 200 or a redirect from something in front of the registry printed as
    /// an upload, for a file the version does not hold.
    #[test]
    fn an_answer_other_than_created_is_not_an_upload() {
        let dir = tempfile::tempdir().unwrap();
        let files = files_in(&dir, &["a.bin"]);
        for answer in [
            Canned::html(200, "<h1>Sign in</h1>"),
            Canned::new(303).with_header("location", "https://sso.example.org/in"),
        ] {
            let fake = t::on(
                t::transport(),
                "GET",
                "/api/v1/packages/acme/generic/tool/1.0/files",
                Canned::json(404, NO_VERSION),
            );
            let fake = t::on(fake, "PUT", "/api/packages/acme/generic/tool/1.0/a.bin", answer);
            let (result, out) =
                t::run_captured(&upload_argv(&files), Arc::new(fake), FakeGit::not_a_repo);
            let err = result.unwrap_err();
            assert_eq!(err.exit_code(), 1, "{err:?}");
            assert!(out.is_empty(), "{out}");
        }
    }

    /// Bug this prevents: the recovery check comparing the listing with the SHA-256 read before
    /// the run's first request. A file rewritten after that read is sent as it is at the PUT, so
    /// a failed PUT that landed holds the new content, and judging it by the old hash reported a
    /// stored upload as a clash. The hash is read again right before the PUT.
    #[test]
    fn a_file_rewritten_before_its_put_is_judged_by_what_was_sent() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        let dir = tempfile::tempdir().unwrap();
        let files = files_in(&dir, &["a.bin"]);
        let path = std::path::PathBuf::from(&files[0]);
        let listings = AtomicUsize::new(0);
        let fake = t::on_fn(
            t::transport(),
            "GET",
            "/api/v1/packages/acme/generic/tool/1.0/files",
            move |_| {
                if listings.fetch_add(1, Ordering::SeqCst) == 0 {
                    // Rewritten after fjo hashed it, before the PUT reads it.
                    std::fs::write(&path, "b.bin payload").unwrap();
                    return Canned::json(404, NO_VERSION);
                }
                Canned::json(
                    200,
                    format!(
                        r#"[{{"name":"a.bin","Size":{},"sha256":"{}"}}]"#,
                        "b.bin payload".len(),
                        sha_of("b.bin")
                    ),
                )
            },
        );
        let fake = t::on(
            fake,
            "PUT",
            "/api/packages/acme/generic/tool/1.0/a.bin",
            Canned::json(502, r#"{"message":"bad gateway"}"#),
        );
        let (result, _) = run(&upload_argv(&files), fake);
        result.unwrap();
    }

    /// A re-run after a partial upload converges: a file the version already holds with the
    /// same size and SHA-256 is skipped, not refused, and only the rest is sent.
    #[test]
    fn a_file_already_stored_unchanged_is_skipped() {
        let dir = tempfile::tempdir().unwrap();
        let files = files_in(&dir, &["a.bin", "b.bin"]);
        let fake = t::on(
            t::transport(),
            "GET",
            "/api/v1/packages/acme/generic/tool/1.0/files",
            Canned::json(200, holding("a.bin")),
        );
        let fake =
            t::on(fake, "PUT", "/api/packages/acme/generic/tool/1.0/b.bin", Canned::new(201));
        let (result, fake) = run(&upload_argv(&files), fake);
        result.unwrap();
        assert!(t::calls(&fake, "PUT", "/api/packages/acme/generic/tool/1.0/a.bin").is_empty());
        assert_eq!(t::calls(&fake, "PUT", "/api/packages/acme/generic/tool/1.0/b.bin").len(), 1);
    }

    /// The same name and size with another SHA-256 is a different file: the immutable refusal,
    /// before anything is sent.
    #[test]
    fn a_stored_file_with_another_digest_is_refused() {
        let dir = tempfile::tempdir().unwrap();
        let files = files_in(&dir, &["a.bin"]);
        let other = holding("a.bin").replace(&sha_of("a.bin"), &"0".repeat(64));
        let fake = t::on(
            t::transport(),
            "GET",
            "/api/v1/packages/acme/generic/tool/1.0/files",
            Canned::json(200, other),
        );
        let (result, fake) = run(&upload_argv(&files), fake);
        let err = result.unwrap_err();
        assert!(err.to_string().contains("immutable"), "{err}");
        assert!(fake.calls().iter().all(|c| c.method != "PUT"), "{:?}", fake.calls());
    }

    /// Bug this prevents: a failure on the second file leaving the user unsure what the version
    /// now holds. It is a `PartlyDone` naming the stored file and the command for the rest, and
    /// it keeps the failed request and its exit class.
    #[test]
    fn a_failure_midway_lists_what_is_already_stored() {
        let dir = tempfile::tempdir().unwrap();
        let files = files_in(&dir, &["a.bin", "b.bin"]);
        let fake = t::on(
            t::transport(),
            "GET",
            "/api/v1/packages/acme/generic/tool/1.0/files",
            Canned::json(404, NO_VERSION),
        );
        let fake =
            t::on(fake, "PUT", "/api/packages/acme/generic/tool/1.0/a.bin", Canned::new(201));
        let fake = t::on(
            fake,
            "PUT",
            "/api/packages/acme/generic/tool/1.0/b.bin",
            Canned::json(500, r#"{"message":"disk full"}"#),
        );
        let (result, fake) = run(&upload_argv(&files), fake);
        let err = result.unwrap_err();
        assert_eq!(err.exit_code(), 7, "a server error's class: {err}");
        let ErrorKind::PartlyDone { done, failed, retry, .. } = err.kind() else {
            panic!("{err:?}")
        };
        assert_eq!(done, &["stored a.bin"]);
        assert_eq!(failed[0].0, "upload b.bin");
        assert_eq!(
            failed[0].1.request.as_deref(),
            Some("PUT /api/packages/acme/generic/tool/1.0/b.bin")
        );
        let retry = retry[0].to_string();
        assert!(retry.starts_with("fjo package upload tool 1.0 "), "{retry}");
        assert!(retry.contains("b.bin --host forge.test --owner acme"), "{retry}");
        assert_eq!(t::calls(&fake, "PUT", "/api/packages/acme/generic/tool/1.0/b.bin").len(), 1);
    }

    /// A 409 after one file is stored: another file is under that name now, so the retry
    /// leaves it out (it would be refused the same way) and names only the files after it.
    #[test]
    fn a_partial_409_prints_no_futile_retry() {
        let dir = tempfile::tempdir().unwrap();
        let files = files_in(&dir, &["a.bin", "b.bin", "c.bin"]);
        let fake = t::on(
            t::transport(),
            "GET",
            "/api/v1/packages/acme/generic/tool/1.0/files",
            Canned::json(404, NO_VERSION),
        );
        let fake =
            t::on(fake, "PUT", "/api/packages/acme/generic/tool/1.0/a.bin", Canned::new(201));
        let fake = t::on(
            fake,
            "PUT",
            "/api/packages/acme/generic/tool/1.0/b.bin",
            Canned::json(409, r#"{"message":"package file already exists"}"#),
        );
        let (result, _) = run(&upload_argv(&files), fake);
        let err = result.unwrap_err();
        let ErrorKind::PartlyDone { retry, failed, .. } = err.kind() else { panic!("{err:?}") };
        assert_eq!(retry.len(), 1, "{retry:?}");
        let retry = retry[0].to_string();
        assert!(retry.contains("c.bin --host") && !retry.contains("b.bin"), "{retry}");
        assert!(failed[0].1.reason.contains("immutable"), "{failed:?}");
    }

    /// A refusal partway keeps its hint: a 413 after one file is stored still says why.
    #[test]
    fn a_partial_failure_keeps_the_failed_steps_hint() {
        let dir = tempfile::tempdir().unwrap();
        let files = files_in(&dir, &["a.bin", "b.bin"]);
        let fake = t::on(
            t::transport(),
            "GET",
            "/api/v1/packages/acme/generic/tool/1.0/files",
            Canned::json(404, NO_VERSION),
        );
        let fake =
            t::on(fake, "PUT", "/api/packages/acme/generic/tool/1.0/a.bin", Canned::new(201));
        let fake = t::on(
            fake,
            "PUT",
            "/api/packages/acme/generic/tool/1.0/b.bin",
            Canned::json(413, r#"{"message":"too large"}"#),
        );
        let (result, _) = run(&upload_argv(&files), fake);
        let err = result.unwrap_err();
        let ErrorKind::PartlyDone { failed, .. } = err.kind() else { panic!("{err:?}") };
        assert!(
            failed[0].1.hint.as_deref().is_some_and(|h| h.contains("quota") && h.contains("proxy"))
        );
    }

    /// Bug this prevents: a command to run again after a redirect, which is redirected again.
    #[test]
    fn a_redirect_partway_prints_no_retry() {
        let dir = tempfile::tempdir().unwrap();
        let files = files_in(&dir, &["a.bin", "b.bin", "c.bin"]);
        let path = "/api/v1/packages/acme/generic/tool/1.0/files";
        let fake = t::on(t::transport(), "GET", path, Canned::json(200, holding("a.bin")));
        let answer = Canned::new(307).with_header("location", "https://sso.example.org/in");
        let fake = t::on(fake, "PUT", "/api/packages/acme/generic/tool/1.0/b.bin", answer);
        let (result, _) = run(&upload_argv(&files), fake);
        let err = result.unwrap_err();
        let ErrorKind::PartlyDone { retry, failed, .. } = err.kind() else { panic!("{err:?}") };
        assert!(retry.is_empty(), "{retry:?}");
        assert!(failed[0].1.hint.as_deref().is_some_and(|h| h.contains("sso.example.org")));
    }

    /// Bug this prevents: a file over the registry's quota, a 403, reported as a missing
    /// permission with a command that is refused the same way every time.
    #[test]
    fn an_upload_over_a_limit_says_which_and_offers_only_what_can_go_in() {
        let dir = tempfile::tempdir().unwrap();
        let files = files_in(&dir, &["a.bin", "b.bin", "c.bin"]);
        for (status, said, says) in [
            (403, "maximum allowed package type size exceeded", "LIMIT_SIZE_GENERIC"),
            (403, "maximum allowed package storage quota exceeded", "LIMIT_TOTAL_OWNER_SIZE"),
            (403, "maximum allowed package count exceeded", "LIMIT_TOTAL_OWNER_COUNT"),
            (413, "quota exceeded", "over its storage quota"),
        ] {
            let mut answer = Canned::new(status);
            answer.body = said.into();
            for stored in [false, true] {
                let fake = t::on(
                    t::transport(),
                    "GET",
                    "/api/v1/packages/acme/generic/tool/1.0/files",
                    if stored {
                        Canned::json(200, holding("a.bin"))
                    } else {
                        Canned::json(404, NO_VERSION)
                    },
                );
                let refused = if stored { "b.bin" } else { "a.bin" };
                let path = format!("/api/packages/acme/generic/tool/1.0/{refused}");
                let (result, _) =
                    run(&upload_argv(&files), t::on(fake, "PUT", &path, answer.clone()));
                let err = result.unwrap_err();
                let hint = match err.kind() {
                    ErrorKind::PartlyDone { failed, retry, .. } => {
                        let retry: Vec<String> = retry.iter().map(ToString::to_string).collect();
                        match says {
                            // One file's limit: the file after it is offered, without it.
                            "LIMIT_SIZE_GENERIC" => {
                                let [cmd] = &retry[..] else { panic!("{retry:?}") };
                                assert!(cmd.contains("c.bin") && !cmd.contains("b.bin"), "{cmd}");
                            }
                            _ => assert!(retry.is_empty(), "{retry:?}"),
                        }
                        assert!(stored);
                        failed[0].1.hint.clone()
                    }
                    _ => {
                        assert!(!stored, "{err:?}");
                        let hint = err.ctx.hint.clone().unwrap_or_default();
                        let offered = hint.contains("fjo package upload") && hint.contains("b.bin");
                        assert_eq!(offered, says == "LIMIT_SIZE_GENERIC", "{hint}");
                        Some(hint)
                    }
                };
                assert!(hint.as_deref().is_some_and(|h| h.contains(says)), "{said}: {hint:?}");
            }
        }
    }

    /// The registry answers a working token without `write:package` with 401; that is a scope
    /// problem, not a rejected token.
    #[test]
    fn a_401_with_a_working_token_names_write_package() {
        let dir = tempfile::tempdir().unwrap();
        let files = files_in(&dir, &["a.bin"]);
        let fake = t::on(
            t::transport(),
            "GET",
            "/api/v1/packages/acme/generic/tool/1.0/files",
            Canned::json(404, NO_VERSION),
        );
        let fake =
            t::on(fake, "PUT", "/api/packages/acme/generic/tool/1.0/a.bin", Canned::new(401));
        let fake =
            t::on(fake, "GET", "/api/v1/user", Canned::json(200, r#"{"id":1,"login":"ada"}"#));
        let (result, _) = run(&upload_argv(&files), fake);
        let err = result.unwrap_err();
        assert!(
            matches!(err.kind(), ErrorKind::InsufficientScope { needed, .. } if needed == &["write:package"]),
            "{err:?}"
        );
    }

    /// A 404 from the PUT (an owner typo, a registry switched off) is explained, not bare: the
    /// files listing's 404 only meant "a new version".
    #[test]
    fn a_404_from_the_upload_names_the_owner() {
        let dir = tempfile::tempdir().unwrap();
        let files = files_in(&dir, &["a.bin"]);
        let fake = t::on(
            t::transport(),
            "GET",
            "/api/v1/packages/acme/generic/tool/1.0/files",
            Canned::json(404, NO_VERSION),
        );
        let fake = t::on(
            fake,
            "PUT",
            "/api/packages/acme/generic/tool/1.0/a.bin",
            Canned::json(404, r#"{"message":"user does not exist"}"#),
        );
        let (result, _) = run(&upload_argv(&files), fake);
        let err = result.unwrap_err();
        let hint = err.ctx.hint.as_deref().unwrap_or_default();
        assert_eq!(err.to_string(), "there is no user or organization acme (HTTP 404)");
        assert!(hint.contains("check the owner \"acme\""), "{err:?}");
    }

    /// Bug this prevents: a CI token scoped to packages only, which `GET /user` answers with a
    /// 403 (no `read:user`), read as rejected rather than as missing `write:package`.
    #[test]
    fn a_401_with_a_token_that_cannot_read_the_user_still_names_write_package() {
        let dir = tempfile::tempdir().unwrap();
        let files = files_in(&dir, &["a.bin"]);
        let fake = t::on(
            t::transport(),
            "GET",
            "/api/v1/packages/acme/generic/tool/1.0/files",
            Canned::json(404, NO_VERSION),
        );
        let fake =
            t::on(fake, "PUT", "/api/packages/acme/generic/tool/1.0/a.bin", Canned::new(401));
        let fake = t::on(
            fake,
            "GET",
            "/api/v1/user",
            Canned::json(
                403,
                r#"{"message":"token does not have at least one of required scope(s): [read:user]"}"#,
            ),
        );
        let (result, _) = run(&upload_argv(&files), fake);
        let err = result.unwrap_err();
        assert!(
            matches!(err.kind(), ErrorKind::InsufficientScope { needed, .. } if needed == &["write:package"]),
            "{err:?}"
        );
    }

    /// Bug this prevents: outside a checkout with no `--owner`, a token scoped to packages only
    /// failing at `GET /user` (no `read:user`) with nothing to say that naming the owner avoids
    /// that request altogether.
    #[test]
    fn an_owner_the_token_cannot_look_up_asks_for_owner() {
        let dir = tempfile::tempdir().unwrap();
        let files = files_in(&dir, &["a.bin"]);
        let scope =
            r#"{"message":"token does not have at least one of required scope(s): [read:user]"}"#;
        for (argv, flag) in [
            (vec!["package", "upload", "tool", "1.0", files[0].as_str()], "--owner OWNER"),
            (vec!["package", "list"], "fjo package list OWNER"),
        ] {
            let fake = t::on(t::transport(), "GET", "/api/v1/user", Canned::json(403, scope));
            let (result, fake) = run(&argv, fake);
            let err = result.unwrap_err();
            let shown = forgejo_core::error::render::render(
                &err,
                forgejo_core::error::render::Color::Never,
            );
            assert!(shown.contains(flag), "{argv:?}: {shown}");
            assert!(t::requests(&fake).iter().all(|r| !r.starts_with("PUT")), "{argv:?}");
        }
    }

    /// A 401 is a token that is not valid at all: naming the owner would not help, so the hint
    /// is the server's own.
    #[test]
    fn a_rejected_token_gets_no_owner_hint() {
        let fake = t::on(
            t::transport(),
            "GET",
            "/api/v1/user",
            Canned::json(401, r#"{"message":"token is required"}"#),
        );
        let (result, _) = run(&["package", "list"], fake);
        let err = result.unwrap_err();
        let shown =
            forgejo_core::error::render::render(&err, forgejo_core::error::render::Color::Never);
        assert!(!shown.contains("name the owner"), "{shown}");
    }

    /// Bug this prevents: a file name the registry refuses stopping an upload after earlier files
    /// were stored, leaving a version that cannot change and a retry that fails the same way.
    #[test]
    fn a_file_name_the_registry_refuses_is_refused_before_any_request() {
        let dir = tempfile::tempdir().unwrap();
        let files = files_in(&dir, &["a.bin", "café.bin"]);
        let (result, fake) = run(&upload_argv(&files), t::transport());
        let err = result.unwrap_err();
        assert_eq!(err.exit_code(), 2, "{err}");
        assert!(err.to_string().contains("café.bin"), "{err}");
        assert!(t::requests(&fake).is_empty(), "{:?}", t::requests(&fake));
    }

    /// Forgejo reads `Sudo` only on `/api/v1`, so the file would be stored as the token's own user:
    /// refused before the version is even looked at.
    #[test]
    fn an_upload_as_somebody_else_is_refused_before_any_request() {
        let dir = tempfile::tempdir().unwrap();
        let files = files_in(&dir, &["a.bin"]);
        let mut argv = upload_argv(&files);
        argv.extend(["--sudo", "bob"]);
        let (result, fake) = run(&argv, t::transport());
        let err = result.unwrap_err();
        assert_eq!(err.exit_code(), 2, "{err}");
        assert!(err.to_string().contains("does not take --sudo"), "{err}");
        assert!(t::requests(&fake).is_empty(), "{:?}", t::requests(&fake));
    }

    /// Bug this prevents: a dry run of `upload` opening every file to hash it, so a file that is
    /// not readable yet (or is huge) failed or slowed the preview. Only the listing is read.
    #[cfg(unix)]
    #[test]
    fn a_dry_run_upload_never_opens_the_files() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let files = files_in(&dir, &["a.bin", "b.bin"]);
        for f in &files {
            std::fs::set_permissions(f, std::fs::Permissions::from_mode(0o000)).unwrap();
        }
        if std::fs::File::open(&files[0]).is_ok() {
            // Running as root: permissions do not stop a read, so there is nothing to show.
            return;
        }
        // `a.bin` is held with the same size: a dry run cannot tell, so it is previewed as sent.
        let fake = t::on(
            t::transport(),
            "GET",
            "/api/v1/packages/acme/generic/tool/1.0/files",
            Canned::json(200, holding("a.bin")),
        );
        let mut argv = upload_argv(&files);
        argv.push("--dry-run");
        let (result, fake) = run(&argv, fake);
        result.unwrap();
        assert_eq!(t::requests(&fake), ["GET /api/v1/packages/acme/generic/tool/1.0/files"]);
    }

    /// Bug this prevents: a preview printing the address of a version it did not make. A re-run
    /// with nothing left to send prints it, previewed or not: the version is there.
    #[test]
    fn only_a_version_that_holds_the_files_has_its_address_printed() {
        let dir = tempfile::tempdir().unwrap();
        let files = files_in(&dir, &["a.bin"]);
        for (listing, dry, printed) in [
            (Canned::json(404, NO_VERSION), true, false),
            (Canned::json(404, NO_VERSION), false, true),
            (Canned::json(200, holding("a.bin")), false, true),
        ] {
            let path = "/api/v1/packages/acme/generic/tool/1.0/files";
            let fake = t::on(t::transport(), "GET", path, listing);
            let put = "/api/packages/acme/generic/tool/1.0/a.bin";
            let fake = Arc::new(t::on(fake, "PUT", put, Canned::new(201)));
            let mut argv = upload_argv(&files);
            argv.extend(dry.then_some("--dry-run"));
            let (result, out) = t::run_captured(&argv, fake, FakeGit::not_a_repo);
            result.unwrap();
            assert_eq!(out.contains("/acme/-/packages/generic/tool/1.0"), printed, "{dry}: {out}");
        }
    }
}

#[cfg(test)]
mod generic_names {
    use super::{GenericName, GenericVersion, generic_file_name_ok};

    /// The generic registry's own rules (Forgejo's `isValidPackageName`, `isValidFileName` and its
    /// version check), so nothing it would refuse starts an upload.
    #[test]
    fn names_versions_and_file_names_follow_the_registry() {
        for ok in ["tool", "my-tool_1.0+x", "a", "7"] {
            assert!(ok.parse::<GenericName>().is_ok(), "{ok}");
        }
        for bad in ["", "..", "-", "my tool", "café", "a/b", "-tool"] {
            assert!(bad.parse::<GenericName>().is_err(), "{bad}");
        }
        assert!("1.0 beta".parse::<GenericVersion>().is_ok());
        for bad in ["", " 1.0", "1.0 ", ".", "..", "%2e%2e", "..;x", "1.0/x", "-rc1"] {
            assert!(bad.parse::<GenericVersion>().is_err(), "{bad:?}");
        }
        // A file name that decodes to `.` or `..` is refused before any upload starts.
        let dir = tempfile::tempdir().unwrap();
        let fine = dir.path().join("a.bin");
        std::fs::write(&fine, b"x").unwrap();
        for bad in ["%2e%2e", "..;", ".;"] {
            let path = dir.path().join(bad);
            std::fs::write(&path, b"x").unwrap();
            let err = super::upload_files(&[fine.clone(), path]).unwrap_err();
            assert_eq!(err.exit_code(), 2, "{bad}: {err}");
            assert!(err.to_string().contains("request path"), "{bad}: {err}");
        }
        for ok in ["a.bin", "tool (linux) [x86_64]~{1}!@#$%^&.tar.gz", "a b"] {
            assert!(generic_file_name_ok(ok), "{ok}");
        }
        for bad in ["", ".", "..", " a", "a ", "café.bin", "a?b", "a'b"] {
            assert!(!generic_file_name_ok(bad), "{bad:?}");
        }
    }
}

/// The whole output contract of every leaf, as the binary runs it.
#[cfg(test)]
mod output_contract {
    use std::sync::Arc;

    use crate::cmd::support::testing as t;

    const PACKAGES: &str = r#"[
      {"id":1,"name":"mycrate","version":"1.2.3","type":"cargo","created_at":null,
       "creator":{"login":"alice"},
       "html_url":"https://git.example.org/acme/-/packages/cargo/mycrate/1.2.3",
       "repository":{"full_name":"acme/thing","name":"thing","id":9,"owner":{"login":"acme"}}},
      {"id":2,"name":"web","version":"sha-abc","type":"container","created_at":null,
       "html_url":"https://git.example.org/acme/-/packages/container/web/sha-abc",
       "repository":null}
    ]"#;
    const ONE: &str = r#"{"id":1,"name":"mycrate","version":"1.2.3","type":"cargo",
       "created_at":null,"html_url":"https://git.example.org/acme/-/packages/cargo/mycrate/1.2.3",
       "owner":{"login":"acme"},"creator":{"login":"alice"},
       "repository":{"full_name":"acme/thing","name":"thing","id":9,"owner":{"login":"acme"}}}"#;
    const FILES: &str = r#"[{"id":1,"name":"mycrate-1.2.3.crate","Size":20480,
       "sha256":"0123456789abcdef0123456789abcdef","md5":"","sha1":"","sha512":""}]"#;

    /// Human (piped), `--json <fields>`, `--jq`, bare `--json`, and the empty lists, per leaf.
    #[test]
    fn every_leaf_in_every_output_mode() {
        use forgejo_core::http::transport::Canned;
        let fake = t::on(t::transport(), "GET", "/api/v1/packages/acme", t::one_page(PACKAGES));
        let fake = t::on(fake, "GET", "/api/v1/packages/nobody", t::one_page("[]"));
        let fake =
            t::on(fake, "GET", "/api/v1/packages/acme/cargo/mycrate/1.2.3", Canned::json(200, ONE));
        let fake = t::on(
            fake,
            "GET",
            "/api/v1/packages/acme/cargo/mycrate/1.2.3/files",
            Canned::json(200, FILES),
        );
        let fake = t::on(
            fake,
            "GET",
            "/api/v1/packages/acme/cargo/empty/0.1.0",
            Canned::json(200, r#"{"id":3,"name":"empty","version":"0.1.0","type":"cargo"}"#),
        );
        let fake = t::on(
            fake,
            "GET",
            "/api/v1/packages/acme/cargo/empty/0.1.0/files",
            Canned::json(200, "[]"),
        );
        let view: &[&str] = &["mycrate", "1.2.3", "--owner", "acme", "--type", "cargo"];
        let with = |verb: &'static str, extra: &[&'static str]| -> Vec<&'static str> {
            let mut v = vec!["package", verb];
            v.extend_from_slice(view);
            v.extend_from_slice(extra);
            v
        };
        let runs = [
            vec!["package", "list", "acme"],
            vec!["package", "list", "acme", "--json", "name,version"],
            vec!["package", "list", "acme", "--jq", ".[].name"],
            vec!["package", "list", "acme", "--json"],
            vec!["package", "list", "nobody"],
            vec!["package", "list", "nobody", "--json", "name"],
            vec!["package", "versions", "mycrate", "--owner", "acme", "--type", "cargo"],
            vec![
                "package",
                "versions",
                "mycrate",
                "--owner",
                "acme",
                "--type",
                "cargo",
                "--json",
                "version,creator",
            ],
            vec!["package", "versions", "mycrate", "--json"],
            with("view", &[]),
            with("view", &["--json", "name,type"]),
            with("view", &["--jq", ".html_url"]),
            with("view", &["--json"]),
            with("files", &[]),
            with("files", &["--json", "name,Size"]),
            with("files", &["--jq", ".[].sha256"]),
            with("files", &["--json"]),
            vec!["package", "files", "empty", "0.1.0", "--owner", "acme", "--type", "cargo"],
            vec![
                "package", "files", "empty", "0.1.0", "--owner", "acme", "--type", "cargo",
                "--json", "name",
            ],
        ];
        let runs: Vec<&[&str]> = runs.iter().map(Vec::as_slice).collect();
        insta::assert_snapshot!(t::output_report(
            &runs,
            &Arc::new(fake),
            forgejo_core::context::git::FakeGit::not_a_repo
        ));
    }

    /// Bug this prevents: the next commands `package view`, an ambiguous name and a missing
    /// package print being hand-built without `--host` (or the owner and type), so pasted
    /// elsewhere they reach another instance, or another owner's package.
    #[test]
    fn the_hints_name_the_package_on_this_instance() {
        use forgejo_core::http::transport::Canned;
        let two = r#"[{"id":1,"name":"-rc","version":"1.0","type":"cargo"},
                      {"id":2,"name":"-rc","version":"2.0","type":"cargo"}]"#;
        let fake = t::on(t::transport(), "GET", "/api/v1/packages/acme", t::one_page(two));
        let fake =
            t::on(fake, "GET", "/api/v1/packages/acme/cargo/mycrate/1.2.3", Canned::json(200, ONE));
        let fake = Arc::new(t::on(
            fake,
            "GET",
            "/api/v1/packages/acme/cargo/gone/1.0",
            Canned::json(404, r#"{"message":"not found"}"#),
        ));
        let git = forgejo_core::context::git::FakeGit::not_a_repo;

        crate::runtime::testing::draw_for(crate::output::Term::tty(100));
        let argv = ["package", "view", "mycrate", "1.2.3", "--owner", "acme", "--type", "cargo"];
        let (result, out) = t::run_captured(&argv, Arc::clone(&fake), git);
        result.unwrap();
        assert!(
            out.contains(
                "`fjo package files mycrate 1.2.3 --host forge.test --owner acme --type cargo`"
            ),
            "{out}"
        );

        let ambiguous = t::run_argv(
            &["package", "view", "--owner", "acme", "--", "-rc"],
            Arc::clone(&fake),
            git,
        )
        .unwrap_err()
        .to_string();
        assert!(
            ambiguous.contains(
                "fjo package view --host forge.test --owner acme --type cargo -- -rc 1.0"
            ),
            "{ambiguous}"
        );

        let argv = ["package", "view", "gone", "1.0", "--owner", "acme", "--type", "cargo"];
        let missing = t::run_argv(&argv, Arc::clone(&fake), git).unwrap_err();
        let missing = forgejo_core::error::render::render(
            &missing,
            forgejo_core::error::render::Color::Never,
        );
        assert!(missing.contains("`fjo package list acme --host forge.test`"), "{missing}");
    }
}
