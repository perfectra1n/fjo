//! The command line's typed vocabulary.
//!
//! A flag whose value is one of a known set, or has a structure, is parsed here at the clap
//! boundary into a type, so code downstream matches on variants rather than comparing strings
//! and an invalid value never gets past `clap`. Each type keeps the command line exactly as it
//! was: the same `[possible values: ..]`, the same defaults, and the same leniency (a flag that
//! rejected an unknown value still does; one that passed it through to the server still does).
//!
//! Values that mean something to the API itself (ids, `RepoSlug`, `HexColor`) live in
//! `forgejo_core::types` instead; this module holds the grammar of `fjo`'s own flags.

pub mod actions;
pub mod bytes;
pub mod color;
mod decimal;
pub mod dotenv;
pub mod duration;
pub mod glob;
pub mod local_rev;
pub mod match_head;
pub mod merge_style;
pub mod open_enum;
pub mod principal;
pub mod refname;
pub mod refusal;
pub mod repo;
pub mod repo_kind;
pub mod rev;
pub mod scope;
pub mod select;
pub mod state;
pub mod switch;
pub mod team_unit;
pub mod url;
pub mod user;
pub mod vocab;
pub mod when;
pub mod yes;

pub use actions::{ActionsOutcome, RunStatus, RunStatusFilter, Verdict};
pub use bytes::ByteLimit;
pub use color::ColorEdit;
pub use dotenv::{DotEnv, parse_dotenv};
pub use duration::MirrorInterval;
pub use glob::PathGlob;
pub use local_rev::LocalRev;
pub use match_head::MatchHead;
pub use merge_style::MergeStyleUnit;
pub use open_enum::{OpenEnumParser, known_enum, open_enum};
pub use principal::{Principal, TeamRef};
pub use refname::RefName;
pub use refusal::{
    Refusal, account_name, filter_path, ref_name, refusing, repo_path, search_text, topic_name,
};
pub use repo::{DefaultOwner, RepoArg};
pub use repo_kind::{RepoKind, RepoKindArgs, Visibility, VisibilityArgs};
pub use rev::RevArg;
pub use scope::OwnerScope;
pub use select::{PrRef, PrSelector};
pub use state::{
    IssueKind, OpenClosed, PrState, PrStateFilter, SortOrder, StateFilter, SubjectKind, ThreadState,
};
pub use switch::Switch;
pub use team_unit::{TeamUnit, UnitGrant, UnitLevel};
pub use url::{CloneUrl, CredentialRisk, credential_risks};
pub use user::{UserArg, resolve_users};
pub use vocab::{HookContentType, LockReason, PackageType, PrSort, RepoSort, UserSort};
pub use when::{CalendarDay, Deadline, DueDay, EndBound, TimeBound, check_window};
pub use yes::YesArg;

#[cfg(test)]
mod tests {
    /// Whether the flag `--long` on the leaf at `path` accepts a value nobody has heard of.
    fn accepts_unknown(path: &[&str], long: &str) -> bool {
        let mut cmd = crate::cli::command();
        cmd.build();
        let leaf = path.iter().fold(&cmd, |c, name| {
            c.find_subcommand(name).unwrap_or_else(|| panic!("no subcommand {name} in {path:?}"))
        });
        let arg = leaf
            .get_arguments()
            .find(|a| a.get_long() == Some(long))
            .unwrap_or_else(|| panic!("no --{long} on {path:?}"));
        // The flag's own parser, on its own: the leaf's required positionals and conflicts are
        // not what this is about.
        let alone = clap::Arg::new("v").long("v").value_parser(arg.get_value_parser().clone());
        clap::Command::new("t")
            .arg(alone)
            .try_get_matches_from(["t", "--v", "zz-unheard-of"])
            .is_ok()
    }

    /// Bug this prevents: typing a flag changing whether it rejects an unknown value. The lenient
    /// ones pass a value through to a server that may know it; the strict ones always refused.
    #[test]
    fn typed_flags_are_exactly_as_lenient_as_before() {
        let lenient: &[(&[&str], &str)] = &[
            (&["admin", "user", "create"], "visibility"),
            (&["admin", "user", "edit"], "visibility"),
            (&["admin", "user", "list"], "sort"),
            (&["admin", "org", "create"], "visibility"),
            (&["admin", "repo", "list"], "sort"),
            (&["admin", "runner", "list"], "status"),
            (&["webhook", "create"], "type"),
            (&["webhook", "create"], "content-type"),
            (&["webhook", "edit"], "content-type"),
            (&["package", "list"], "type"),
            (&["package", "view"], "type"),
            (&["package", "files"], "type"),
            (&["package", "delete"], "type"),
            (&["search", "repos"], "sort"),
        ];
        let strict: &[(&[&str], &str)] = &[
            (&["org", "create"], "visibility"),
            (&["org", "edit"], "visibility"),
            (&["team", "create"], "permission"),
            (&["team", "edit"], "permission"),
            (&["repo", "create"], "object-format"),
            (&["repo", "create"], "trust-model"),
            (&["repo", "edit"], "visibility"),
            (&["repo", "edit"], "default-merge-style"),
            (&["pr", "merge"], "style"),
            (&["pr", "list"], "state"),
            (&["run", "list"], "status"),
            (&["notification", "list"], "state"),
            (&["issue", "list"], "state"),
            (&["milestone", "list"], "state"),
            (&["milestone", "edit"], "state"),
            (&["project", "list"], "state"),
            (&["search", "issues"], "state"),
            (&["search", "repos"], "order"),
        ];
        for (path, long) in lenient {
            assert!(accepts_unknown(path, long), "{path:?} --{long} must accept any value");
        }
        for (path, long) in strict {
            assert!(!accepts_unknown(path, long), "{path:?} --{long} must reject an unknown value");
        }
    }

    /// Every argument of `cmd` and its subcommands, with the path of subcommand names that
    /// reaches it.
    fn walk(cmd: &clap::Command, path: &str, out: &mut Vec<(String, clap::Arg)>) {
        // A global argument is propagated to every subcommand: it is probed once, at the root.
        let root = path == "fjo";
        for arg in cmd.get_arguments().filter(|a| root || !a.is_global_set()) {
            out.push((path.to_owned(), arg.clone()));
        }
        for sub in cmd.get_subcommands() {
            walk(sub, &format!("{path} {}", sub.get_name()), out);
        }
    }

    /// Every argument of every command but `fjo raw`'s generated leaves, which are built only
    /// when a command line names one.
    fn built_arguments() -> Vec<(String, clap::Arg)> {
        let mut out = Vec::new();
        let mut cmd = crate::cli::command();
        cmd.build();
        walk(&cmd, "fjo", &mut out);
        out
    }

    /// Every argument of every command, `fjo raw`'s generated leaves included, with the path of
    /// subcommand names that reaches it.
    fn every_argument() -> Vec<(String, clap::Arg)> {
        let mut out = built_arguments();
        // `fjo raw` builds only the leaf a command line names, so each leaf is built on its own.
        for op in forgejo_client::meta::OPS {
            let leaf = fjo_raw::build::leaf_command(op);
            walk(&leaf, &format!("fjo raw {} {}", op.group, op.command), &mut out);
        }
        out
    }

    /// Bug this prevents: a user-valued argument typed `String`, where `@me` reaches the server
    /// as a login called `@me` instead of the authenticated user. An argument whose value names
    /// or whose name says it holds a user must parse as [`super::UserArg`], which is what resolves
    /// `@me`; `fjo raw` and `fjo api` pass values through as the API spells them, so they are
    /// not held to it. An `OWNER` is held to it too: it may be an organization, but `@me` is a
    /// user, so it can always be the authenticated one.
    #[test]
    fn every_user_valued_argument_is_a_user_arg() {
        const USER_VALUES: &[&str] = &["USER", "LOGIN", "USERNAME", "OWNER"];
        const USER_IDS: &[&str] = &[
            "user",
            "username",
            "login",
            "assignee",
            "assignees",
            "reviewer",
            "reviewers",
            "author",
            "actor",
        ];
        // Each with the reason it is not a `UserArg`.
        let allowed: &[(&str, &str)] = &[
            ("fjo g:login", "picks a saved account before there is a token to ask who @me is"),
            ("fjo g:sudo", "names someone else to act as; acting as yourself is no --sudo"),
            ("fjo mirror add username", "a credential on the mirrored host, not on this one"),
            ("fjo repo migrate auth_user", "a credential on the source forge, not on this one"),
            ("fjo admin user create username", "names an account that does not exist yet"),
        ];
        let user_arg = std::any::TypeId::of::<super::UserArg>();
        // A user in the same type, or a team.
        let principal = std::any::TypeId::of::<super::Principal>();
        let mut offenders = Vec::new();
        for (path, arg) in built_arguments() {
            if path.starts_with("fjo raw")
                || path.starts_with("fjo api")
                || !arg.get_action().takes_values()
            {
                continue;
            }
            let id = arg.get_id().as_str();
            let user_valued = USER_IDS.contains(&id)
                || arg
                    .get_value_names()
                    .into_iter()
                    .flatten()
                    .any(|v| USER_VALUES.contains(&v.as_str()));
            let parsed = arg.get_value_parser().type_id();
            if !user_valued || parsed == user_arg || parsed == principal {
                continue;
            }
            let at = format!("{path} {id}");
            if !allowed.iter().any(|(a, _)| *a == at) {
                offenders.push(at);
            }
        }
        assert!(offenders.is_empty(), "user-valued arguments not typed UserArg: {offenders:#?}");
    }

    /// Bug this prevents: a URL with a password in it, given where a user, an organization or a
    /// topic goes, sent to the server and quoted back. None of them can be a URL, so each argument
    /// that names one refuses it before any request, without repeating the password.
    #[test]
    fn an_argument_that_names_an_account_or_a_topic_refuses_a_url() {
        const NAMES: &[&str] =
            &["USER", "USERNAME", "LOGIN", "OWNER", "NEW-OWNER", "ORG", "TOPIC", "TOPICS"];
        // Each with the reason it takes one.
        let allowed: &[(&str, &str)] = &[
            (
                "fjo g:login",
                "the name of a saved login; an unknown one is refused by its own error",
            ),
            ("fjo mirror add username", "a credential on the mirrored host"),
            ("fjo repo migrate auth_user", "a credential on the host imported from"),
        ];
        let url = "https://bob:hunter2@h.test/x";
        let (mut probed, mut sent, mut told) = (0, Vec::new(), Vec::new());
        for (path, arg) in built_arguments() {
            let id = arg.get_id().as_str().to_owned();
            let named = arg
                .get_value_names()
                .into_iter()
                .flatten()
                .any(|v| NAMES.contains(&v.to_uppercase().as_str()));
            let at = format!("{path} {id}");
            if path.starts_with("fjo raw")
                || !(named || id == "org")
                || !arg.get_action().takes_values()
                || allowed.iter().any(|(a, _)| *a == at)
            {
                continue;
            }
            probed += 1;
            let (cmd, mut argv) = probe(&arg);
            argv.insert(0, "t".into());
            argv.push(url.into());
            match cmd.try_get_matches_from(argv) {
                Ok(_) => sent.push(at),
                Err(e) => match crate::exit::Fail::from(e) {
                    crate::exit::Fail::Run(e) if !e.to_string().contains("hunter2") => {
                        assert_eq!(e.exit_code(), 2, "{at}: {e}");
                    }
                    _ => told.push(at),
                },
            }
        }
        assert!(probed > 40, "the walk found only {probed} arguments");
        assert!(sent.is_empty(), "arguments that take a URL for a name: {sent:#?}");
        assert!(told.is_empty(), "refusals that repeat the password: {told:#?}");
    }

    /// `arg` alone on a command of its own, named as it is on its command line, so a refusal of a
    /// value is all that can go wrong parsing it.
    fn probe(arg: &clap::Arg) -> (clap::Command, Vec<std::ffi::OsString>) {
        let mut alone = clap::Arg::new(arg.get_id().clone())
            .allow_hyphen_values(true)
            .num_args(1)
            .value_parser(arg.get_value_parser().clone());
        if let Some(names) = arg.get_value_names() {
            alone = alone.value_names(names.iter().cloned());
        }
        let flag = match (arg.get_long(), arg.get_short()) {
            (Some(long), _) => {
                alone = alone.long(long.to_owned());
                Some(format!("--{long}"))
            }
            (None, Some(short)) => {
                alone = alone.short(short);
                Some(format!("-{short}"))
            }
            (None, None) => None,
        };
        let cmd = clap::Command::new("t").arg(alone);
        (cmd, flag.into_iter().map(Into::into).collect())
    }

    /// Bug this prevents: a value refused in clap's layout (`error: invalid value 'x' for
    /// '--limit <N>': invalid digit found in string`) and outside `FJO_ERROR_FORMAT=json`, whether
    /// a parser of ours refused it or one of clap's own: a number, a path, a boolean, a closed set
    /// of possible values, or text that is not UTF-8. Every argument of every command, `fjo api`'s
    /// and `fjo raw`'s included, is fed values some parser refuses; each refusal must come back as
    /// `fjo`'s own usage error, exit 2, in text and in JSON alike, and one clap worded names the
    /// argument it refused.
    #[test]
    fn every_refused_value_is_a_fjo_usage_error() {
        let mut invalid: Vec<std::ffi::OsString> = [
            "",
            " ",
            "zz-unheard-of",
            "!!",
            "#",
            "-5",
            "0",
            "1.5",
            "a/b",
            "a/b/c/d/e/f",
            "/",
            "99999999999999999999999",
            "ggg",
            "@",
        ]
        .into_iter()
        .map(Into::into)
        .collect();
        #[cfg(unix)]
        invalid.push(
            <std::ffi::OsStr as std::os::unix::ffi::OsStrExt>::from_bytes(b"\xff\xfe")
                .to_os_string(),
        );

        let mut offenders = Vec::new();
        let mut refused = 0;
        for (path, arg) in every_argument() {
            if !arg.get_action().takes_values() {
                continue;
            }
            let (cmd, flag) = probe(&arg);
            let shown = cmd.get_arguments().next().map(ToString::to_string).unwrap_or_default();
            for value in &invalid {
                let argv = std::iter::once("t".into()).chain(flag.iter().cloned());
                let Err(e) = cmd.clone().try_get_matches_from(argv.chain([value.clone()])) else {
                    continue;
                };
                let name = format!("{path} {shown} {value:?}");
                // A parser of ours words its own refusal; clap names no argument for text that is
                // not UTF-8, so neither can the rewording.
                let unnamed = super::Refusal::in_clap(&e).is_some()
                    || e.kind() == clap::error::ErrorKind::InvalidUtf8;
                match crate::exit::Fail::from(e) {
                    crate::exit::Fail::Run(err) => {
                        refused += 1;
                        assert_eq!(err.exit_code(), 2, "{name}: {err}");
                        let json = crate::exit::error_json(&err);
                        assert_eq!(json["error"]["code"], 2, "{name}: {json}");
                        assert_eq!(json["error"]["kind"], "usage", "{name}: {json}");
                        let message = json["error"]["message"].as_str().unwrap_or_default();
                        assert!(!message.contains("invalid value"), "{name}: {json}");
                        assert!(unnamed || message.contains(&shown), "{name} is not named: {json}");
                    }
                    crate::exit::Fail::Clap(e) => offenders.push(format!("{name}: {e}")),
                }
            }
        }
        assert!(offenders.is_empty(), "refused in clap's layout:\n{}", offenders.join("\n"));
        assert!(refused > 0, "no parser refused anything; the probe values are stale");
    }
}
