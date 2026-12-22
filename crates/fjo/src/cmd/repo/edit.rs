//! `fjo repo edit` and `fjo repo rename`.
//!
//! # Only what was asked for
//!
//! `PATCH /repos/{owner}/{repo}` is documented — by Forgejo, and in the generated method's own doc
//! comment — as *"Only fields that are set will be changed."* In Forgejo's Go source those fields
//! are pointers, and an absent key means "leave it alone".
//!
//! [`forgejo_model::EditRepoOption`] says the same thing in Rust: every non-required property of a
//! request body is `Option<T>` with `skip_serializing_if = "Option::is_none"`, so `None` is an
//! absent key and `Some(v)` is a key with a value. That is a three-way distinction, and all three
//! are reachable from the command line: `--enable-wiki` is `Some(true)`, `--disable-wiki` is
//! `Some(false)`, and naming neither is `None`. Clearing a text field is the same mechanism —
//! `--description ''` sends `"description": ""` and blanks it, while omitting `--description`
//! sends nothing.
//!
//! This module used to assemble a `serde_json::Map` by hand, because the model's booleans were
//! plain `bool` and `EditRepoOption { archived: true, ..Default::default() }` serialised to a body
//! that *also* said `has_issues: false`, `has_wiki: false`, `allow_squash_merge: false`, … —
//! archiving a repository would have turned off every unit and every merge style in it. The
//! emitter now distinguishes request bodies from responses, so the typed model is correct here and
//! the hand-built body is gone. The first test below is kept as the regression net: if the emitter
//! ever reverts, it fails before anybody's repository does.

use clap::Args as ClapArgs;
use forgejo_client::Api;
use forgejo_core::Result;
use forgejo_core::types::RepoSlug;
use forgejo_model::{EditRepoOption, Repository};

use super::applied;
use super::settings::{self, Settings, toggle};
use crate::args::{MergeStyleUnit, RepoArg};
use crate::cmd::support::usage;
use crate::cmd::support::{self, Compare, Emit, SetEdit};
use crate::global::GlobalOpts;
use crate::runtime::Runtime;

#[derive(Debug, ClapArgs)]
#[command(long_about = "\
Change repository settings.

Only specified settings are changed, and one that Forgejo passes over is an
error. Use paired flags such as --enable-issues and --disable-issues to turn
features on or off.

  fjo repo edit --description 'A thing that does things'
  fjo repo edit --default-branch main --delete-branch-on-merge
  fjo repo edit them/proj --visibility private --disable-wiki
  fjo repo edit --disallow-merge-style merge --allow-merge-style squash
  fjo repo edit --enable-projects --autodetect-manual-merge
  fjo repo edit --external-tracker https://bugs.example.org --external-tracker-style numeric
  fjo repo edit me/mirror --mirror-interval 8h --mirror-prune")]
pub struct Args {
    /// `owner/name`, a bare name in your own account, or a URL
    #[arg(value_name = "REPOSITORY")]
    pub repo: Option<RepoArg>,

    /// One-line description
    #[arg(long, value_name = "TEXT")]
    pub description: Option<String>,

    /// Homepage URL
    #[arg(long, value_name = "URL")]
    pub website: Option<String>,

    /// Branch new pull requests target by default
    #[arg(long, value_name = "BRANCH", value_parser = crate::args::ref_name)]
    pub default_branch: Option<String>,

    /// public or private
    #[arg(long, value_name = "WHEN", value_enum)]
    pub visibility: Option<Visibility>,

    /// Merge style Forgejo offers first
    #[arg(long, value_name = "STYLE", value_enum)]
    pub default_merge_style: Option<DefaultMergeStyle>,

    /// Delete the head branch after a merge, by default
    #[arg(long, conflicts_with = "keep_branch_on_merge")]
    pub delete_branch_on_merge: bool,

    /// Keep the head branch after a merge, by default
    #[arg(long)]
    pub keep_branch_on_merge: bool,

    /// Turn the issue tracker on
    #[arg(long, conflicts_with = "disable_issues")]
    pub enable_issues: bool,
    /// Turn the issue tracker off
    #[arg(long)]
    pub disable_issues: bool,

    /// Turn the wiki on
    #[arg(long, conflicts_with = "disable_wiki")]
    pub enable_wiki: bool,
    /// Turn the wiki off
    #[arg(long)]
    pub disable_wiki: bool,

    /// Turn pull requests on
    #[arg(long, conflicts_with = "disable_pull_requests")]
    pub enable_pull_requests: bool,
    /// Turn pull requests off
    #[arg(long)]
    pub disable_pull_requests: bool,

    /// Turn Forgejo Actions on
    #[arg(long, conflicts_with = "disable_actions")]
    pub enable_actions: bool,
    /// Turn Forgejo Actions off
    #[arg(long)]
    pub disable_actions: bool,

    /// Turn releases on
    #[arg(long, conflicts_with = "disable_releases")]
    pub enable_releases: bool,
    /// Turn releases off
    #[arg(long)]
    pub disable_releases: bool,

    /// Make it a template repository
    ///
    /// `--template` is reserved for output formatting.
    #[arg(long = "as-template", conflicts_with = "no_template")]
    pub template: bool,
    /// Stop it being a template repository
    #[arg(long)]
    pub no_template: bool,

    /// Turn the project boards on
    #[arg(long, conflicts_with = "disable_projects")]
    pub enable_projects: bool,
    /// Turn the project boards off
    #[arg(long)]
    pub disable_projects: bool,

    /// Allow a merge style; repeatable
    #[arg(long = "allow-merge-style", value_name = "STYLE", value_enum)]
    pub allow_merge_style: Vec<MergeStyleUnit>,
    /// Forbid a merge style; repeatable
    #[arg(long = "disallow-merge-style", value_name = "STYLE", value_enum)]
    pub disallow_merge_style: Vec<MergeStyleUnit>,

    /// Mark a pull request merged when its commits reach the base branch by a manual push
    #[arg(long, conflicts_with = "no_autodetect_manual_merge")]
    pub autodetect_manual_merge: bool,
    /// Stop detecting manually merged pull requests
    #[arg(long)]
    pub no_autodetect_manual_merge: bool,

    #[command(flatten)]
    pub settings: Settings,
}

/// `--visibility`: whether the repository is private.
#[derive(Debug, Clone, Copy, PartialEq, Eq, clap::ValueEnum)]
pub enum Visibility {
    Public,
    Private,
}

/// The merge styles `--default-merge-style` accepts.
///
/// Not `MergeStyle`: `PATCH /repos/{owner}/{repo}` documents a value the merge endpoint's enum
/// does not carry (`rebase-update-only`), so the two lists are genuinely different and sharing
/// them would reject a value the server accepts.
#[derive(Debug, Clone, Copy, PartialEq, Eq, clap::ValueEnum)]
pub enum DefaultMergeStyle {
    Merge,
    Rebase,
    RebaseMerge,
    Squash,
    FastForwardOnly,
    ManuallyMerged,
    RebaseUpdateOnly,
}

impl DefaultMergeStyle {
    /// The wire value.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Merge => "merge",
            Self::Rebase => "rebase",
            Self::RebaseMerge => "rebase-merge",
            Self::Squash => "squash",
            Self::FastForwardOnly => "fast-forward-only",
            Self::ManuallyMerged => "manually-merged",
            Self::RebaseUpdateOnly => "rebase-update-only",
        }
    }

    /// The switch that allows this style, if it has one (`rebase-update-only` does not).
    fn unit(self) -> Option<MergeStyleUnit> {
        match self {
            Self::Merge => Some(MergeStyleUnit::Merge),
            Self::Rebase => Some(MergeStyleUnit::Rebase),
            Self::RebaseMerge => Some(MergeStyleUnit::RebaseMerge),
            Self::Squash => Some(MergeStyleUnit::Squash),
            Self::FastForwardOnly => Some(MergeStyleUnit::FastForwardOnly),
            Self::ManuallyMerged => Some(MergeStyleUnit::ManuallyMerged),
            Self::RebaseUpdateOnly => None,
        }
    }
}

#[derive(Debug, ClapArgs)]
#[command(long_about = "\
Rename a repository.

Git remotes are not updated. Forgejo redirects the old repository path.

  fjo repo rename better-name
  fjo repo rename them/proj new-name")]
pub struct RenameArgs {
    /// The new name. With two arguments, the first is the repository to rename
    #[arg(value_name = "NEW-NAME")]
    pub first: String,

    /// The new name, when a repository was named first
    #[arg(value_name = "NEW-NAME")]
    pub second: Option<String>,
}

/// Send `body`, which [`build`] made from the flags before the runtime existed.
pub async fn run(
    rt: &Runtime,
    globals: &GlobalOpts,
    args: &Args,
    body: &EditRepoOption,
    emit: &mut Emit,
) -> Result<()> {
    let api = support::api(rt);
    let slug = super::target(rt, globals, &api, args.repo.as_ref()).await?;
    // Only for the settings whose check needs it: the one read it costs.
    let read = body.private.is_some()
        || !pull_request_flags(args).is_empty()
        || settings::needs_the_repository(body);
    let before = match read {
        true => Some(api.repo().get(&slug.owner, &slug.name).await?),
        false => None,
    };
    let mut sending = body.clone();
    let mut head_moves = false;
    if let Some(before) = &before {
        check_against(&slug, before, args, body)?;
        settle_visibility(&slug, before, &mut sending)?;
        settings::settle(&slug, before, &args.settings, &mut sending)?;
        if let Some(to) = &body.wiki_branch {
            head_moves = settings::rename_wiki_branch(&api, &slug, before, to, args).await?;
        }
    }
    let repo = match &before {
        // All that was asked for is a visibility the fork has already.
        Some(before) if sending == EditRepoOption::default() => before.clone(),
        _ => patch_repo(rt, &api, &slug, &sending)
            .await
            .map_err(|e| settings::halfway(e, &sending))?,
    };
    if head_moves && body.wiki_branch.as_ref() != Some(&repo.default_branch) {
        support::warn(&settings::how_to_restore_head(&slug, &repo.default_branch));
    }
    let ended = applied::check(&slug, body, before.as_ref(), &repo);
    support::print_and_end(ended, || if emit.machine() { emit.json(&repo) } else { Ok(()) })?;
    if let Some(unseen) = applied::unconfirmed(body) {
        support::note(rt.term(), &format!("note: {unseen}"));
    }
    if !emit.machine() {
        support::note(rt.term(), &format!("Updated {}", repo.full_name));
    }
    Ok(())
}

/// The visibility in `sending`, against what Forgejo does with one for the repository `now`.
///
/// It reads any visibility sent for a fork as that of the fork's base, and the base may be public
/// while the fork is private: a fork is made private too when the organization that owns the base
/// is. So none is sent for a fork: one it has already is dropped, and another is refused. An edit
/// that sends none leaves a fork as it is.
///
/// A change to a repository that has forks changes them with it, which is said first.
pub(super) fn settle_visibility(
    slug: &RepoSlug,
    now: &Repository,
    sending: &mut EditRepoOption,
) -> Result<()> {
    let Some(private) = sending.private else { return Ok(()) };
    let word = if private { "private" } else { "public" };
    if now.fork {
        if private != now.private {
            let base = now.parent.as_ref().map(|p| format!(", {}", p.full_name));
            return Err(usage(format!(
                "{slug} is a fork, which Forgejo gives the visibility of its base{}, whatever is \
                 asked for; drop --visibility",
                base.unwrap_or_default()
            )));
        }
        sending.private = None;
        return Ok(());
    }
    let of_private_org = now.owner.as_ref().is_some_and(|o| o.visibility == "private");
    let forks_follow = private || !of_private_org;
    if private != now.private && now.forks_count > 0 && forks_follow {
        let (n, one) = (now.forks_count, now.forks_count == 1);
        support::warn(&format!(
            "warning: Forgejo gives the forks of {slug} its visibility: its {n} fork{} {word} with \
             it.",
            if one { " becomes" } else { "s become" }
        ));
    }
    Ok(())
}

/// The repository to rename and its new name, read from the positionals before the runtime
/// exists, so a bad name costs no credential lookup.
pub fn rename_target(globals: &GlobalOpts, args: &RenameArgs) -> Result<(Option<RepoArg>, String)> {
    let (repo, name) = match &args.second {
        Some(new_name) => (Some(args.first.clone()), new_name.clone()),
        None => (None, args.first.clone()),
    };
    if name.contains('/') {
        return Err(usage(format!(
            "repository name {:?} cannot contain '/'. To change owners, use `{}`.",
            forgejo_core::http::redact::typed(&name),
            support::Reach::of(globals).typed("transfer start").operand("NEW-OWNER")
        )));
    }
    // Parsed here rather than by clap: which positional names the repository depends on how many
    // were given.
    let repo = repo.map(|r| r.parse::<RepoArg>()).transpose()?;
    Ok((repo, name))
}

/// Rename the repository [`rename_target`] read from the flags before the runtime existed.
pub async fn run_rename(
    rt: &Runtime,
    globals: &GlobalOpts,
    (repo, name): (Option<RepoArg>, String),
    emit: &mut Emit,
) -> Result<()> {
    let api = support::api(rt);
    let slug = super::target(rt, globals, &api, repo.as_ref()).await?;
    let body = EditRepoOption { name: Some(name.clone()), ..EditRepoOption::default() };
    let updated = patch_repo(rt, &api, &slug, &body).await?;
    support::note(
        rt.term(),
        &format!(
            "Renamed {slug} to {}; Forgejo redirects the old path, so existing clones keep \
             working",
            updated.full_name
        ),
    );
    emit.line(&updated.html_url)
}

/// The flags given that Forgejo stores in the repository's pull-request unit.
fn pull_request_flags(args: &Args) -> Vec<&'static str> {
    let merging = [
        (!args.allow_merge_style.is_empty(), "--allow-merge-style"),
        (!args.disallow_merge_style.is_empty(), "--disallow-merge-style"),
        (args.default_merge_style.is_some(), "--default-merge-style"),
        (args.autodetect_manual_merge, "--autodetect-manual-merge"),
        (args.no_autodetect_manual_merge, "--no-autodetect-manual-merge"),
        (args.delete_branch_on_merge, "--delete-branch-on-merge"),
        (args.keep_branch_on_merge, "--keep-branch-on-merge"),
    ];
    merging
        .into_iter()
        .chain(args.settings.of_pull_requests())
        .filter_map(|(given, flag)| given.then_some(flag))
        .collect()
}

/// The pull-request settings in `body`, checked against `current`, the repository as it is:
///
/// * they are stored in the pull-request unit, so with pull requests off (or turned off by the
///   same request) Forgejo drops them and answers as if it had not;
/// * the default merge style has to stay an allowed one, whether the default or the allowed
///   styles are what changes; a default the repository already disallows is left to an edit
///   that names it;
/// * a unit `--enable-pull-requests` turns back on starts from Forgejo's fresh defaults.
pub(crate) fn check_against(
    slug: &RepoSlug,
    current: &Repository,
    args: &Args,
    body: &EditRepoOption,
) -> Result<()> {
    let flags = pull_request_flags(args);
    if flags.is_empty() {
        return Ok(());
    }
    let named = flags.join(", ");
    match body.has_pull_requests {
        Some(false) => {
            return Err(usage(format!(
                "--disable-pull-requests turns off the pull-request settings given with it \
                 ({named}), so they would not be kept; drop one or the other"
            )));
        }
        None if !current.has_pull_requests => {
            return Err(usage(format!(
                "pull requests are disabled on {slug}, so Forgejo would not keep {named}; add \
                 --enable-pull-requests to turn them on, or drop {named}"
            )));
        }
        Some(true) | None => {}
    }

    // A unit switched back on starts from Forgejo's fresh defaults, not from the empty view of a
    // unit that is off.
    let now = current.has_pull_requests.then_some(current);
    let default = match (args.default_merge_style, now) {
        (Some(style), _) => Some(style),
        (None, None) => Some(DefaultMergeStyle::Merge),
        (None, Some(now)) => {
            <DefaultMergeStyle as clap::ValueEnum>::from_str(&now.default_merge_style, true).ok()
        }
    };
    let Some(unit) = default.and_then(DefaultMergeStyle::unit) else { return Ok(()) };
    // Refused only when this edit leaves the default disallowed: by naming it, or by disallowing
    // it. A default the repository already disallows is not this edit's doing, and whether a
    // manual merge is allowed is not something Forgejo says.
    let allowed_before = unit.allowed_after(&EditRepoOption::default(), now);
    let already_disallowed = args.default_merge_style.is_none() && allowed_before == Some(false);
    if already_disallowed || unit.allowed_after(body, now) != Some(false) {
        return Ok(());
    }
    let allowed: Vec<&str> = MergeStyleUnit::ALL
        .iter()
        .filter(|style| style.allowed_after(body, now) == Some(true))
        .map(|style| style.as_str())
        .collect();
    let choose = match allowed.as_slice() {
        [] => "a style allowed with --allow-merge-style".to_owned(),
        styles => format!("one of: {}", styles.join(", ")),
    };
    Err(usage(match args.default_merge_style {
        Some(_) => format!(
            "--default-merge-style {unit} is a style {slug} would not allow; add \
             --allow-merge-style {unit}, or pick {choose}"
        ),
        None => format!(
            "{unit} is {slug}'s default merge style, so disallowing it leaves the default \
             disallowed; also pass --default-merge-style with {choose}"
        ),
    }))
}

/// The PATCH body: exactly the settings the user asked about, and nothing else.
///
/// Every field stays `None` unless a flag named it, which is what makes the request touch only
/// what was mentioned. A paired toggle is `Some(true)` or `Some(false)` — the *off* half is a real
/// value that has to be sent, and is why the pairs exist instead of a flag taking `true|false`
/// that an empty shell variable could turn into a silent "off".
///
/// Returns a usage error when nothing was asked, because a `PATCH` with an empty body is a request
/// that succeeds and does nothing — the worst possible answer to a mistyped flag.
pub(crate) fn build(args: &Args) -> Result<EditRepoOption> {
    let styles = SetEdit::new(&args.allow_merge_style, &args.disallow_merge_style);
    styles.validate_flags("--allow-merge-style", "--disallow-merge-style", Compare::Exact)?;
    if let Some(default) = args.default_merge_style
        && let Some(unit) = default.unit()
        && args.disallow_merge_style.contains(&unit)
    {
        return Err(usage(format!(
            "`--default-merge-style {unit}` and `--disallow-merge-style {unit}` contradict: the \
             default has to be an allowed style; pass one"
        )));
    }

    let mut body = EditRepoOption {
        description: args.description.clone(),
        website: args.website.clone(),
        default_branch: args.default_branch.clone(),
        private: args.visibility.map(|v| v == Visibility::Private),
        default_merge_style: args.default_merge_style.map(|s| s.as_str().to_owned()),
        default_delete_branch_after_merge: toggle(
            args.delete_branch_on_merge,
            args.keep_branch_on_merge,
        ),
        has_issues: toggle(args.enable_issues, args.disable_issues),
        has_wiki: toggle(args.enable_wiki, args.disable_wiki),
        has_pull_requests: toggle(args.enable_pull_requests, args.disable_pull_requests),
        has_actions: toggle(args.enable_actions, args.disable_actions),
        has_releases: toggle(args.enable_releases, args.disable_releases),
        template: toggle(args.template, args.no_template),
        has_projects: toggle(args.enable_projects, args.disable_projects),
        autodetect_manual_merge: toggle(
            args.autodetect_manual_merge,
            args.no_autodetect_manual_merge,
        ),
        ..EditRepoOption::default()
    };
    args.settings.put(&mut body);
    // A style named by neither flag stays `None`, so it is left as it is.
    for style in styles.add {
        style.set(&mut body, true);
    }
    for style in styles.remove {
        style.set(&mut body, false);
    }

    if body == EditRepoOption::default() {
        return Err(usage(
            "no changes specified; see `fjo repo edit --help` for settings".to_owned(),
        ));
    }
    Ok(body)
}

/// `PATCH /repos/{owner}/{repo}`.
pub(crate) async fn patch_repo(
    rt: &Runtime,
    api: &Api,
    slug: &RepoSlug,
    body: &EditRepoOption,
) -> Result<Repository> {
    // The names only: the address of a tracker, a wiki or a website may hold a password.
    if let Ok(serde_json::Value::Object(fields)) = serde_json::to_value(body) {
        let names: Vec<&str> = fields.keys().map(String::as_str).collect();
        rt.trace(&format!("PATCH {slug} sets {}", names.join(", ")));
    }
    api.repo().edit(&slug.owner, &slug.name, body).await
}

#[cfg(test)]
mod tests {
    use super::*;

    fn args(words: &[&str]) -> Args {
        #[derive(clap::Parser)]
        struct Harness {
            #[command(flatten)]
            args: Args,
        }
        <Harness as clap::Parser>::try_parse_from(words)
            .unwrap_or_else(|e| panic!("{words:?}: {e}"))
            .args
    }

    /// The typed flags accept exactly the words the string lists did, send them verbatim, and
    /// still reject anything else.
    #[test]
    fn visibility_and_merge_style_keep_their_vocabulary() {
        let styles = [
            "merge",
            "rebase",
            "rebase-merge",
            "squash",
            "fast-forward-only",
            "manually-merged",
            "rebase-update-only",
        ];
        for style in styles {
            let body = build(&args(&["fjo", "--default-merge-style", style])).unwrap();
            assert_eq!(body.default_merge_style.as_deref(), Some(style));
        }
        let body = build(&args(&["fjo", "--visibility", "private"])).unwrap();
        assert_eq!(body.private, Some(true));
        let body = build(&args(&["fjo", "--visibility", "public"])).unwrap();
        assert_eq!(body.private, Some(false));

        #[derive(Debug, clap::Parser)]
        struct Harness {
            #[command(flatten)]
            _args: Args,
        }
        for bad in [["fjo", "--visibility", "limited"], ["fjo", "--default-merge-style", "octopus"]]
        {
            let err = <Harness as clap::Parser>::try_parse_from(bad).map(|_| ()).unwrap_err();
            assert_eq!(err.kind(), clap::error::ErrorKind::InvalidValue, "{bad:?}");
        }
    }

    /// The body `build` produced by hand used to exist because the generated model sent every
    /// field it had. It no longer does — a not-required request-body field is `Option<T>` with
    /// `skip_serializing_if`, so the archive body below carries `archived` and nothing else.
    ///
    /// Kept as a regression test rather than deleted: if the emitter ever reverts to the
    /// response `Presence` policy for request bodies, `fjo repo archive` starts turning off
    /// the issue tracker, the wiki, and every merge style the repository allows, and nothing
    /// about the call site would look wrong.
    #[test]
    fn the_generated_edit_model_sends_only_what_was_set() {
        let model = EditRepoOption { archived: Some(true), ..EditRepoOption::default() };
        let sent = serde_json::to_value(&model).expect("serialisable");
        assert_eq!(sent, serde_json::json!({"archived": true}));
        for must_be_absent in
            ["has_issues", "has_wiki", "has_releases", "allow_squash_merge", "allow_rebase"]
        {
            assert!(
                sent.get(must_be_absent).is_none(),
                "{must_be_absent} is on the wire even though nothing set it"
            );
        }
    }

    /// Bug this prevents: an edit sending settings the user did not mention, i.e. the bug above
    /// reaching a real repository. Asserted on the *serialised* body, because that is what the
    /// server sees; a `Some(false)` and a `None` are the same Rust `bool` field and differ only
    /// there.
    #[test]
    fn only_named_settings_reach_the_body() {
        let sent = |words: &[&str]| {
            serde_json::to_value(build(&args(words)).expect("a body")).expect("serialisable")
        };

        assert_eq!(sent(&["fjo", "--description", "hi"]), serde_json::json!({"description": "hi"}));

        let body = sent(&["fjo", "--disable-wiki", "--visibility", "private"]);
        assert_eq!(body, serde_json::json!({"has_wiki": false, "private": true}));
        assert!(body.get("has_issues").is_none(), "untouched settings must not be sent");
    }

    /// **Clearing a field and leaving it alone are different requests, and both are reachable.**
    /// This is the distinction the hand-built `serde_json::Map` used to exist to express, and the
    /// proof that removing it lost nothing: `--description ''` sends an empty string, which blanks
    /// the description, while omitting the flag sends no key at all and Forgejo leaves it.
    #[test]
    fn clearing_a_field_and_leaving_it_alone_are_different_bodies() {
        let cleared = serde_json::to_value(
            build(&args(&["fjo", "--description", "", "--website", ""])).expect("a body"),
        )
        .expect("serialisable");
        assert_eq!(cleared, serde_json::json!({"description": "", "website": ""}));

        // The same command without them touches neither — not even to send `""`.
        let untouched =
            serde_json::to_value(build(&args(&["fjo", "--enable-wiki"])).expect("a body"))
                .expect("serialisable");
        assert!(untouched.get("description").is_none(), "{untouched}");
        assert!(untouched.get("website").is_none(), "{untouched}");

        // ...and the same three-way distinction on a boolean: on, off, and unmentioned.
        assert_eq!(build(&args(&["fjo", "--enable-wiki"])).unwrap().has_wiki, Some(true));
        assert_eq!(build(&args(&["fjo", "--disable-wiki"])).unwrap().has_wiki, Some(false));
        assert_eq!(build(&args(&["fjo", "--enable-issues"])).unwrap().has_wiki, None);
    }

    /// Bug this prevents: `fjo repo edit` with no flags reporting success while sending an empty
    /// PATCH — which is exactly what a mistyped flag name would produce if clap were lenient.
    #[test]
    fn an_edit_that_changes_nothing_is_a_usage_error() {
        let e = build(&args(&["fjo"])).unwrap_err();
        assert_eq!(e.exit_code(), 2);
        assert!(e.to_string().contains("no changes specified"), "{e}");
    }

    /// `--enable-x --disable-x` is a contradiction; resolving it silently would pick one at
    /// random from the reader's point of view.
    #[test]
    fn paired_toggles_refuse_to_be_given_together() {
        #[derive(clap::Parser)]
        struct Harness {
            #[command(flatten)]
            args: Args,
        }
        for pair in [
            ["--enable-issues", "--disable-issues"],
            ["--enable-wiki", "--disable-wiki"],
            ["--delete-branch-on-merge", "--keep-branch-on-merge"],
        ] {
            assert!(
                <Harness as clap::Parser>::try_parse_from(["fjo", pair[0], pair[1]]).is_err(),
                "{pair:?}"
            );
        }
    }

    #[test]
    fn each_merge_style_reaches_its_own_field() {
        let table = [
            ("merge", "allow_merge_commits"),
            ("rebase", "allow_rebase"),
            ("rebase-merge", "allow_rebase_explicit"),
            ("squash", "allow_squash_merge"),
            ("fast-forward-only", "allow_fast_forward_only_merge"),
            ("manually-merged", "allow_manual_merge"),
        ];
        for (style, field) in table {
            let allowed = build(&args(&["fjo", "--allow-merge-style", style])).unwrap();
            assert_eq!(serde_json::to_value(&allowed).unwrap(), serde_json::json!({field: true}));
            let forbidden = build(&args(&["fjo", "--disallow-merge-style", style])).unwrap();
            assert_eq!(
                serde_json::to_value(&forbidden).unwrap(),
                serde_json::json!({field: false})
            );
        }
    }

    /// Bug this prevents: a default merge style the same command forbids, which leaves the merge
    /// button proposing a disabled style (or a server error after the fact).
    #[test]
    fn a_default_style_the_same_command_forbids_is_a_usage_error() {
        let e = build(&args(&[
            "fjo",
            "--default-merge-style",
            "squash",
            "--disallow-merge-style",
            "squash",
        ]))
        .unwrap_err();
        assert_eq!(e.exit_code(), 2);
        assert!(e.to_string().contains("--default-merge-style squash"), "{e}");
        let other = ["fjo", "--default-merge-style", "squash", "--disallow-merge-style", "merge"];
        assert!(build(&args(&other)).is_ok());
    }

    /// A repository with pull requests on, every style allowed, and `squash` the default.
    fn current() -> Repository {
        Repository {
            has_pull_requests: true,
            allow_merge_commits: true,
            allow_rebase: true,
            allow_rebase_explicit: true,
            allow_squash_merge: true,
            allow_fast_forward_only_merge: true,
            default_merge_style: "squash".into(),
            ..Repository::default()
        }
    }

    /// The command reads the repository before it sends a pull-request setting, and sends nothing
    /// that would leave the default merge style forbidden. Other settings cost no read.
    #[test]
    fn a_merge_setting_is_checked_before_it_is_sent() {
        use crate::cmd::support::testing as t;
        use forgejo_core::http::transport::Canned;
        let repo = |name: &str| {
            let current = Repository { full_name: name.into(), ..current() };
            Canned::json(200, serde_json::to_string(&current).unwrap())
        };
        let run = |argv: &[&str]| {
            let fake = t::on(t::transport(), "GET", "/api/v1/repos/o/r", repo("o/r"));
            let fake = std::sync::Arc::new(t::on(fake, "PATCH", "/api/v1/repos/o/r", repo("o/r")));
            let done =
                t::run_argv(&[&["repo", "edit", "o/r"], argv].concat(), fake.clone(), t::checkout);
            (done, t::requests(&fake))
        };
        let (get, patch) = ("GET /api/v1/repos/o/r", "PATCH /api/v1/repos/o/r");
        let (refused, sent) = run(&["--disallow-merge-style", "squash"]);
        let e = refused.expect_err("squash is the default");
        assert_eq!((e.exit_code(), sent), (2, vec![get.to_owned()]), "{e}");
        assert!(e.to_string().contains("squash is o/r's default merge style"), "{e}");
        let (done, sent) = run(&["--allow-merge-style", "rebase"]);
        done.unwrap();
        assert_eq!(sent, [get, patch]);
        let (done, sent) = run(&["--enable-pull-requests"]);
        done.unwrap();
        assert_eq!(sent, [patch]);
    }

    fn checked(words: &[&str], current: &Repository) -> Result<()> {
        let a = args(words);
        let body = build(&a)?;
        check_against(&"o/r".parse().unwrap(), current, &a, &body)
    }

    /// Bug this prevents: disallowing the repository's current default merge style, which
    /// leaves the merge button proposing a style the repository forbids.
    #[test]
    fn disallowing_the_current_default_is_refused_unless_the_default_moves() {
        let e = checked(&["fjo", "--disallow-merge-style", "squash"], &current()).unwrap_err();
        assert_eq!(e.exit_code(), 2);
        assert!(e.to_string().contains("squash is o/r's default merge style"), "{e}");
        assert!(e.to_string().contains("--default-merge-style"), "{e}");
        checked(
            &["fjo", "--disallow-merge-style", "squash", "--default-merge-style", "merge"],
            &current(),
        )
        .unwrap();
        checked(&["fjo", "--disallow-merge-style", "rebase"], &current()).unwrap();
    }

    /// The other direction: a default the repository already forbids.
    #[test]
    fn a_default_the_repository_disallows_is_refused_unless_it_is_allowed_too() {
        let forbids = Repository { allow_rebase: false, ..current() };
        let e = checked(&["fjo", "--default-merge-style", "rebase"], &forbids).unwrap_err();
        assert!(e.to_string().contains("--allow-merge-style rebase"), "{e}");
        assert!(!e.to_string().contains("one of: merge, rebase,"), "rebase is not offered: {e}");
        checked(
            &["fjo", "--default-merge-style", "rebase", "--allow-merge-style", "rebase"],
            &forbids,
        )
        .unwrap();
        // A default with no switch of its own has nothing to contradict.
        checked(&["fjo", "--default-merge-style", "rebase-update-only"], &forbids).unwrap();
    }

    /// Bug this prevents: with pull requests off, or turned off by the same request, Forgejo
    /// drops a merge setting and answers 200 with the repository unchanged.
    #[test]
    fn pull_request_settings_need_pull_requests_on() {
        let off = Repository { has_pull_requests: false, ..current() };
        let e = checked(&["fjo", "--allow-merge-style", "rebase"], &off).unwrap_err();
        assert!(e.to_string().contains("--enable-pull-requests"), "{e}");
        checked(&["fjo", "--allow-merge-style", "rebase", "--enable-pull-requests"], &off).unwrap();
        let e =
            checked(&["fjo", "--delete-branch-on-merge", "--disable-pull-requests"], &current())
                .unwrap_err();
        assert!(e.to_string().contains("--disable-pull-requests"), "{e}");
        // Settings outside the unit need no read at all.
        assert!(pull_request_flags(&args(&["fjo", "--description", "x"])).is_empty());
        checked(&["fjo", "--description", "x"], &off).unwrap();
    }

    /// Bug this prevents: `--enable-pull-requests` checked against the switched-off unit's
    /// empty view (no style allowed), when Forgejo turns the unit on with its fresh defaults:
    /// every style allowed and `merge` the default.
    #[test]
    fn turning_pull_requests_on_checks_against_forgejo_fresh_defaults() {
        // What Forgejo shows for a repository whose pull-request unit is off.
        let off = Repository { has_pull_requests: false, ..Repository::default() };
        checked(&["fjo", "--enable-pull-requests", "--default-merge-style", "squash"], &off)
            .unwrap();
        let e =
            checked(&["fjo", "--enable-pull-requests", "--disallow-merge-style", "merge"], &off)
                .unwrap_err();
        assert_eq!(e.exit_code(), 2);
        assert!(e.to_string().contains("merge is o/r's default merge style"), "{e}");
        checked(&["fjo", "--enable-pull-requests", "--disallow-merge-style", "squash"], &off)
            .unwrap();
    }

    /// Bug this prevents: an edit that leaves the merge styles alone refused because the
    /// repository's default is already disallowed, a state this edit did not make.
    #[test]
    fn a_default_already_disallowed_does_not_block_an_unrelated_edit() {
        let stale = Repository { allow_squash_merge: false, ..current() };
        checked(&["fjo", "--delete-branch-on-merge"], &stale).unwrap();
        checked(&["fjo", "--disallow-merge-style", "rebase"], &stale).unwrap();
        // Forgejo does not report whether a manual merge is allowed, so it is not guessed at.
        checked(&["fjo", "--default-merge-style", "manually-merged"], &stale).unwrap();
        // Naming that default again is this edit's own doing.
        let e = checked(&["fjo", "--default-merge-style", "squash"], &stale).unwrap_err();
        assert!(e.to_string().contains("--allow-merge-style squash"), "{e}");
    }

    /// The same style allowed and forbidden has no answer a script could rely on.
    #[test]
    fn the_same_style_allowed_and_forbidden_is_a_usage_error() {
        let e = build(&args(&[
            "fjo",
            "--allow-merge-style",
            "squash",
            "--disallow-merge-style",
            "squash",
        ]))
        .unwrap_err();
        assert_eq!(e.exit_code(), 2);
        assert!(e.to_string().contains("--allow-merge-style squash"), "{e}");
        assert!(e.to_string().contains("--disallow-merge-style squash"), "{e}");
    }

    #[test]
    fn projects_and_autodetect_toggle() {
        let on = build(&args(&["fjo", "--enable-projects", "--autodetect-manual-merge"])).unwrap();
        assert_eq!((on.has_projects, on.autodetect_manual_merge), (Some(true), Some(true)));
        let off =
            build(&args(&["fjo", "--disable-projects", "--no-autodetect-manual-merge"])).unwrap();
        assert_eq!((off.has_projects, off.autodetect_manual_merge), (Some(false), Some(false)));
        #[derive(clap::Parser)]
        struct Harness {
            #[command(flatten)]
            _args: Args,
        }
        for pair in [
            ["--enable-projects", "--disable-projects"],
            ["--autodetect-manual-merge", "--no-autodetect-manual-merge"],
        ] {
            assert!(<Harness as clap::Parser>::try_parse_from(["fjo", pair[0], pair[1]]).is_err());
        }
    }

    /// Bug this prevents: naming one style turning every other style off.
    #[test]
    fn unnamed_styles_stay_absent() {
        let body = build(&args(&[
            "fjo",
            "--disallow-merge-style",
            "squash",
            "--allow-merge-style",
            "fast-forward-only",
        ]))
        .unwrap();
        assert_eq!(
            serde_json::to_value(&body).unwrap(),
            serde_json::json!({"allow_squash_merge": false, "allow_fast_forward_only_merge": true})
        );
    }

    /// Bug this prevents: `fjo repo rename other/thing` being read as a rename *to* `other/thing`,
    /// which Forgejo would reject with a validation error nobody could interpret.
    #[test]
    fn a_new_name_with_a_slash_is_refused_with_the_right_advice() {
        let args = RenameArgs { first: "other/thing".to_owned(), second: None };
        let e = rename_target(&GlobalOpts::default(), &args).unwrap_err();
        assert!(e.to_string().contains("fjo transfer"), "{e}");
        assert_eq!(e.exit_code(), 2);
        let args = RenameArgs { first: "https://me:s3cret@h/o/r".to_owned(), second: None };
        let e = rename_target(&GlobalOpts::default(), &args).unwrap_err();
        assert!(!e.to_string().contains("s3cret"), "{e}");
    }
}
