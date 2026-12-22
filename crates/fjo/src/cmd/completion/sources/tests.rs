//! Which arguments get which source, held to the whole tree.

use clap::{Arg, Command};

use super::*;

#[test]
fn ids_are_normalised_before_matching() {
    assert_eq!(normalise("add_label"), "label");
    assert_eq!(normalise("remove_labels"), "label");
    assert_eq!(normalise("g:host"), "host");
    assert_eq!(normalise("branches"), "branch");
    assert_eq!(normalise("prs"), "pr");
    assert_eq!(normalise("assignees"), "assignee");
    assert_eq!(normalise("s"), "s");
}

#[test]
fn type_match_beats_id_match() {
    let typed = Arg::new("label").long("label").value_parser(crate::args::refusing::<RepoArg>);
    assert_eq!(source_for("x", &typed), Some(Source::Repo));
    let plain = Arg::new("label").long("label");
    assert_eq!(source_for("x", &plain), Some(Source::Label));
    // A command-specific rule beats both.
    let positional = Arg::new("name").index(1);
    assert_eq!(source_for("secret get", &positional), Some(Source::Secret));
    assert_eq!(source_for("variable view", &positional), Some(Source::Variable));
    assert_eq!(source_for("x", &positional), None);
}

#[test]
fn an_argument_with_its_own_values_or_a_path_is_left_to_clap() {
    let path = Arg::new("label").long("label").value_hint(clap::ValueHint::FilePath);
    assert_eq!(source_for("x", &path), None);
    let flag = Arg::new("label").long("label").action(clap::ArgAction::SetTrue);
    assert_eq!(source_for("x", &flag), None);
    let values = Arg::new("label").long("label").value_parser(["a", "b"]);
    assert_eq!(source_for("x", &values), None);
}

#[test]
fn a_new_name_completes_nothing() {
    let name = Arg::new("branch").index(1);
    assert_eq!(source_for("branch create", &name), None);
    assert_eq!(source_for("branch view", &name), Some(Source::Branch));
}

fn tree() -> Command {
    let mut cmd = crate::cmd::completion::root();
    cmd.build();
    cmd
}

/// Value names of what a line makes up or measures: text, a file's name, a time, a pattern. An
/// argument with one of them has nothing on the instance to complete, unless its id says it names
/// something there ([`ADDRESSABLE`]).
const FREE_TEXT: &[&str] = &[
    "CODE",
    "COLOR",
    "CONTEXT",
    "DATE",
    "DAY",
    "DURATION",
    "EMAIL",
    "EXPANSION",
    "EXPR",
    "FILE",
    "GIT-ARGS",
    "GLOB",
    "GLOBS",
    "HEADER",
    "HEX",
    "INPUT",
    "KEY=VALUE",
    "KEY: VALUE",
    "LANGUAGE",
    "N",
    "NAME: VALUE",
    "NEW-NAME",
    "PASSWORD",
    "PATH",
    "PATH:LINE=TEXT",
    "PATTERN",
    "QUERY",
    "RRGGBB",
    "SECONDS",
    "SECRET",
    "SHA",
    "SIGNATURE-FILE",
    "SIZE",
    "TEXT",
    "TITLE",
    "TOKEN",
    "URL",
    "VALUE",
    "WHEN",
];

/// Arguments that name something and complete nothing, with why, beyond [`NO_SOURCE`], which also
/// keeps a rule from matching: `(command or group, argument id, reason)`, `""` for every command.
const UNLISTED: &[(&str, &str, &str)] = &[
    ("", "template", "a template of gh's kind, written on the line"),
    ("", "fjo:remote-nudge", "internal: what is left to do after a remote was added"),
    ("api", "endpoint", "a route of the API; `fjo raw` completes those it knows"),
    ("api", "method", "an HTTP method"),
    ("web", "method", "an HTTP method"),
    ("web", "target", "a path of the web pages"),
    ("auth login", "scope", "words the login page explains"),
    ("user token create", "scope", "words the login page explains"),
    ("admin user token create", "scope", "words the login page explains"),
    ("auth login", "token_name", "a name to give"),
    ("alias set", "name", "a name to give"),
    ("repo clone", "upstream_name", "a name to give"),
    ("repo fork", "fork_name", "a name to give"),
    ("repo fork", "remote_name", "a name to give"),
    ("repo fork", "upstream_name", "a name to give"),
    ("pr attachment upload", "name", "a name to give"),
    ("issue attachment upload", "name", "a name to give"),
    ("label edit", "new_name", "a name to give"),
    ("release upload", "name", "a name to give"),
    ("runner create", "name", "a name to give"),
    ("team edit", "name", "a name to give"),
    ("user token create", "name", "a name to give"),
    ("admin user token create", "name", "a name to give"),
    ("admin user create", "full_name", "a name to give"),
    ("admin user edit", "full_name", "a name to give"),
    ("admin org create", "full_name", "a name to give"),
    ("auth login", "ssh_agent_key", "a key in ssh-agent, which completion leaves alone"),
    ("auth login", "client_id", "from the instance's OAuth page, which no route lists"),
    ("auth git-credential", "operation", "git's word, not one a person types"),
    ("upgrade", "version", "a release of fjo, which only an upgrade asks GitHub for"),
    ("repo migrate", "url", "an address elsewhere"),
    ("repo edit", "external_tracker_format", "an address elsewhere"),
    ("repo edit", "external_tracker_pattern", "a pattern to write"),
    ("repo flag add", "flag", "a name to give"),
    ("repo flag set", "flag", "a name to give"),
    ("mirror add", "addres", "an address elsewhere"),
    ("repo list", "topic", "any topic at all"),
    ("pr create", "topic", "any topic at all"),
    ("topic add", "topic", "any topic at all"),
    ("topic set", "topic", "any topic at all"),
    ("pr review", "review", "listed one pull request at a time, by `pr review list`"),
    ("pr threads", "review", "listed one pull request at a time, by `pr review list`"),
    ("pr comment", "edit", "listed one conversation at a time, by the `view` of it"),
    ("pr comment", "delete", "listed one conversation at a time, by the `view` of it"),
    ("pr reply", "to", "listed one conversation at a time, by the `view` of it"),
    ("pr resolve", "comment", "listed one conversation at a time, by the `view` of it"),
    ("pr unresolve", "comment", "listed one conversation at a time, by the `view` of it"),
    ("pr attachment", "comment", "listed one conversation at a time, by the `view` of it"),
    ("pr attachment", "current", "listed one conversation at a time, by the `view` of it"),
    ("pr attachment", "id", "listed one conversation at a time, by the `view` of it"),
    ("pr attachment", "name", "listed one conversation at a time, by the `view` of it"),
    ("issue comment", "edit", "listed one conversation at a time, by the `view` of it"),
    ("issue comment", "delete", "listed one conversation at a time, by the `view` of it"),
    ("issue attachment", "comment", "listed one conversation at a time, by the `view` of it"),
    ("issue attachment", "current", "listed one conversation at a time, by the `view` of it"),
    ("issue attachment", "id", "listed one conversation at a time, by the `view` of it"),
    ("issue attachment", "name", "listed one conversation at a time, by the `view` of it"),
    ("reaction", "comment", "listed one conversation at a time, by the `view` of it"),
    ("project", "id", "for two boards of one title, which the refusal lists"),
    ("project column", "column", "listed one board at a time, by `project view`"),
    ("project column", "before", "listed one board at a time, by `project view`"),
    ("project column", "after", "listed one board at a time, by `project view`"),
    ("project card", "column", "listed one board at a time, by `project view`"),
    ("project card", "to", "listed one board at a time, by `project view`"),
    ("release delete-asset", "name", "listed one release at a time, by `release view`"),
    ("release edit-asset", "name", "listed one release at a time, by `release view`"),
    ("run list", "event", "a word of the server's, which it refuses by name"),
    ("webhook", "event", "a word of the server's, which it refuses by name"),
    ("reaction", "content", "a word of the server's, which it refuses by name"),
    ("team", "unit", "a word of the server's, which it refuses by name"),
    ("quota rules", "subject", "a word of the server's, which it refuses by name"),
    ("admin quota rule", "subject", "a word of the server's, which it refuses by name"),
    ("run", "job", "listed one run at a time, by `run view` and `run artifacts`"),
    ("run artifacts", "name", "listed one run at a time, by `run view` and `run artifacts`"),
    ("run download", "name", "listed one run at a time, by `run view` and `run artifacts`"),
    ("ci logs", "job", "listed one run at a time, by `run view` and `run artifacts`"),
    ("run watch", "expect_head", "a commit being waited for"),
    ("user token delete", "token", "its list needs the account's password"),
    ("user gpg-key verify", "key_id", "from the challenge `gpg-key verify` prints"),
    ("browse", "target", "a number, a commit or a path, whichever the page is of"),
    ("times delete", "id", "listed one issue at a time, by `times list`"),
    ("package", "name", "listed one owner and kind of package at a time, by `package list`"),
    ("package", "version", "listed one owner and kind of package at a time, by `package list`"),
    ("admin user list", "login_name", "an authentication source, which no route lists"),
    ("admin user list", "source_id", "an authentication source, which no route lists"),
    ("admin user create", "login_name", "an authentication source, which no route lists"),
    ("admin user create", "source_id", "an authentication source, which no route lists"),
    ("admin user key delete", "id", "listed one account at a time, by `admin user key list`"),
    ("admin user token delete", "name", "listed one account at a time, by `admin user token list`"),
    ("admin user token delete", "id", "listed one account at a time, by `admin user token list`"),
    ("user edit", "language", "any the instance has, which no route lists"),
    ("user edit", "theme", "any the instance has, which no route lists"),
    ("admin runner delete", "runner", "runners are listed per scope at once"),
];

/// Whether an argument at `path` is excused by `table`.
fn excused(table: &[(&str, &str, &str)], path: &str, id: &str) -> bool {
    table.iter().any(|(under, i, _)| (under.is_empty() || is_under(path, under)) && *i == id)
}

/// The audit: every argument that takes a value has a source, or clap completes it, or it is free
/// text by its value name, or one of the tables says why it has none. This is what holds a command
/// added later to completion.
#[test]
fn every_argument_has_a_completion_source_or_a_reason() {
    fn visit(cmd: &Command, path: &str, missing: &mut Vec<String>) {
        for arg in cmd.get_arguments().filter(|a| path.is_empty() || !a.is_global_set()) {
            if left_to_clap(arg) || source_for(path, arg).is_some() {
                continue;
            }
            let id = normalise(arg.get_id().as_str());
            let names: Vec<&str> =
                arg.get_value_names().unwrap_or_default().iter().map(|n| n.as_str()).collect();
            let addressable = ADDRESSABLE.contains(&id.as_str())
                || names.iter().any(|n| ADDRESSABLE_NAMES.contains(n));
            let free = !addressable && names.iter().all(|n| FREE_TEXT.contains(n));
            if !free && !excused(NO_SOURCE, path, &id) && !excused(UNLISTED, path, &id) {
                missing.push(format!("{path}: {} ({})", arg.get_id(), names.join(",")));
            }
        }
        for sub in cmd.get_subcommands().filter(|s| !(path.is_empty() && s.get_name() == "raw")) {
            let deeper = if path.is_empty() {
                sub.get_name().to_owned()
            } else {
                format!("{path} {}", sub.get_name())
            };
            visit(sub, &deeper, missing);
        }
    }
    let mut missing = Vec::new();
    visit(&tree(), "", &mut missing);
    assert!(
        missing.is_empty(),
        "these arguments complete nothing and nothing says why; give each a source in \
         completion::sources, or a reason in NO_SOURCE or UNLISTED:\n{}",
        missing.join("\n")
    );
}

/// Every [`NO_SOURCE`] and [`UNLISTED`] entry names a real argument, so the list cannot rot into excuses for
/// arguments that no longer exist.
#[test]
fn every_no_source_entry_names_a_real_argument() {
    fn has(cmd: &Command, path: &str, under: &str, id: &str) -> bool {
        let here = (under.is_empty() || is_under(path, under))
            && cmd.get_arguments().any(|a| normalise(a.get_id().as_str()) == id);
        here || cmd.get_subcommands().any(|s| {
            let deeper = if path.is_empty() {
                s.get_name().to_owned()
            } else {
                format!("{path} {}", s.get_name())
            };
            has(s, &deeper, under, id)
        })
    }
    let tree = tree();
    for (under, id, reason) in NO_SOURCE.iter().chain(UNLISTED) {
        assert!(!reason.is_empty());
        assert!(
            has(&tree, "", under, id),
            "an excuse names {under}: {id}, which is not an argument"
        );
    }
}

/// The whole inventory, so a reviewer sees which arguments a change gave or took a source.
#[test]
fn completion_sources() {
    let lines: Vec<String> = inventory(&tree())
        .into_iter()
        .map(|(path, id, source, rule)| format!("{path:<34} {id:<22} {source:<12?} {rule:?}"))
        .collect();
    insta::assert_snapshot!(lines.join("\n"));
}

#[test]
fn hosts_and_logins_come_from_hosts_toml_without_a_request() {
    crate::runtime::testing::install(crate::runtime::testing::Seam {
        transport: std::sync::Arc::new(crate::cmd::support::testing::transport()),
        git: crate::cmd::support::testing::checkout,
    });
    let ctx = Context::read(
        super::super::Shell::Fish,
        vec!["fjo".into(), "--host".into(), "".into()],
        2,
        &super::super::root(),
    );
    let hosts = local(Source::Host, &ctx);
    let logins = local(Source::Login, &ctx);
    crate::runtime::testing::clear();
    assert_eq!(hosts, [Item::new("forge.test", "")]);
    assert_eq!(logins, []);
}

#[test]
fn help_topics_and_commands_are_offered_to_help() {
    let ctx = Context::read(
        super::super::Shell::Fish,
        vec!["fjo".into(), "help".into()],
        2,
        &super::super::root(),
    );
    let found: Vec<String> = local(Source::HelpTopic, &ctx).into_iter().map(|i| i.value).collect();
    for want in ["environment", "exit-codes", "pr", "doctor"] {
        assert!(found.contains(&want.to_owned()), "{want}: {found:?}");
    }
}

/// Bug this prevents: an id such as `commit` or `target` taken for a revision where the value
/// name says it is a SHA, a path or a method (`pr merge --commit SHA`, `browse [NUMBER | SHA |
/// PATH]`, `web [METHOD] PATH`).
#[test]
fn a_value_name_that_says_otherwise_is_no_revision() {
    let tree = tree();
    let found: Vec<(String, String)> =
        inventory(&tree).into_iter().map(|(p, id, _, _)| (p, id)).collect();
    for (leaf, id) in
        [("pr merge", "commit"), ("browse", "commit"), ("browse", "target"), ("web", "target")]
    {
        assert!(!found.contains(&(leaf.to_owned(), id.to_owned())), "{leaf} {id} got a source");
    }
    // A REF stays one.
    assert!(found.contains(&("run list".to_owned(), "commit".to_owned())));
    // A push mirror is not a git remote, and a remote being added has no name to offer.
    let sources = inventory(&tree);
    let of = |leaf: &str, id: &str| {
        sources.iter().find(|(p, i, _, _)| p == leaf && i == id).map(|(_, _, s, _)| *s)
    };
    assert_eq!(of("mirror delete", "remote"), Some(Source::PushMirror));
    assert_eq!(of("repo create", "remote"), None);
    assert_eq!(of("pr create", "remote"), Some(Source::Remote));
}
