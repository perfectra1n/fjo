//! The plumbing every layer-3 group shares: field tables, the `--json`/`--jq`/`--template`
//! triad, pagination caps, prompting, and the stderr note.
//!
//! # Why this module exists
//!
//! It did not, for a while, and the reason is worth recording because it shaped six other
//! files. `cmd/mod.rs` was frozen while several groups were built out in parallel: a module can
//! only be declared from a file that already exists, so no wave could add a neutral
//! `cmd/support.rs` without colliding with the others. Each wave grew a private copy instead —
//! `cmd/admin/support.rs`, `cmd/run/emit.rs`, `cmd/repo/shared.rs`, `cmd/auth/common.rs`,
//! `cmd/issue/shared.rs` and `cmd/times/porcelain.rs` — and one of them was then reached
//! *across* into, so eleven command groups imported `crate::cmd::admin::support` for
//! general-purpose output plumbing: a dependency graph claiming repository topics depend on
//! instance administration.
//!
//! The copies had already begun to disagree. Six adapters from the generated field tables
//! described the same `Vec<String>` field three different ways; two `split_editor_text`s each
//! mishandled a different half of what a Windows editor writes; two `label_ids` disagreed about
//! whether an organization's labels count.
//!
//! Everything genuinely common now lives here. What stayed behind stayed deliberately: a
//! helper that needs a `PullRequest`, an `Issue` or a `Label` is domain code, and moving it here
//! would relocate the coupling rather than remove it.
//!
//! # The rules it encodes
//!
//! 1. **`--json` field discovery answers before any HTTP request.** Bare `--json` prints the
//!    field list to stdout and exits 0 (`docs/output.md`, divergence 2), and it must work with
//!    no token, no network, and no configured host. Every entry point that resolves `--json`
//!    ([`emit::Emit::prepare`] and [`machine::Triad`]'s callers) is called
//!    *before* the runtime is built.
//! 2. **A command never decides its own presentation.** The machine-versus-human fork lives in
//!    the facade here, so a group cannot accidentally print a table into a pipe or a
//!    banner into `head -1`.
//! 3. **Progress and advice go to stderr, and only for a terminal.** [`note`].
//! 4. **Prompting needs stdin *and* stdout to be real terminals**, per
//!    `docs/porcelain-conventions.md`. [`interact`].
//!
//! # One facade
//!
//! [`emit::Emit`] is the output facade: [`emit::Emit::prepare`] answers `--json` against a
//! [`emit::FieldTable`] before the runtime exists, and the bound `Emit` decides between the
//! machine document and the human view, writing to `--output` or stdout (or, in a test, a
//! buffer).

use std::io::Write;

use forgejo_core::config::HostFlag;
use forgejo_core::error::render::{Command, Identity};
use forgejo_core::error::{Error, ErrorKind, Resource};
use forgejo_core::http::redact;
use forgejo_core::types::RepoSlug;

use crate::exit::ErrorFormat;
use crate::output::Term;

pub mod branch;
pub mod drafts;
pub mod editor;
pub mod emit;
pub mod fields;
pub mod filters;
pub mod fs;
pub mod glob;
pub mod interact;
pub mod machine;
pub mod page;
pub mod poll;
pub mod render;
pub mod resolve;
pub mod select;
pub mod set_edit;
pub mod steps;
pub mod tags;
pub mod targets;
#[cfg(test)]
pub mod testing;
pub mod token;
pub mod transfer;
pub mod tree_moves;
pub mod unzip;
pub mod value_file;
pub mod web;

pub use editor::{
    BodyOpts, TitleBody, WHOLE_BUFFER_HELP, editor_seed, read_flagged, read_source,
    split_editor_text,
};
pub use emit::{Emit, FieldTable, Prepared, Shown, Sink, no_document, print_and_end};
pub use interact::{Action, Ext, Interact, can_prompt, confirm, may_prompt, open_url};
pub use page::{
    DEFAULT_LIMIT, Fetched, Walked, Window, banner, envelope, fetch, limit, plural_s,
    truncation_banner,
};
pub use poll::{Interval, Outage, Tick, Ticker, Timeout};
pub use set_edit::{Compare, SetEdit};
pub use value_file::{FileArg, Shape};
pub use web::{ListPage, WebUrl, left_behind};

/// A usage error: exit 2, and the message is the whole content.
pub use forgejo_core::error::{not_made, usage};

/// All of `stdin`, as text, for a flag whose value was `-`.
///
/// `flag` is what asked for it, as typed (`--body-file -`), so a failure names the flag; empty
/// when nothing on the command line did. The reader is a parameter so a test needs no real
/// stdin.
pub fn read_stdin(
    flag: &str,
    stdin: &mut dyn std::io::Read,
) -> forgejo_core::error::Result<String> {
    let mut buf = String::new();
    stdin.read_to_string(&mut buf).map_err(|e| stdin_failed(flag, &e))?;
    Ok(buf)
}

/// [`read_stdin`], as bytes, for a value that need not be text.
pub fn read_stdin_bytes(
    flag: &str,
    stdin: &mut dyn std::io::Read,
) -> forgejo_core::error::Result<Vec<u8>> {
    let mut buf = Vec::new();
    stdin.read_to_end(&mut buf).map_err(|e| stdin_failed(flag, &e))?;
    Ok(buf)
}

fn stdin_failed(flag: &str, e: &std::io::Error) -> Error {
    if flag.is_empty() {
        usage(format!("could not read stdin: {e}"))
    } else {
        usage(format!("{flag}: could not read stdin: {e}"))
    }
}

/// A local "there is no such thing here" that reads like the server's own 404.
pub fn not_found(kind: Resource, id: impl std::fmt::Display, slug: &RepoSlug) -> Error {
    Error::new(ErrorKind::ResourceNotFound {
        kind,
        id: redact::name(&id.to_string()).into_owned(),
        slug: Some(slug.clone()),
        org: None,
        // Discovered locally: there was no server reply to quote.
        server_message: None,
    })
}

/// Build the runtime once, give `emit` its terminal, and run `verb` with both.
///
/// A group's `run` calls it after [`Emit::prepare`] and after any check of the command line that
/// needs no runtime, so a bare `--json` needs no host and a contradiction in the flags is refused
/// without a credential lookup. What a check produced travels into `verb` by capture. The runtime is `&mut`
/// because a request on the web session may renew the session it holds.
pub fn in_runtime(
    globals: &crate::global::GlobalOpts,
    emit: Emit,
    verb: impl AsyncFnOnce(&mut crate::runtime::Runtime, &mut Emit) -> forgejo_core::Result<()>,
) -> forgejo_core::Result<()> {
    with_runtime(globals, async |rt| {
        let mut emit = emit.bind(rt.term());
        verb(rt, &mut emit).await
    })
}

/// [`in_runtime`] for a group that binds its [`Emit`] itself: one whose verbs share a context
/// that owns it (`issue`'s `Cx`), or one that prints after the runtime is gone (`status`).
pub fn with_runtime(
    globals: &crate::global::GlobalOpts,
    verb: impl AsyncFnOnce(&mut crate::runtime::Runtime) -> forgejo_core::Result<()>,
) -> forgejo_core::Result<()> {
    crate::runtime::block_on(async move {
        let mut rt = crate::runtime::Runtime::new(globals)?;
        verb(&mut rt).await
    })
}

/// The typed API surface over the runtime's client.
///
/// `Api` owns a `Client`, and `Client` is one `Arc`, so this is a refcount bump rather than a
/// second connection pool.
pub fn api(rt: &crate::runtime::Runtime) -> forgejo_client::Api {
    forgejo_client::Api::new(rt.client().clone())
}

/// A typed model as a `serde_json::Value`, for the machine path.
///
/// Infallible in practice — every generated model is a plain struct of JSON-representable
/// fields — but a `Decode` error is a far better report than an `unwrap` if that ever changes.
pub fn to_value<T: serde::Serialize + ?Sized>(
    value: &T,
) -> forgejo_core::error::Result<serde_json::Value> {
    serde_json::to_value(value).map_err(|e| {
        Error::new(ErrorKind::Decode {
            pointer: "/".to_owned(),
            expected: format!("a JSON-representable model: {e}"),
            body_excerpt: String::new(),
        })
    })
}

/// The error for a value that is required, missing, and cannot be asked for.
///
/// Naming the flag is the whole content of the message: "title is required" sends the reader to
/// the manual, "pass --title" does not.
pub fn missing(flag: &str, what: &str) -> Error {
    usage(format!("{what} is required; pass {flag} when prompting is unavailable"))
}

/// The "nothing matched" note. **Emptiness is exit 0**, so this is a note and not an error.
pub fn empty_note(term: &Term, what: &str) {
    note(term, &format!("no {what} matched"));
}

/// A progress or status line. **stderr**, and only when the output terminal is real.
///
/// stdout is the machine channel: `fjo topic add rust --json topics | jq` must not receive
/// prose. The TTY check is because a note in a log file nobody reads is just noise.
///
/// `writeln!` with the result discarded rather than `eprintln!`: `eprintln!` *panics* when the
/// write fails, so `fjo issue list 2>&1 | head -1` would abort the process on `EPIPE` instead
/// of printing a table. A note is advisory; failing to deliver it is not worth a crash.
pub fn note(term: &Term, message: &str) {
    if term.tty {
        let _ = writeln!(crate::output::stderr(), "{message}");
    }
}

/// Whether `e` is a `500` whose answer has no reason in it. Forgejo gives one to an administrator
/// only, and then there is nothing to guess.
pub fn gave_no_reason(e: &forgejo_core::Error) -> bool {
    let forgejo_core::ErrorKind::ServerError { status: 500, server_message: said } = e.kind()
    else {
        return false;
    };
    // An answer whose message is empty is quoted whole.
    let answer = serde_json::from_str::<serde_json::Value>(said).ok();
    said.trim().is_empty() || answer.is_some_and(|a| a["message"].as_str() == Some(""))
}

/// Something the caller needs even when nobody is watching. **stderr, always.**
///
/// The difference from [`note`] is who the message is for. A note is advisory — a hint a human
/// might like and a script has no use for — so gating it on a TTY keeps logs free of noise, and
/// that reasoning is right for what `note` carries.
///
/// It is wrong for a message reporting that the command did *not* fully do what its output
/// implies, which is exactly what a script cannot infer and most needs. The case this was added
/// for: an AGit push is accepted, the pull request exists, and reading it back fails. Exit 0 with
/// an empty stdout is then indistinguishable from success to `URL=$(fjo pr create --agit …)`,
/// and gating the only explanation on a TTY makes it a silent failure in precisely the situation
/// where it matters.
///
/// Same discarded `writeln!` as `note`, for the same reason: `eprintln!` panics on `EPIPE`.
pub fn warn(message: &str) {
    let _ = writeln!(crate::output::stderr(), "{message}");
}

/// Say what a removal that Forgejo answered with a success did: it answers 204 whether or not there
/// was anything to remove. `before` is the lookup made ahead of it, which tells the two apart;
/// made after it, it would find nothing either way. It decides the words and nothing else, since
/// it has fewer answers than the removal: a 404 is also what an outsider is told of a member who is
/// not public. `removed` is `removed ada from acme`, and `absent` `ada is not in acme`.
pub fn removal(term: &Term, before: forgejo_core::Result<()>, removed: &str, absent: &str) {
    match removal_words(before, absent) {
        None => note(term, removed),
        Some(words) => warn(&words),
    }
}

/// What to say of a removal that is not known to have removed anything.
fn removal_words(before: forgejo_core::Result<()>, absent: &str) -> Option<String> {
    match before {
        Ok(()) => None,
        Err(e) if e.answered_not_found() => Some(format!("{absent}; nothing to remove")),
        Err(e) => Some(format!(
            "{absent} now; fjo could not read whether that was so before: {}",
            forgejo_core::error::render::error_line(&e)
        )),
    }
}

/// Say on stderr where what the user wrote is kept, now that sending it failed with `e`: `say` has
/// the words, given that the write may have arrived all the same and how to find out
/// ([`render::arrival`](forgejo_core::error::render::arrival)), which it has to repeat. The error
/// that comes back does not say that a second time, unless it is written as JSON: a program reads
/// the error and not the line before it. Where the command has explained it in the error already
/// ([`Error::with_arrival`]), `say` points there instead.
pub fn say_kept(e: Error, say: impl FnOnce(Option<&str>) -> String) -> Error {
    let instance = crate::session::instance().map(String::from);
    let arrival = forgejo_core::error::render::arrival(&e, instance.as_deref());
    if arrival.is_some() && e.ctx.says_arrival {
        warn(&say(Some("may have arrived: see below")));
        return e;
    }
    warn(&say(arrival.as_deref()));
    let read_alone = matches!(ErrorFormat::from_env(), Ok(ErrorFormat::Json));
    if arrival.is_some() && !read_alone { e.having_said_arrival() } else { e }
}

/// `fjo <words>` on the instance this command runs against, acting as it does: a command for a
/// message made where the global flags are not at hand. Where they are, [`Reach`] also knows the
/// host and the repository typed before the instance was settled.
pub fn command(words: &str) -> Command {
    let cmd = Command::new(words);
    match crate::session::instance() {
        Some(h) => cmd.with_host(h.as_str()),
        None => cmd,
    }
}

/// How a `fjo` command printed in a hint or a retry reaches the instance and the identity this
/// one ran as: a [`Command`] from the shared builder with `--host`, then `--login` and `--sudo`
/// as typed.
///
/// The caller adds the rest in parts: data the user or the server named as
/// [`Command::operand`] or [`Command::flag_value`], constant flags with [`Command::flag`]. So a
/// value is never pasted into the command's words, and an operand starting with `-` is put
/// behind `--`, where it is not read as a flag.
///
/// `--host` is the instance as `hosts.toml` saves it once the command has picked one
/// ([`crate::session::instance`]); before that, the host typed with `--host`, or named only by
/// `-R HOST/OWNER/NAME` (the retry need not repeat `-R`).
///
/// It holds the host as a [`HostFlag`], so a password typed into `--host` cannot reach a hint.
#[derive(Debug, Clone)]
pub struct Reach<'a> {
    host: Option<HostFlag>,
    /// The repository typed with `-R`.
    repo: Option<&'a RepoSlug>,
    identity: Identity,
}

impl<'a> Reach<'a> {
    /// The reach of a command run with `globals`.
    pub fn of(globals: &'a crate::global::GlobalOpts) -> Self {
        let named = || {
            let repo = globals.repo.as_ref()?.host.as_ref()?;
            Some(HostFlag::typed(&repo.as_flag()))
        };
        let host = crate::session::instance()
            .or_else(|| globals.host.as_deref().map(HostFlag::typed))
            .or_else(named);
        Self {
            host,
            repo: globals.repo.as_ref().map(|repo| &repo.slug),
            identity: globals.identity(),
        }
    }

    /// `fjo <words>` reaching the same instance as the same user. `words` are the verb, pasted
    /// as given; data goes in through the returned [`Command`].
    pub fn command(&self, words: &str) -> Command {
        self.build(words)
    }

    /// [`Reach::command`] in the repository typed with `-R` too: what a refusal made before the
    /// runtime exists names, when nothing but the flags typed says where the command acts.
    /// Pasted where this command ran, it reaches the same instance and repository.
    pub fn typed(&self, words: &str) -> Command {
        let cmd = self.command(words);
        match self.repo {
            Some(repo) => cmd.with_repo(repo),
            None => cmd,
        }
    }

    /// [`Reach::command`] in `repo`, the repository this command acted on: `-R` always, so the
    /// command means the same wherever it is pasted.
    pub fn in_repo(&self, words: &str, repo: &RepoSlug) -> Command {
        self.command(words).with_repo(repo)
    }

    /// `fjo <words>` for someone else to run: the same instance, but none of this command's
    /// identity flags, since `--login` names one of the caller's saved accounts and `--sudo`
    /// would act as whoever the caller named, not as the one asked to run it.
    pub fn for_another(&self, words: &str) -> Command {
        self.build(words).for_another()
    }

    /// `fjo <words>` as the caller, for a command that refuses `--sudo` (a package registry
    /// write acts as the token's own user): `--host` and `--login`, no `--sudo`.
    pub fn without_sudo(&self, words: &str) -> Command {
        self.build(words).without_sudo()
    }

    /// `fjo config set KEY VALUE` for this instance: `value` stands for the reader's own.
    ///
    /// For the host, since a setting of its own is read before the one for every host.
    pub fn set_config(key: &str, value: &str) -> Command {
        let cmd = Command::new("config set").operand(key).operand(value);
        match crate::session::instance() {
            Some(host) => cmd.with_host(host.as_str()),
            None => cmd,
        }
    }

    fn build(&self, words: &str) -> Command {
        let cmd = Command::new(words).acting_as(self.identity.clone());
        match &self.host {
            Some(h) => cmd.with_host(h.as_str()),
            None => cmd,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Bug this prevents: `pr edit 5 --milestone https://bob:secret@…` refused with the password
    /// in the message or in its `request:` line. A label, a milestone, an asset, a package or a
    /// quota rule may be called anything, so each command takes the name, and what it says about
    /// one that is not there shows the URL without its userinfo.
    #[test]
    fn a_name_that_is_a_url_is_quoted_without_its_password() {
        use forgejo_core::http::FakeTransport;
        use forgejo_core::http::Method;
        use forgejo_core::http::transport::Canned;
        let url = "https://bob:hunter2@h.test/x";
        // Read inside a message, this one ends at the quote.
        let quoted = "https://bob:12'hunter2@h.test/x";
        let cases: &[&[&str]] = &[
            &["label", "edit", url, "--name", "x", "-R", "o/r"],
            &["label", "delete", url, "--yes", "-R", "o/r"],
            &["label", "delete", quoted, "--yes", "-R", "o/r"],
            &["milestone", "edit", url, "--title", "x", "-R", "o/r"],
            &["milestone", "delete", url, "--yes", "-R", "o/r"],
            &["issue", "edit", "5", "--add-label", url, "-R", "o/r"],
            &["pr", "edit", "5", "--milestone", url, "-R", "o/r"],
            &["release", "delete-asset", "v1", url, "--yes", "-R", "o/r"],
            &["package", "view", url, "--owner", "o"],
            &["package", "delete", url, "1", "--type", "generic", "--owner", "o", "--yes"],
            &["variable", "get", url, "-R", "o/r"],
            &["secret", "delete", url, "--yes", "-R", "o/r"],
            &["quota", "rules", "view", url],
            &["quota", "groups", "view", url],
        ];
        let mut failed = std::collections::BTreeSet::new();
        let echo = r#"{"message":"nothing is called https://bob:hunter2@h.test/x"}"#;
        for missing in [Canned::json(404, "{}"), Canned::json(404, echo), Canned::json(200, "[]")] {
            for argv in cases {
                let release = r#"{"id":1,"tag_name":"v1","assets":[]}"#;
                let pull = r#"{"number":5,"title":"t","labels":[],"state":"open"}"#;
                let fake = std::sync::Arc::new(
                    FakeTransport::new()
                        .on(
                            Method::GET,
                            "/api/v1/repos/o/r/releases/tags/v1",
                            Canned::json(200, release),
                        )
                        .on(Method::GET, "/api/v1/repos/o/r/issues/5", Canned::json(200, pull))
                        .on(Method::GET, "/api/v1/repos/o/r/pulls/5", Canned::json(200, pull))
                        .fallback(missing.clone()),
                );
                let Err(e) = testing::run_argv(argv, fake, testing::checkout) else {
                    continue;
                };
                failed.insert(argv);
                let color = forgejo_core::error::render::Color::Never;
                let shown = forgejo_core::error::render::render(&e, color);
                let json = crate::exit::error_json(&e).to_string();
                assert!(!shown.contains("hunter2"), "{argv:?}\n{shown}");
                assert!(!json.contains("hunter2"), "{argv:?}\n{json}");
            }
        }
        assert_eq!(failed.len(), cases.len(), "only these failed: {failed:#?}");
        let e = not_found(Resource::Branch, url, &"o/r".parse().unwrap());
        assert!(!e.to_string().contains("hunter2"), "{e}");
    }

    /// A retry carries the instance and identity flags as typed, quoted, and nothing else.
    #[test]
    fn a_reached_command_carries_host_login_and_sudo() {
        let mut g = crate::global::GlobalOpts::default();
        assert_eq!(Reach::of(&g).command("org list").to_string(), "fjo org list");
        g.host = Some("staging.example".to_owned());
        g.login = Some("ops".to_owned());
        g.sudo = Some("bob smith".to_owned());
        assert_eq!(
            Reach::of(&g).command("org view").operand("acme").to_string(),
            "fjo org view acme --host staging.example --login ops --sudo 'bob smith'"
        );
        // A command for someone else to run keeps the instance and none of the identity.
        assert_eq!(
            Reach::of(&g).for_another("org list").to_string(),
            "fjo org list --host staging.example"
        );
        // A command that refuses --sudo keeps the account and drops whoever --sudo named.
        assert_eq!(
            Reach::of(&g).without_sudo("package upload").to_string(),
            "fjo package upload --host staging.example --login ops"
        );

        // A host named only by -R is carried as --host.
        let g = crate::global::GlobalOpts {
            repo: Some(forgejo_core::types::RepoRef {
                host: Some(forgejo_core::config::NamedHost::parse("git.b.example").unwrap()),
                slug: "acme/thing".parse().unwrap(),
            }),
            ..Default::default()
        };
        assert_eq!(
            Reach::of(&g).command("org list").to_string(),
            "fjo org list --host git.b.example"
        );
    }

    /// Bug this prevents: an identity value or an operand starting with `-` read as a flag when
    /// the printed command is pasted.
    #[test]
    fn a_reached_command_keeps_dashed_values_values() {
        let g = crate::global::GlobalOpts { login: Some("-ops".to_owned()), ..Default::default() };
        assert_eq!(
            Reach::of(&g).command("org view").operand("-acme").to_string(),
            "fjo org view --login=-ops -- -acme"
        );
    }

    /// Commands that mean the same whatever `--host`, `-R`, `--login` or `--sudo` this one was
    /// given: they send nothing, or are only a shape to fill in.
    const SAME_EVERYWHERE: &[&str] = &[
        "--help",
        "--version",
        "alias ",
        // Lists every saved host.
        "auth status",
        "completion ",
        "help",
        "man",
        "raw search",
        // Chooses among this checkout's remotes, whichever host each is on.
        "repo set-default",
        "schema",
        "upgrade",
        // The command itself, or its help: `fjo {}`, `fjo {name} --help`.
        "{",
    ];

    /// Commands named rather than suggested, each with why nothing more could be said there.
    const NAMED: &[(&str, &str)] = &[
        // Answered while the command line is being read, before its flags are known.
        ("args/duration.rs", "times delete"),
        ("args/duration.rs", "times reset"),
        ("cmd/admin/adopt.rs", "admin adopt list"),
        ("cli.rs", "-R myorg/myrepo pr list"),
        ("raw.rs", "raw {group} {leaf}"),
        // The shape of the command that was typed, to be typed again.
        ("web.rs", "web {one} owner/repo/projects/3"),
        ("web.rs", "web METHOD PATH"),
        ("api/mod.rs", "api"),
        ("api/mod.rs", "raw GROUP OP {flag}"),
        ("cmd/schema.rs", "raw issue list-issues --json"),
        // What a command reads or offers, not one to run.
        ("cmd/ci/mod.rs", "ci status --json"),
        ("cmd/project/parse.rs", "project"),
        ("cmd/repo/set_default.rs", "pr view"),
        ("cmd/repo/set_default.rs", "ci"),
        ("types/ids.rs", "issue view '#42'"),
        ("error/render.rs", "auth setup-git"),
        // An example host, when none is known.
        ("error/render.rs", "auth login --host git.example.org"),
        // What printed the session, not something to run here.
        ("runtime.rs", "auth export --web"),
        // The subject of a sentence, not something to run.
        ("raw.rs", "raw {} {}"),
        ("web.rs", "web takes"),
        ("cmd/support/interact.rs", "doctor"),
        // What made a value, said of one that is broken; which login it is for is not known.
        ("cmd/doctor/offline.rs", "auth export --web"),
        ("cmd/run/list.rs", "ci finds"),
        ("cmd/nodeinfo.rs", "quota and AGit"),
        ("cmd/auth/status.rs", "web and"),
        ("cmd/auth/status.rs", "project"),
        ("error/render.rs", "pr checks does"),
        // To be given the address the message names.
    ];

    /// The commands a line of source names, each without its `fjo`: what follows it in backticks,
    /// and elsewhere (a string of its own, after a `|`, in a sentence) what starts with one of
    /// the subcommands `names`, since a sentence says what fjo does as well.
    fn commands_in<'a>(text: &'a str, names: &[&str]) -> Vec<&'a str> {
        let mut found = Vec::new();
        for (at, _) in text.match_indices("fjo ") {
            let said = &text[at + "fjo ".len()..];
            let before = text[..at].chars().next_back();
            if before.is_some_and(|c| c.is_alphanumeric() || matches!(c, '_' | '-' | '/' | '.')) {
                continue;
            }
            let quoted = before == Some('`');
            let first = said.split(|c: char| !c.is_alphanumeric() && c != '-').next();
            if quoted || first.is_some_and(|word| names.contains(&word)) {
                let end = said.find(if quoted { '`' } else { '"' }).unwrap_or(said.len());
                found.push(said[..end].trim_end_matches('\\').trim());
            }
        }
        found
    }

    /// Bug this prevents: a command named after a `|` or in plain words passing the scan below,
    /// which looked for one in backticks only.
    #[test]
    fn the_scan_for_written_out_commands_sees_every_spelling() {
        let names = ["user", "repo"];
        for (line, want) in [
            ("run `fjo repo view o/r` now", &["repo view o/r"][..]),
            ("`fjo {verb}`", &["{verb}"]),
            ("pipe it in: printf '%s' \"$PASS\" | fjo user token \\", &["user token"]),
            (
                "\"use fjo repo sync, or fjo user list\"",
                &["repo sync, or fjo user list", "user list"],
            ),
            ("cmd: \"fjo repo view\".into(), // x", &["repo view"]),
            ("\"fjo keeps it\", \"fjo users are\", \"/usr/bin/fjo repo\", \"my-fjo user\"", &[]),
        ] {
            assert_eq!(commands_in(line, &names), want, "{line}");
        }
    }

    /// Bug this prevents: a message that says `run \`fjo secret list\`` after
    /// `fjo --host staging secret …`, which pasted acts on the default instance, or as the
    /// default account. A command a message tells the reader to run is a
    /// [`Command`](forgejo_core::error::render::Command), which adds what this one was given,
    /// whichever crate says it; written out in a string it cannot be, whether that string is a
    /// sentence with the command in backticks or the command alone.
    #[test]
    fn a_suggested_command_is_built_not_written_out() {
        let mut named: Vec<bool> = NAMED.iter().map(|_| false).collect();
        let mut offenders = Vec::new();
        let core = testing::shipping_source_of("forgejo-core");
        let root = crate::cli::command();
        let names: Vec<&str> = root
            .get_subcommands()
            .flat_map(|c| std::iter::once(c.get_name()).chain(c.get_all_aliases()))
            .collect();
        for line in testing::shipping_source().iter().chain(&core).filter(|line| !line.fixed) {
            for said in commands_in(&line.text, &names) {
                let known = NAMED.iter().position(|(file, words)| {
                    *file == line.file
                        && said.strip_prefix(words).is_some_and(|r| {
                            !r.starts_with(|c: char| c.is_alphanumeric() || c == '-')
                        })
                });
                let verbs = ["and ", "could ", "cannot ", "will ", "reads "];
                if verbs.iter().any(|verb| said.starts_with(verb)) {
                    continue;
                }
                if let Some(at) = known {
                    named[at] = true;
                } else if !SAME_EVERYWHERE.iter().any(|words| said.starts_with(words))
                    && !said.ends_with("--help")
                {
                    offenders.push(format!("{}:{}: `fjo {said}`", line.file, line.number));
                }
            }
        }
        assert!(
            offenders.is_empty(),
            "build these with support::Reach, so they reach the same instance as the same user:\n{}",
            offenders.join("\n")
        );
        let stale: Vec<_> = NAMED.iter().zip(named).filter(|(_, seen)| !seen).collect();
        assert!(stale.is_empty(), "no longer said; remove from NAMED: {stale:?}");
    }

    #[test]
    fn stdin_is_read_whole_as_text_or_bytes() {
        assert_eq!(read_stdin("--body-file -", &mut &b"a\nb\n"[..]).unwrap(), "a\nb\n");
        assert_eq!(read_stdin_bytes("", &mut &[0xff, 0x00][..]).unwrap(), vec![0xff, 0x00]);
    }

    /// The flag that asked for stdin is what the reader needs to find the mistake.
    #[test]
    fn a_failed_read_names_the_flag_and_is_a_usage_error() {
        let e = read_stdin("--input -", &mut &[0xff, 0xfe][..]).unwrap_err();
        assert_eq!(e.exit_code(), 2);
        let ErrorKind::Usage(m) = e.kind() else { panic!("{:?}", e.kind()) };
        assert!(m.starts_with("--input -: could not read stdin: "), "{m}");

        let e = read_stdin("", &mut &[0xff][..]).unwrap_err();
        let ErrorKind::Usage(m) = e.kind() else { panic!("{:?}", e.kind()) };
        assert!(m.starts_with("could not read stdin: "), "{m}");
    }
}

#[cfg(test)]
mod removal_tests {
    use forgejo_core::ErrorKind;

    use super::{Error, removal_words};

    /// Bug this prevents: `removed ada from acme` for somebody who was not in it, and "nothing to
    /// remove" after a lookup that failed, which does not say that.
    #[test]
    fn only_a_lookup_that_answered_says_there_was_nothing_to_remove() {
        let failed = |kind| removal_words(Err(Error::new(kind)), "ada is not in acme");
        assert_eq!(removal_words(Ok(()), "ada is not in acme"), None);
        let absent = failed(ErrorKind::ResourceNotFound {
            kind: forgejo_core::error::Resource::User,
            id: "ada".to_owned(),
            slug: None,
            org: None,
            server_message: None,
        });
        assert_eq!(absent.as_deref(), Some("ada is not in acme; nothing to remove"));
        for kind in [
            ErrorKind::ServerError { status: 500, server_message: String::new() },
            ErrorKind::Forbidden { server_message: String::new() },
            ErrorKind::RouteNotFound {
                method: "GET".to_owned(),
                path: "/x".to_owned(),
                instance: None,
            },
        ] {
            let said = failed(kind).unwrap();
            assert!(said.contains("could not read") && !said.contains("nothing to"), "{said}");
        }
    }
}
