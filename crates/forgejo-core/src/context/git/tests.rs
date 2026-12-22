//! Unit tests for the git write surface. Everything here runs against [`FakeGit`]: no
//! repositories, no process spawns, no network.

use super::name::testing::{branch, rev};
use super::*;

fn lines(git: &FakeGit) -> Vec<String> {
    git.command_lines()
}

/// Unwrap the `GitFailed` an unsuccessful invocation must produce. Asserting on the variant's
/// own fields rather than on a rendered string is the point: the command, the exit status, and
/// git's stderr each have to survive individually.
fn git_failed(err: &crate::Error) -> (String, String, Option<i32>) {
    match err.kind() {
        ErrorKind::GitFailed { command, stderr, status, .. } => {
            (command.clone(), stderr.clone(), *status)
        }
        other => panic!("expected ErrorKind::GitFailed, got {other:?}"),
    }
}

// ------------------------------------------------------------------------------------- clone

#[test]
fn a_clone_shows_progress_and_reports_where_it_landed() {
    let git = FakeGit::repo();
    let dir = git
        .clone_repo(&CloneSpec::new("https://forge/them/proj.git"))
        .expect("the fake clone succeeds");
    assert_eq!(dir, PathBuf::from("proj"));
    let action = git.action_starting_with(&["clone"]).expect("a clone ran");
    assert_eq!(action.line(), "clone https://forge/them/proj.git");
    // Bug this prevents: capturing `git clone`'s progress meter, which turns a visible
    // thirty-second download into an apparently hung command.
    assert_eq!(action.io, GitIo::Inherit);
}

#[test]
fn a_clone_into_a_named_directory_passes_it_to_git() {
    let git = FakeGit::repo();
    let dir = git
        .clone_repo(&CloneSpec::new("https://forge/them/proj.git").into_dir("elsewhere"))
        .expect("clone");
    assert_eq!(dir, PathBuf::from("elsewhere"));
    assert_eq!(lines(&git), ["clone https://forge/them/proj.git elsewhere"]);
}

/// The whole point of shelling out: a failing git is reported in git's own words, not
/// replaced by "clone failed".
#[test]
fn a_failed_clone_carries_gits_own_stderr() {
    let git = FakeGit::repo().with_response(GitOutput::failure(128, "fatal: repository not found"));
    let err = git.clone_repo(&CloneSpec::new("https://forge/them/proj.git")).unwrap_err();
    let (command, stderr, status) = git_failed(&err);
    assert_eq!(command, "git clone https://forge/them/proj.git");
    assert_eq!(stderr, "fatal: repository not found");
    assert_eq!(status, Some(128));
}

/// Bug this prevents: an error quoting a clone URL with an embedded token, which the user
/// then pastes into a public issue.
#[test]
fn a_failed_clone_never_prints_an_embedded_credential() {
    let secret = "gho_aVeryRealLookingToken";
    let url = format!("https://me:{secret}@forge/them/proj.git");
    let git = FakeGit::repo()
        .with_response(GitOutput::failure(128, format!("fatal: could not read from '{url}'")));
    let err = git.clone_repo(&CloneSpec::new(&url)).unwrap_err();
    let (command, stderr, _) = git_failed(&err);
    // Both halves are covered: the argv we passed and the stderr git handed back.
    assert!(!command.contains(secret), "the token leaked into the command: {command}");
    assert!(!stderr.contains(secret), "the token leaked into the stderr: {stderr}");
    assert!(command.contains("<redacted>@forge"), "{command}");
    assert!(stderr.contains("<redacted>@forge"), "{stderr}");
}

// ------------------------------------------------------------------------------------- fetch

#[test]
fn a_fetch_renders_force_and_every_refspec() {
    let git = FakeGit::repo();
    git.fetch(
        &FetchSpec::new("upstream")
            .with_refspec("refs/pull/7/head")
            .with_refspec("main:main")
            .forced(true),
    )
    .expect("fetch");
    assert_eq!(lines(&git), ["fetch --force upstream refs/pull/7/head main:main"]);
}

/// A best-effort fetch (after adding an `upstream` remote to a `--filter=blob:none` clone)
/// must not draw a progress meter and then fail silently behind it.
#[test]
fn a_quiet_fetch_is_captured_rather_than_inherited() {
    let git = FakeGit::repo();
    git.fetch(&FetchSpec::new("upstream").quiet()).expect("fetch");
    assert_eq!(git.actions()[0].io, GitIo::Capture);
}

// -------------------------------------------------------------------------------------- push

#[test]
fn an_ordinary_push_can_set_the_upstream() {
    let git = FakeGit::repo();
    git.push_or_fail(&PushSpec::new("origin").with_refspec("HEAD").setting_upstream(true))
        .expect("push");
    assert_eq!(lines(&git), ["push -u origin HEAD"]);
}

/// A refused push is *not* an error from [`GitCtx::push`]: the caller has to be able to relay
/// the server's reply, which arrives on the stderr of the very invocation that failed.
#[test]
fn push_hands_back_a_refusal_instead_of_swallowing_it() {
    let git = FakeGit::repo()
        .with_response(GitOutput::failure(1, "! [rejected] main -> main (non-fast-forward)"));
    let out = git.push(&PushSpec::new("origin").with_refspec("HEAD")).expect("git ran");
    assert!(!out.ok);
    assert!(out.stderr.contains("non-fast-forward"));
    // ...and the failing variant turns the same thing into an error that keeps the words.
    let git = FakeGit::repo().with_response(GitOutput::failure(1, "! [rejected] nope"));
    let err = git.push_or_fail(&PushSpec::new("origin").with_refspec("HEAD")).unwrap_err();
    assert_eq!(git_failed(&err).1, "! [rejected] nope");
}

// -------------------------------------------------------------------------------------- AGit

/// The feature `gh` structurally cannot match: a pull request with no branch and no fork,
/// created entirely by a push to `refs/for/<base>/<topic>`.
#[test]
fn an_agit_push_is_a_push_to_refs_for_base_topic() {
    let git = FakeGit::repo().with_response(
        GitOutput::success().with_stderr("remote: https://forge/them/proj/pulls/7\n"),
    );
    let push = AgitPush::new("origin", AgitRef::new("main", "fix-parser").unwrap())
        .with_title("Fix the parser")
        .with_body("Fixes #12");

    let outcome = git.push_agit(&push).expect("the push is accepted");
    assert_eq!(outcome.pull_index, Some(7));
    assert!(outcome.stderr.contains("pulls/7"), "the server's reply is handed back verbatim");
    assert_eq!(
        lines(&git),
        [
            "push origin HEAD:refs/for/main/fix-parser -o title=Fix the parser -o description=Fixes #12"
        ]
    );
    // Captured, not inherited: the pull request URL is *in* that stderr.
    assert_eq!(git.actions()[0].io, GitIo::Capture);
}

/// Rule 3: an AGit update must fast-forward, so an amended history needs a force push.
#[test]
fn an_amended_agit_push_is_forced() {
    let git = FakeGit::repo();
    let push =
        AgitPush::new("origin", AgitRef::new("main", "t").unwrap()).with_title("x").forced(true);
    git.push_agit(&push).expect("push");
    assert_eq!(lines(&git), ["push --force origin HEAD:refs/for/main/t -o title=x"]);
}

/// Rule 2: the same topic updates the same pull request, so the refspec must be stable
/// across runs. A topic that silently changed would open a second pull request.
#[test]
fn the_same_topic_produces_the_same_refspec() {
    let a = AgitPush::new("origin", AgitRef::new("main", "fix").unwrap()).refspec();
    let b = AgitPush::new("origin", AgitRef::new("main", "fix").unwrap()).refspec();
    assert_eq!(a, b);
    assert_ne!(a, AgitPush::new("origin", AgitRef::new("main", "fix2").unwrap()).refspec());
}

/// A refusal keeps git's own words *and* adds the one piece of advice the message lacks.
///
/// Asserted on the RENDERED error rather than on `to_string()`: a headline is contractually one
/// plain line, so the advice and git's words now live in the facts and the "what to do" block
/// where the three-part shape puts them. `to_string()` would see only the first line.
#[test]
fn a_refused_agit_push_explains_itself_without_discarding_the_server() {
    let git = FakeGit::repo().with_response(GitOutput::failure(
        1,
        "remote: Gitea: user does not have permission\n\
         ! [remote rejected] HEAD -> refs/for/main/t (non-fast-forward)",
    ));
    let push = AgitPush::new("origin", AgitRef::new("main", "t").unwrap()).with_title("x");
    let err = git.push_agit(&push).unwrap_err();

    // The classification is what decides which remedy the user is given, so pin it directly
    // rather than inferring it from the prose.
    let ErrorKind::AgitRefused { refspec, remedy, .. } = err.kind() else {
        panic!("expected AgitRefused, got {:?}", err.kind());
    };
    assert_eq!(refspec, "HEAD:refs/for/main/t");
    assert_eq!(*remedy, AgitRemedy::ForcePush);

    let message = crate::error::render::render(&err, crate::error::render::Color::Never);
    assert!(message.contains("HEAD:refs/for/main/t"), "{message}");
    assert!(message.contains("force"), "{message}");
    assert!(message.contains("user does not have permission"), "{message}");
}

/// Rule 1, enforced before a round trip: Forgejo refuses `refs/for/<base>` with no topic and
/// its own error does not say why.
#[test]
fn an_agit_push_without_a_topic_cannot_be_constructed() {
    assert!(AgitRef::new("main", "").is_err());
    assert!(AgitRef::new("main", "\t \n").is_err());
}

// ---------------------------------------------------------------------------------- checkout

#[test]
fn checkout_covers_switching_detaching_and_creating() {
    let git = FakeGit::repo();
    git.checkout(&Checkout::Branch(branch("main"))).expect("switch");
    git.checkout(&Checkout::Detach(rev("FETCH_HEAD"))).expect("detach");
    git.checkout(&Checkout::new_branch(branch("pr/7")).from_point(rev("FETCH_HEAD")))
        .expect("create");
    assert_eq!(
        lines(&git),
        [
            "checkout --no-overwrite-ignore main --",
            "checkout --no-overwrite-ignore --detach FETCH_HEAD --",
            "checkout --no-overwrite-ignore -b pr/7 FETCH_HEAD --",
        ]
    );
}

/// The best-effort case: after a merge, switching away from the merged branch so it can be
/// deleted. Failing the whole command because a local checkout could not be switched would
/// report a failure for something that already succeeded on the server.
#[test]
fn try_checkout_reports_a_refusal_as_false() {
    let git = FakeGit::repo()
        .with_response(GitOutput::failure(1, "error: Your local changes would be overwritten"));
    assert!(!git.try_checkout(&Checkout::Branch(branch("main"))).expect("git ran"));
}

#[test]
fn branches_are_created_and_deleted() {
    let git = FakeGit::repo();
    git.create_branch(&branch("topic"), Some(&rev("origin/main")), false).expect("create");
    git.create_branch(&branch("topic"), None, true).expect("recreate");
    assert!(git.delete_branch(&branch("topic"), true).expect("git ran"));
    assert_eq!(
        lines(&git),
        ["branch topic origin/main", "branch --force topic", "branch -D topic",]
    );
}

/// git refuses `-d` on an unmerged branch, and that refusal is information rather than a
/// failure — the caller decides whether losing commits is acceptable.
#[test]
fn deleting_an_unmerged_branch_is_a_false_not_an_error() {
    let git = FakeGit::repo()
        .with_response(GitOutput::failure(1, "error: the branch 'topic' is not fully merged"));
    assert!(!git.delete_branch(&branch("topic"), false).expect("git ran"));
}

// ------------------------------------------------------------------------------------ config

/// The key the resolver's step 4 reads: `remote.<name>.fjo-resolved`, written by
/// `fjo repo set-default`.
#[test]
fn the_resolved_key_round_trips_through_config() {
    let git = FakeGit::repo();
    git.config_set_local("remote.origin.fjo-resolved", "base").expect("write");
    assert_eq!(git.config_get("remote.origin.fjo-resolved").unwrap().as_deref(), Some("base"));
    assert_eq!(
        git.config_snapshot().get("remote.origin.fjo-resolved").map(String::as_str),
        Some("base")
    );
    git.config_unset_local("remote.origin.fjo-resolved").expect("unset");
    assert_eq!(git.config_get("remote.origin.fjo-resolved").unwrap(), None);
}

/// Bug this prevents: `fjo repo set-default --unset` failing the second time it is run,
/// because git exits 5 for a key that was not there.
#[test]
fn unsetting_an_absent_key_is_not_a_failure() {
    let git = FakeGit::repo();
    git.config_unset_local("remote.origin.fjo-resolved").expect("idempotent unset");
}

#[test]
fn config_regexp_finds_the_resolved_keys() {
    let git = FakeGit::repo()
        .with_config("remote.origin.fjo-resolved", "base")
        .with_config("remote.origin.url", "https://x/y/z")
        .with_config("branch.main.remote", "origin");
    let found = git.config_get_regexp(r"^remote\..*\.fjo-resolved$").unwrap();
    assert_eq!(found, vec![("remote.origin.fjo-resolved".to_owned(), "base".to_owned())]);
}

// ----------------------------------------------------------------------------------- remotes

#[test]
fn adding_and_renaming_a_remote_changes_what_resolution_sees() {
    let git = FakeGit::repo().with_remote("origin", "https://forge/me/fork.git");
    assert!(git.remote_exists("origin").unwrap());
    assert!(!git.remote_exists("upstream").unwrap());

    git.remote_add("upstream", "https://forge/them/proj.git").expect("add");
    assert!(git.remote_exists("upstream").unwrap());

    // `fjo repo fork --remote` renames the remote that pointed at the source.
    git.remote_rename("origin", "old").expect("rename");
    assert!(git.remote_exists("old").unwrap());
    assert!(!git.remote_exists("origin").unwrap());
}

// ----------------------------------------------------------------------------- derived reads

#[test]
fn rev_exists_asks_git_to_verify_quietly() {
    let git = FakeGit::repo().with_rev("upstream/main");
    assert!(git.rev_exists("upstream/main").unwrap());
    assert!(!git.rev_exists("upstream/nope").unwrap());
    // `--quiet` as well as `--verify`: without it a missing revision is a line of noise on
    // the user's terminal.
    assert_eq!(git.actions()[0].line(), "rev-parse --verify --quiet upstream/main");
}

/// `pr checkout` uses this to refuse clobbering a local branch that has commits the pull
/// request does not.
#[test]
fn is_ancestor_answers_can_this_fast_forward() {
    let git = FakeGit::repo().with_ancestor("pr/7", "FETCH_HEAD");
    assert!(git.is_ancestor("pr/7", "FETCH_HEAD").unwrap());
    assert!(!git.is_ancestor("FETCH_HEAD", "pr/7").unwrap());
}

/// Bug this prevents: `repo sync -f` moving the branch over uncommitted work.
/// `-f` is about the branch's history; nobody types it meaning "and delete the file I am
/// editing".
#[test]
fn a_dirty_work_tree_is_visible_before_a_hard_reset() {
    let clean = FakeGit::repo();
    assert!(clean.is_clean().unwrap());

    let dirty = FakeGit::repo().with_status(" M src/main.rs\n?? notes.txt");
    assert!(!dirty.is_clean().unwrap());
    assert!(dirty.porcelain_status().unwrap().contains("src/main.rs"));
}

#[test]
fn merge_ff_only_reports_a_divergence_as_false() {
    assert!(FakeGit::repo().merge_ff_only(&rev("origin/main")).unwrap());
    assert!(!FakeGit::repo().with_diverged_branch().merge_ff_only(&rev("origin/main")).unwrap());
}

/// Bug this prevents: `--fill` reading commits newest-first, so a two-commit branch's
/// generated body lists them in the reverse of the order they will be applied in.
#[test]
fn commit_subjects_are_oldest_first() {
    let git = FakeGit::repo()
        .with_log("origin/main..HEAD", &[("first thing", ""), ("second thing", "with a body")]);
    assert_eq!(git.commit_subjects("origin/main..HEAD").unwrap(), ["first thing", "second thing"]);
    // The subjects alone, read from the records `--fill` chooses its message from, so the two
    // never count differently.
    assert!(git.actions()[0].line().contains("--pretty=format:%B%x00"));
    assert!(git.actions()[0].line().contains("--reverse"));
}

/// `--fill-verbose` reads every message, oldest first, each split like the first one.
#[test]
fn commit_messages_are_every_message_oldest_first() {
    let git = FakeGit::repo().with_log(
        "origin/main..HEAD",
        &[("add the thing", "why the thing\nis needed"), ("later commit", "")],
    );
    let messages = git.commit_messages("origin/main..HEAD").unwrap();
    let pairs: Vec<(&str, &str)> =
        messages.iter().map(|m| (m.subject.as_str(), m.body.as_str())).collect();
    assert_eq!(pairs, [("add the thing", "why the thing\nis needed"), ("later commit", "")]);
    assert!(git.commit_messages("nothing..HEAD").unwrap().is_empty());
}

/// A subject is the message's first paragraph, its lines joined by spaces, as git's `%s` reads
/// it; the body is what follows the first blank line.
#[test]
fn a_subject_is_the_whole_first_paragraph() {
    let git = FakeGit::repo().with_log("r", &[("line one\nline two", "the body")]);
    let first = git.commit_records("r").unwrap().into_iter().next().expect("a commit");
    assert_eq!(first.subject, "line one line two");
    assert_eq!(first.body, "the body");
    assert_eq!(git.commit_subjects("r").unwrap(), ["line one line two"]);
}

#[test]
fn an_empty_range_has_no_commits() {
    let git = FakeGit::repo().with_log("origin/main..HEAD", &[]);
    assert!(git.commit_records("origin/main..HEAD").unwrap().is_empty());
    assert!(git.commit_subjects("origin/main..HEAD").unwrap().is_empty());
}

// ----------------------------------------------------------------------- worktree, submodules

#[test]
fn a_worktree_is_added_detached_so_the_branch_stays_put() {
    let git = FakeGit::repo();
    git.worktree_add_detached(Path::new("../review-42"), &rev("pr/42")).expect("worktree");
    assert_eq!(lines(&git), ["worktree add --detach ../review-42 pr/42"]);
}

#[test]
fn submodules_are_initialised_as_well_as_updated() {
    let git = FakeGit::repo();
    git.update_submodules().expect("submodules");
    assert_eq!(lines(&git), ["submodule update --init --recursive"]);
    // Progress goes to the terminal: a submodule update can take a long time.
    assert_eq!(git.actions()[0].io, GitIo::Inherit);
}

// ------------------------------------------------------------------------------------- errors

/// A git that fails silently still has to produce a message that says what ran.
#[test]
fn a_silent_failure_still_names_the_command_and_the_exit_code() {
    let git = FakeGit::repo().with_response(GitOutput::failure(129, String::new()));
    let err = git.checkout(&Checkout::Branch(branch("main"))).unwrap_err();
    let (command, stderr, status) = git_failed(&err);
    assert_eq!(command, "git checkout --no-overwrite-ignore main --");
    assert!(stderr.is_empty(), "{stderr}");
    assert_eq!(status, Some(129));
}

/// `GitCtx` must stay object-safe: `Runtime::git()` hands out a `&dyn GitCtx`, and a
/// non-object-safe method added here would break every call site in the binary.
#[test]
fn the_trait_is_object_safe() {
    let git = FakeGit::repo();
    let dynamic: &dyn GitCtx = &git;
    dynamic.checkout(&Checkout::Branch(branch("main"))).expect("checkout through a trait object");
    assert_eq!(lines(&git), ["checkout --no-overwrite-ignore main --"]);
}

/// Untracked files do not make the tree dirty for a checkout or a fast-forward.
#[test]
fn tracked_clean_ignores_untracked_files() {
    assert!(FakeGit::repo().with_status("?? notes.txt\n").tracked_clean().unwrap());
    assert!(!FakeGit::repo().with_status(" M f.rs\n?? notes.txt\n").tracked_clean().unwrap());
}

/// `pr clean` and `pr list --local` read every local branch with its tip and upstream remote.
#[test]
fn local_branches_lists_name_tip_and_remote() {
    let git = FakeGit::repo()
        .with_local_branch("main", "aaa", Some("origin"))
        .with_local_branch("topic", "bbb", None)
        .with_tracking_branch("stable", "ccc", "origin", "release/1");
    let branches = git.local_branches().unwrap();
    assert_eq!(branches.len(), 3);
    assert_eq!(branches[0].remote.as_deref(), Some("origin"));
    assert_eq!(branches[0].upstream.as_deref(), Some("main"));
    assert_eq!(branches[2].upstream.as_deref(), Some("release/1"));
    assert_eq!((branches[1].name.as_str(), branches[1].tip.as_str()), ("topic", "bbb"));
    assert_eq!(branches[1].remote, None);
    assert!(git.actions()[0].line().starts_with("for-each-ref --format="));
}

/// The upstream comes from `branch.<name>.remote` and `branch.<name>.merge`, not from a
/// remote-tracking ref: a single-branch clone (or any narrowed fetch refspec) has no
/// `refs/remotes/origin/feature` for `review`, and the branch still tracks `feature`. Whatever
/// the remote is called (`team/origin`), and for a branch tracking a local one (remote `.`).
#[test]
fn local_branches_read_the_upstream_from_branch_config() {
    let refs = "main\0aaa\nreview\0bbb\nstable\0ccc\nteam\0ddd\nrelease.1.x\0eee\nsolo\0fff\n";
    let config: Vec<(String, String)> = [
        ("branch.main.remote", "origin"),
        ("branch.main.merge", "refs/heads/main"),
        ("branch.review.remote", "origin"),
        ("branch.review.merge", "refs/heads/feature"),
        ("branch.stable.remote", "."),
        ("branch.stable.merge", "refs/heads/main"),
        ("branch.team.remote", "team/origin"),
        ("branch.team.merge", "refs/heads/release/1"),
        ("branch.release.1.x.remote", "origin"),
        ("branch.release.1.x.merge", "refs/heads/release.1.x"),
        ("branch.solo.description", "no upstream"),
    ]
    .iter()
    .map(|(k, v)| ((*k).to_owned(), (*v).to_owned()))
    .collect();
    let got: Vec<(String, Option<String>, Option<String>)> =
        super::parse_local_branches(refs, &config)
            .into_iter()
            .map(|b| (b.name, b.remote, b.upstream))
            .collect();
    let some = |s: &str| Some(s.to_owned());
    assert_eq!(
        got,
        [
            ("main".to_owned(), some("origin"), some("main")),
            ("review".to_owned(), some("origin"), some("feature")),
            ("stable".to_owned(), some("."), some("main")),
            ("team".to_owned(), some("team/origin"), some("release/1")),
            ("release.1.x".to_owned(), some("origin"), some("release.1.x")),
            ("solo".to_owned(), None, None),
        ]
    );
}

/// `local_branches` reads the refs and the branch configuration, and needs no network.
#[test]
fn local_branches_read_refs_and_branch_config_only() {
    let git = FakeGit::repo().with_tracking_branch("review", "bbb", "origin", "feature");
    let branches = git.local_branches().unwrap();
    assert_eq!(branches[0].upstream.as_deref(), Some("feature"));
    let lines = git.command_lines();
    assert!(
        lines.iter().all(|l| !l.starts_with("fetch") && !l.starts_with("ls-remote")),
        "{lines:?}"
    );
}

/// git's refusal to overwrite untracked or ignored files is read back as the paths it names;
/// any other failure, a divergence included, is not.
#[test]
fn files_in_the_way_reads_gits_refusal() {
    let said = "error: The following untracked working tree files would be overwritten by \
                checkout:\n\tconfig/local.toml\n\tdir\nPlease move or remove them before you \
                switch branches.\nAborting\n";
    assert_eq!(files_in_the_way(said).unwrap(), ["config/local.toml", "dir"]);
    assert!(files_in_the_way("fatal: Not possible to fast-forward, aborting.").is_none());
    // Refused for local changes as well: not only files in the way, so git's own error stands
    // rather than an advice that moving the files aside would be enough.
    let both = "error: Your local changes to the following files would be overwritten by \
                checkout:\n\tsrc/lib.rs\nPlease commit your changes or stash them before you \
                switch branches.\nerror: The following untracked working tree files would be \
                overwritten by checkout:\n\tconfig/local.toml\nPlease move or remove them before \
                you switch branches.\nAborting\n";
    assert!(files_in_the_way(both).is_none(), "local changes are in the refusal too");
    // Files git would *remove* (a tracked directory where an untracked file sits) are their own
    // refusal, not ones it would overwrite.
    let removed = "error: The following untracked working tree files would be removed by \
                   checkout:\n\told/file\nPlease move or remove them before you switch \
                   branches.\nAborting\n";
    assert!(files_in_the_way(removed).is_none(), "not overwritten");
    assert_eq!(files_git_would_remove(removed).unwrap(), ["old/file"]);
    assert!(files_git_would_remove(said).is_none());

    let git = FakeGit::repo().with_in_the_way(&["local.toml"]);
    let e = git.merge_ff_only(&rev("origin/main")).expect_err("not a divergence");
    assert_eq!(in_the_way(&e).unwrap(), ["local.toml"]);
    let e = git.checkout(&Checkout::Branch(branch("main"))).expect_err("refused");
    assert_eq!(in_the_way(&e).unwrap(), ["local.toml"]);
}

/// Bug this prevents: a branch that a server calls `-f` checked out as `git checkout -f`, which
/// throws the uncommitted work away and exits 0, or `-` and `@{-1}` as the branch before.
#[test]
fn a_name_that_git_reads_as_something_else_is_no_branch_revision_or_refspec() {
    for name in ["", "-", "-f", "--force", "@", "@{-1}", "HEAD", "a..b", "a b", "x.lock", "/x"] {
        assert_eq!(BranchName::new(name).expect_err(name).exit_code(), 2, "{name:?}");
    }
    for name in ["", "-", "-f", "--output=x", "^main", "@{-1}", "a\nb"] {
        assert_eq!(Rev::new(name).expect_err(name).exit_code(), 2, "{name:?}");
    }
    for name in ["", "-f", "--upload-pack=x"] {
        assert_eq!(Refspec::new(name).expect_err(name).exit_code(), 2, "{name:?}");
    }
    let git = FakeGit::repo();
    for bad in ["-f", "--output=x"] {
        assert!(git.rev_exists(bad).is_err());
        assert!(git.is_ancestor(bad, "main").is_err() && git.is_ancestor("main", bad).is_err());
        assert!(git.commit_messages(bad).is_err());
    }
    assert!(git.actions().is_empty(), "{:?}", git.command_lines());
}

/// Every command line built from a name a server may choose has it after its own options and in one
/// word, under a name that is no option.
#[test]
fn every_command_line_holds_only_the_options_of_its_own() {
    let git = FakeGit::repo();
    let (name, at) = (branch("fix/-f"), rev("main"));
    let own = ["--no-overwrite-ignore", "--detach", "--no-track", "--ff-only", "--force", "--"];
    let own =
        [&own[..], &["-b", "-B", "-D", "-d", "-u", "-o", "--no-squash", "--no-autostash"]].concat();
    git.checkout(&Checkout::Branch(name.clone())).unwrap();
    git.checkout(&Checkout::Detach(name.rev())).unwrap();
    let new = Checkout::new_branch(name.clone()).from_point(at.clone());
    git.checkout(&new.clone().forced(true).no_track()).unwrap();
    git.try_checkout(&new).unwrap();
    git.create_branch(&name, Some(&at), true).unwrap();
    git.delete_branch(&name, true).unwrap();
    git.merge_ff_only(&name.rev()).unwrap();
    git.worktree_add(Path::new("-x"), &name).unwrap();
    git.worktree_add_detached(Path::new("--force"), &name.rev()).unwrap();
    git.fetch(&FetchSpec::new("origin").with_refspec(&name).forced(true)).unwrap();
    git.push(&PushSpec::new("origin").with_refspec(Refspec::same_name(&name))).unwrap();
    git.update_ref(&name.full(), "1", None).unwrap();
    for action in git.actions() {
        for word in action.argv.iter().filter(|w| w.starts_with('-')) {
            assert!(own.contains(&word.as_str()), "{word} in {}", action.line());
        }
    }
    let lines = git.command_lines();
    assert!(lines.contains(&"worktree add ./-x fix/-f".to_owned()), "{lines:?}");
    assert!(lines.contains(&"fetch --force origin refs/heads/fix/-f".to_owned()), "{lines:?}");
}
