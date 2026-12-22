//! Which server receives the token in the environment, end to end through the real binary.
//!
//! `FJO_TOKEN`/`FORGEJO_TOKEN` say nothing about the instance they are for, so every way a host
//! can be chosen is crossed here with every place a token can be read from, inside a Forgejo
//! Actions job and outside one, with the instances at the root of an address, under a path prefix
//! and sharing one address, and the servers themselves say what they were sent.

use std::io::{Read, Write};
use std::sync::mpsc::{Receiver, channel};
use std::sync::{Arc, Mutex};

use assert_cmd::Command;

mod common;
use common::kept_in;

/// The environment's token, which no server but the expected one may see.
const TOKEN: &str = "env-token";

/// A loopback server that answers every request, under any path prefix, as Forgejo's `GET /user`
/// would, and keeps the path and the `Authorization` header of each.
struct Server {
    /// `127.0.0.1:PORT`.
    authority: String,
    seen: Mutex<Receiver<(String, String)>>,
}

impl Server {
    fn start() -> Arc<Self> {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("bind loopback");
        let authority = listener.local_addr().expect("an address").to_string();
        let (log, seen) = channel();
        std::thread::spawn(move || {
            for mut stream in listener.incoming().flatten() {
                let mut head = Vec::new();
                let mut buf = [0u8; 1024];
                while !head.windows(4).any(|w| w == b"\r\n\r\n") {
                    match stream.read(&mut buf) {
                        Ok(n) if n > 0 => head.extend_from_slice(&buf[..n]),
                        _ => break,
                    }
                }
                let head = String::from_utf8_lossy(&head).into_owned();
                let path = head.split_whitespace().nth(1).unwrap_or_default().to_owned();
                let auth = head
                    .lines()
                    .filter_map(|l| l.split_once(':'))
                    .find(|(name, _)| name.eq_ignore_ascii_case("authorization"))
                    .map_or(String::new(), |(_, v)| v.trim().to_owned());
                // Before the answer, so it is here by the time the command that asked has exited.
                let _ = log.send((path.clone(), auth));
                let body = if path.ends_with("/access_token") {
                    r#"{"access_token":"minted","refresh_token":"minted","expires_in":3600}"#
                } else {
                    r#"{"id":1,"login":"me"}"#
                };
                // `…/to/f1/x` sends whoever asks on to `/f1/x`.
                let (status, location) = match path.split_once("/to/") {
                    // A sign-in with the long-lived cookie mints a session.
                    _ if path.ends_with("/user/login")
                        && head.contains("persistent=env-session") =>
                    {
                        (
                            "303 See Other",
                            "location: /\r\nset-cookie: session=minted\r\n".to_owned(),
                        )
                    }
                    Some((_, to)) => ("302 Found", format!("location: /{to}\r\n")),
                    None => ("200 OK", String::new()),
                };
                let _ = write!(
                    stream,
                    "HTTP/1.1 {status}\r\n{location}content-type: application/json\r\ncontent-length: {}\r\n\
                     connection: close\r\n\r\n{body}",
                    body.len()
                );
            }
        });
        Arc::new(Self { authority, seen: Mutex::new(seen) })
    }
}

/// One Forgejo: the root of a server, or a path prefix (`/f1`) on it.
struct Instance {
    server: Arc<Server>,
    prefix: &'static str,
}

impl Instance {
    /// As `hosts.toml` names it: `127.0.0.1:PORT/f1`.
    fn name(&self) -> String {
        format!("{}{}", self.server.authority, self.prefix)
    }

    fn url(&self) -> String {
        format!("http://{}", self.name())
    }
}

/// Where the three instances are.
#[derive(Debug, Clone, Copy)]
enum Layout {
    /// Each at the root of its own address.
    OwnAddress,
    /// Each under a path prefix on its own address.
    Prefixed,
    /// All on one address: `hosts.toml`'s active one at the root, the job's under `/f1` and the
    /// other under `/f2`.
    OneAddress,
}

/// Whose the token in the environment is, which is what says where it may go.
#[derive(Debug, Clone, Copy)]
enum Whose {
    /// The workflow, or a shell, set `FORGEJO_TOKEN`.
    Users,
    /// The one the runner made: `GITHUB_TOKEN` is the same.
    TheJobs,
    /// `FJO_TOKEN`, beside the one the runner made.
    FjoToken,
}

/// The three instances: the one the job runs on, `hosts.toml`'s active one, and another.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum On {
    Job,
    Active,
    Other,
}

/// How this invocation comes to be about a host.
#[derive(Debug, Clone, Copy)]
enum Way {
    Fallback,
    ActiveHost,
    Remote,
    ForgejoHost,
    FjoHost,
    HostFlag,
    RepoFlag,
}

/// Who has the token after each command: every instance that was sent it, or, for `git`, every
/// one the credential helper answers it for. `auth_token` is whether `fjo auth token` prints it.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Outcome {
    api: Vec<On>,
    status: Vec<On>,
    auth_token: bool,
    git: Vec<On>,
}

/// How a host was chosen, whether inside a job, and what must come of it.
fn ways() -> Vec<(Way, bool, Outcome)> {
    use On::{Active, Job, Other};
    let to = |api: On, status: On, git: &[On]| Outcome {
        api: vec![api],
        status: vec![status],
        auth_token: true,
        git: git.to_vec(),
    };
    // The auth commands are about an instance: a repository on another one is refused.
    let refused = |git: &[On]| Outcome {
        api: vec![Other],
        status: Vec::new(),
        auth_token: false,
        git: git.to_vec(),
    };
    vec![
        (Way::Fallback, false, to(Other, Other, &[Other])),
        (Way::Fallback, true, to(Job, Job, &[Job])),
        (Way::ActiveHost, false, to(Active, Active, &[])),
        (Way::ActiveHost, true, to(Job, Job, &[Job])),
        // The auth commands read no checkout. In a job a checkout of another instance is refused.
        (Way::Remote, false, to(Other, Active, &[])),
        (Way::Remote, true, Outcome { api: Vec::new(), ..to(Job, Job, &[Job]) }),
        (Way::ForgejoHost, false, to(Other, Other, &[Other])),
        (Way::ForgejoHost, true, to(Other, Other, &[Other])),
        (Way::FjoHost, false, to(Other, Other, &[Other])),
        (Way::FjoHost, true, to(Other, Other, &[Other])),
        // git passes neither --host nor -R on, so its helper goes by the environment alone.
        (Way::HostFlag, false, to(Other, Other, &[])),
        (Way::HostFlag, true, to(Other, Other, &[Job])),
        (Way::RepoFlag, false, refused(&[])),
        (Way::RepoFlag, true, refused(&[Job])),
    ]
}

/// [`ways`] for the token the runner made for the job. Naming another instance does not make it
/// that instance's: nothing is sent there, and git still gets it for the job's own.
fn ways_for_the_jobs_own() -> Vec<(Way, bool, Outcome)> {
    ways()
        .into_iter()
        .map(|(way, job, expected)| {
            let withheld = |status: &[On]| Outcome {
                api: vec![],
                status: status.to_vec(),
                auth_token: false,
                git: vec![On::Job],
            };
            let expected = match way {
                _ if !job => expected,
                Way::Fallback | Way::ActiveHost | Way::Remote => expected,
                // `auth status` with no `--host` goes through every host, the job's included.
                Way::ForgejoHost | Way::FjoHost => withheld(&[On::Job]),
                Way::HostFlag | Way::RepoFlag => withheld(&[]),
            };
            (way, job, expected)
        })
        .collect()
}

struct World {
    job: Instance,
    active: Instance,
    other: Instance,
    /// `hosts.toml` with nothing in it.
    empty: tempfile::TempDir,
    /// Two hosts, no login recorded on either.
    hosts: tempfile::TempDir,
    /// The same two, each with a login whose stored token cannot be found.
    unreadable: tempfile::TempDir,
    /// Not a work tree.
    nowhere: tempfile::TempDir,
    /// A checkout of a repository on the other instance.
    checkout: tempfile::TempDir,
}

fn tmp() -> tempfile::TempDir {
    tempfile::tempdir().expect("a temporary directory")
}

impl World {
    fn new(layout: Layout) -> Self {
        let own = |prefix| Instance { server: Server::start(), prefix };
        let (job, active, other) = match layout {
            Layout::OwnAddress => (own(""), own(""), own("")),
            Layout::Prefixed => (own("/f1"), own("/f1"), own("/f1")),
            Layout::OneAddress => {
                let server = Server::start();
                let on = |prefix| Instance { server: Arc::clone(&server), prefix };
                (on("/f1"), on(""), on("/f2"))
            }
        };
        let configured = |login: &str| {
            let dir = tmp();
            let host = |i: &Instance| {
                format!("[[hosts]]\nname = \"{}\"\nurl = \"{}\"\n{login}\n", i.name(), i.url())
            };
            let text =
                format!("active = \"{}\"\n\n{}{}", active.name(), host(&active), host(&other));
            std::fs::write(dir.path().join("hosts.toml"), text).expect("write hosts.toml");
            dir
        };
        let hosts = configured("");
        // The file store, so the developer's own keyring is never asked.
        let unreadable = configured(
            "active_login = \"me\"\ncredential_store = \"file\"\n\n[[hosts.logins]]\nuser = \"me\"\n",
        );
        let checkout = tmp();
        let remote = format!("{}/o/r.git", other.url());
        for args in [&["init", "-q"][..], &["remote", "add", "origin", &remote]] {
            let done = fjo_testenv::git()
                .current_dir(checkout.path())
                .args(args)
                .status()
                .expect("git runs");
            assert!(done.success());
        }
        let (empty, nowhere) = (tmp(), tmp());
        Self { job, active, other, empty, hosts, unreadable, nowhere, checkout }
    }

    fn command(
        &self,
        config: &tempfile::TempDir,
        way: Way,
        job: bool,
        store: Option<&str>,
        whose: Whose,
    ) -> Command {
        let mut c = Command::from_std(fjo_testenv::command(env!("CARGO_BIN_EXE_fjo")));
        for (var, _) in std::env::vars_os() {
            let name = var.to_string_lossy();
            if ["FJO_", "FJ_", "FORGEJO_", "GITHUB_", "GIT_"].iter().any(|p| name.starts_with(p)) {
                c.env_remove(&var);
            }
        }
        c.env("FJO_CONFIG_DIR", config.path()).envs(kept_in(config.path()));
        match whose {
            Whose::Users => c.env("FORGEJO_TOKEN", TOKEN).env("GITHUB_TOKEN", "the-runners"),
            Whose::TheJobs => c.env("FORGEJO_TOKEN", TOKEN).env("GITHUB_TOKEN", TOKEN),
            Whose::FjoToken => c
                .env("FJO_TOKEN", TOKEN)
                .env("FORGEJO_TOKEN", "the-runners")
                .env("GITHUB_TOKEN", "the-runners"),
        };
        if let Some(store) = store {
            c.env("FJO_CREDENTIAL_STORE", store);
        }
        if job {
            c.env("FORGEJO_ACTIONS", "true").env("FORGEJO_SERVER_URL", self.job.url());
        }
        c.current_dir(match way {
            Way::Remote => self.checkout.path(),
            _ => self.nowhere.path(),
        });
        let other = self.other.url();
        match way {
            Way::Fallback => c.env("FJ_FALLBACK_HOST", other),
            Way::ForgejoHost => c.env("FORGEJO_HOST", other),
            Way::FjoHost => c.env("FJO_HOST", other),
            Way::HostFlag => c.args(["--host", &other]),
            Way::RepoFlag => c.args(["-R", &format!("{other}/o/r")]),
            Way::ActiveHost | Way::Remote => &mut c,
        };
        c
    }

    fn instances(&self) -> [(On, &Instance); 3] {
        [(On::Job, &self.job), (On::Active, &self.active), (On::Other, &self.other)]
    }

    /// The instances that were sent the token since the last call.
    fn receivers(&self) -> Vec<On> {
        let mut out = Vec::new();
        for (_, asked) in self.instances() {
            let seen = asked.server.seen.lock().expect("the log");
            for (path, auth) in seen.try_iter() {
                if !auth.contains(TOKEN) {
                    continue;
                }
                let on = self
                    .instances()
                    .into_iter()
                    .filter(|(_, i)| Arc::ptr_eq(&i.server, &asked.server))
                    .filter(|(_, i)| path.starts_with(&format!("{}/", i.prefix)))
                    .max_by_key(|(_, i)| i.prefix.len());
                let (on, _) = on.unwrap_or_else(|| panic!("{path} is on no instance"));
                if !out.contains(&on) {
                    out.push(on);
                }
            }
        }
        out
    }

    fn observe(
        &self,
        config: &tempfile::TempDir,
        way: Way,
        job: bool,
        store: Option<&str>,
        whose: Whose,
    ) -> Outcome {
        let run = |args: &[&str], input: String| {
            self.command(config, way, job, store, whose)
                .args(args)
                .write_stdin(input)
                .output()
                .expect("runs")
        };
        run(&["api", "user"], String::new());
        let api = self.receivers();
        run(&["auth", "status", "--json", "host"], String::new());
        let status = self.receivers();
        let printed = run(&["auth", "token"], String::new());
        let auth_token = String::from_utf8_lossy(&printed.stdout).contains(TOKEN);
        let git = self
            .instances()
            .into_iter()
            .filter_map(|(on, Instance { server, prefix })| {
                // The path is what tells instances on one address apart; `setup-git` has git send it.
                let request = format!(
                    "protocol=http\nhost={}\npath={}/o/r.git\n\n",
                    server.authority,
                    prefix.trim_start_matches('/')
                );
                let out = run(&["auth", "git-credential", "get"], request);
                assert!(out.status.success(), "a helper never fails");
                String::from_utf8_lossy(&out.stdout).contains(TOKEN).then_some(on)
            })
            .collect();
        Outcome { api, status, auth_token, git }
    }
}

/// What `hosts.toml` holds for the two saved instances.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Saved {
    NoLogin,
    /// A login whose token cannot be read.
    UnreadableLogin,
}

/// Every [`ways`] of choosing a host, once per credential store in the row, as one test per row:
/// each case starts six `fjo` processes, and separate tests run side by side. [`ROWS`] is the
/// same table for [`the_rows_cover_every_combination_once`].
macro_rules! every_way {
    ($($(#[$doc:meta])* $test:ident: $layout:ident, $whose:ident, $saved:ident, $stores:expr;)*) => {
        const ROWS: &[(Layout, Whose, Saved, &[Option<&str>])] =
            &[$((Layout::$layout, Whose::$whose, Saved::$saved, &$stores)),*];
        $(
            $(#[$doc])*
            #[test]
            fn $test() {
                every_way_is_right(Layout::$layout, Whose::$whose, Saved::$saved, &$stores);
            }
        )*
    };
}

// `own_address` prevents: "is there an environment token" and "whose is it" being two questions
// with two answers. With `FJO_CREDENTIAL_STORE=file` a job's token went to the fallback host, to
// the active host, to the checkout's host, and to all three through git; and `auth status` sent
// the token of the host `FORGEJO_HOST` names to every other one.
//
// `prefixed` prevents: the path prefix dropped from `-R` or a server URL, so the token went to
// whatever is at the root of the address.
//
// `one_address` prevents: of several instances on one address, one getting the token of another.
//
// `file` and `keyring` read that store alone for an account that has a login recorded, so a saved
// login is tried with the default store and with `env` only.
every_way! {
    own_address_users_token: OwnAddress, Users, NoLogin, [None, Some("file")];
    own_address_users_token_other_stores: OwnAddress, Users, NoLogin, [Some("keyring"), Some("env")];
    own_address_users_token_beside_a_login: OwnAddress, Users, UnreadableLogin, [None, Some("env")];
    own_address_jobs_token: OwnAddress, TheJobs, NoLogin, [None, Some("file")];
    own_address_jobs_token_other_stores: OwnAddress, TheJobs, NoLogin, [Some("keyring"), Some("env")];
    own_address_jobs_token_beside_a_login: OwnAddress, TheJobs, UnreadableLogin, [None, Some("env")];
    own_address_fjo_token: OwnAddress, FjoToken, NoLogin, [None, Some("file")];
    own_address_fjo_token_other_stores: OwnAddress, FjoToken, NoLogin, [Some("keyring"), Some("env")];
    own_address_fjo_token_beside_a_login: OwnAddress, FjoToken, UnreadableLogin, [None, Some("env")];

    prefixed_users_token: Prefixed, Users, NoLogin, [None, Some("file")];
    prefixed_users_token_beside_a_login: Prefixed, Users, UnreadableLogin, [None, Some("env")];
    prefixed_jobs_token: Prefixed, TheJobs, NoLogin, [None, Some("file")];
    prefixed_jobs_token_beside_a_login: Prefixed, TheJobs, UnreadableLogin, [None, Some("env")];
    prefixed_fjo_token: Prefixed, FjoToken, NoLogin, [None, Some("file")];
    prefixed_fjo_token_beside_a_login: Prefixed, FjoToken, UnreadableLogin, [None, Some("env")];

    one_address_users_token: OneAddress, Users, NoLogin, [None, Some("file")];
    one_address_users_token_beside_a_login: OneAddress, Users, UnreadableLogin, [None, Some("env")];
    one_address_jobs_token: OneAddress, TheJobs, NoLogin, [None, Some("file")];
    one_address_jobs_token_beside_a_login: OneAddress, TheJobs, UnreadableLogin, [None, Some("env")];
    one_address_fjo_token: OneAddress, FjoToken, NoLogin, [None, Some("file")];
    one_address_fjo_token_beside_a_login: OneAddress, FjoToken, UnreadableLogin, [None, Some("env")];
}

/// Bug this prevents: a combination left out, or run twice, by the split into rows.
#[test]
fn the_rows_cover_every_combination_once() {
    let own: &[Option<&str>] = &[None, Some("file"), Some("keyring"), Some("env")];
    let mut wanted = Vec::new();
    for (layout, no_login) in
        [(Layout::OwnAddress, own), (Layout::Prefixed, &own[..2]), (Layout::OneAddress, &own[..2])]
    {
        for whose in [Whose::Users, Whose::TheJobs, Whose::FjoToken] {
            for (saved, stores) in
                [(Saved::NoLogin, no_login), (Saved::UnreadableLogin, &[None, Some("env")][..])]
            {
                wanted
                    .extend(stores.iter().map(|s| format!("{layout:?} {whose:?} {saved:?} {s:?}")));
            }
        }
    }
    let mut rows: Vec<String> = ROWS
        .iter()
        .flat_map(|(layout, whose, saved, stores)| {
            stores.iter().map(move |s| format!("{layout:?} {whose:?} {saved:?} {s:?}"))
        })
        .collect();
    wanted.sort_unstable();
    rows.sort_unstable();
    assert_eq!(rows, wanted);
    assert_eq!((ways().len(), ways_for_the_jobs_own().len()), (14, 14));
    assert_eq!(rows.len() * ways().len(), 588, "cases in all");
}

fn every_way_is_right(layout: Layout, whose: Whose, saved: Saved, stores: &[Option<&str>]) {
    let world = World::new(layout);
    let saved_config = match saved {
        Saved::NoLogin => &world.hosts,
        Saved::UnreadableLogin => &world.unreadable,
    };
    let ways = match whose {
        Whose::Users | Whose::FjoToken => ways(),
        Whose::TheJobs => ways_for_the_jobs_own(),
    };
    let mut wrong = Vec::new();
    for (way, job, expected) in ways {
        // A last resort is one only while nothing is configured.
        let config = if matches!(way, Way::Fallback) { &world.empty } else { saved_config };
        for &store in stores {
            let got = world.observe(config, way, job, store, whose);
            if got != expected {
                wrong.push(format!(
                    "{way:?}, in a job: {job}, store {store:?}:\n  expected {expected:?}\n       \
                     got {got:?}"
                ));
            }
        }
    }
    assert!(
        wrong.is_empty(),
        "{layout:?}, {whose:?}, {saved:?}, {} wrong:\n{}",
        wrong.len(),
        wrong.join("\n")
    );
}

/// Bug this prevents: every path of an address taken for the instance at its root, so a redirect
/// to another instance fjo knows there took the token along.
#[test]
fn a_redirect_to_another_instance_on_the_address_goes_without_the_token() {
    let world = World::new(Layout::OneAddress);
    for (way, from) in [(Way::ActiveHost, On::Active), (Way::HostFlag, On::Other)] {
        for to in ["to/f1/api/v1/user", "to/f2/api/v1/user", "to/api/v1/user"] {
            // The job's instance is one fjo knows only because this is a job.
            let job = to.contains("f1");
            let mut c = world.command(&world.hosts, way, job, None, Whose::Users);
            if job && from == On::Active {
                c.args(["--host", &world.active.url()]);
            }
            c.args(["api", to]).assert().success();
            assert_eq!(world.receivers(), [from], "{way:?} {to}");
        }
    }
}

/// The refusal says what to do, whether fjo knows the host or not, and a login stored for it is
/// used as always.
#[test]
fn a_job_with_only_its_own_token_is_told_to_pass_another_for_another_instance() {
    let world = World::new(Layout::OwnAddress);
    let name = world.other.name();
    for config in [&world.hosts, &world.empty] {
        for args in [&["api", "user"][..], &["auth", "token"]] {
            for way in [Way::HostFlag, Way::FjoHost, Way::ForgejoHost] {
                let out = world
                    .command(config, way, true, None, Whose::TheJobs)
                    .args(args)
                    .output()
                    .expect("runs");
                let said = String::from_utf8_lossy(&out.stderr).into_owned();
                assert_eq!(out.status.code(), Some(4), "{way:?} {args:?}: {said}");
                assert!(said.contains("FJO_TOKEN") && said.contains(&name), "{said}");
                assert!(said.contains(&world.job.url()), "{said}");
            }
        }
    }
    // One that needs no token goes on without.
    let mut anonymous = world.command(&world.empty, Way::HostFlag, true, None, Whose::TheJobs);
    let out = anonymous.args(["nodeinfo", "--json", "version"]).output().expect("runs");
    assert_ne!(out.status.code(), Some(4), "{}", String::from_utf8_lossy(&out.stderr));
    assert_eq!(world.receivers(), []);

    let stored = tmp();
    let text = format!(
        "[[hosts]]\nname = \"{name}\"\nurl = \"http://{name}\"\nactive_login = \"me\"\n\
         [[hosts.logins]]\nuser = \"me\"\ntoken = \"stored\"\n"
    );
    std::fs::write(stored.path().join("hosts.toml"), text).expect("write hosts.toml");
    world
        .command(&stored, Way::HostFlag, true, Some("file"), Whose::TheJobs)
        .args(["auth", "token"])
        .assert()
        .success()
        .stdout("stored");
    // The job's own instance, named, is no other.
    let mut own = world.command(&world.hosts, Way::ActiveHost, true, None, Whose::TheJobs);
    own.args(["auth", "token", "--host", &world.job.url()]).assert().success().stdout(TOKEN);
}

/// Bug this prevents: `FJO_WEB_SESSION` ignored where it is meant for, in a job whose `hosts.toml`
/// is empty, and written to that file, with the session it was renewed to, where it is not.
#[test]
fn a_web_session_works_without_a_login_and_is_written_nowhere() {
    let world = World::new(Layout::OwnAddress);
    let with_login = tmp();
    let name = world.job.name();
    let text = format!(
        "[[hosts]]\nname = \"{name}\"\nurl = \"http://{name}\"\nactive_login = \"me\"\n\
         [[hosts.logins]]\nuser = \"me\"\n"
    );
    std::fs::write(with_login.path().join("hosts.toml"), text).expect("write hosts.toml");
    for config in [&world.empty, &with_login] {
        // Never the developer's keyring; and where a session would be written, if one were.
        std::fs::write(config.path().join("config.toml"), "credential_store = \"file\"\n")
            .expect("write config.toml");
        for (way, whose) in [
            (Way::ActiveHost, Some(Whose::TheJobs)),
            (Way::ActiveHost, None),
            (Way::HostFlag, Some(Whose::TheJobs)),
            (Way::HostFlag, None),
        ] {
            let mut c = world.command(config, way, true, None, whose.unwrap_or(Whose::Users));
            if whose.is_none() {
                c.env_remove("FORGEJO_TOKEN").env_remove("GITHUB_TOKEN");
            }
            let out =
                c.env("FJO_WEB_SESSION", SESSION).args(["web", "/o/r"]).output().expect("runs");
            let said = String::from_utf8_lossy(&out.stderr).into_owned();
            assert!(out.status.success(), "{way:?} {whose:?}: {said}");
            assert_eq!(world.receivers(), [], "a web route is sent no token");
            for file in std::fs::read_dir(config.path()).expect("a directory") {
                let file = file.expect("an entry").path();
                let text = std::fs::read_to_string(&file).expect("text");
                for secret in ["env-session", "minted"] {
                    assert!(!text.contains(secret), "{way:?} {}: {text}", file.display());
                }
            }
        }
    }
}

/// Bug this prevents: an OAuth session in `FJO_TOKEN` renewed, and what it was renewed to written
/// to `hosts.toml`, by a command and by git's helper alike.
#[test]
fn an_oauth_session_from_the_environment_is_not_renewed_into_a_store() {
    let world = World::new(Layout::OwnAddress);
    let url = world.active.url();
    let session = serde_json::json!({
        "v": 1, "kind": "oauth2", "access_token": "a", "refresh_token": "r",
        "expires_at": "2020-01-01T00:00:00Z", "client_id": "c",
        "token_endpoint": format!("{url}/login/oauth/access_token"),
    });
    let config = world.unreadable.path();
    std::fs::write(config.join("config.toml"), "credential_store = \"file\"\n").expect("written");
    for (args, input) in [
        (&["api", "user"][..], String::new()),
        (
            &["auth", "git-credential", "get"],
            format!("protocol=http\nhost={}\npath=o/r\n\n", world.active.name()),
        ),
    ] {
        world
            .command(&world.unreadable, Way::ActiveHost, false, Some("env"), Whose::Users)
            .env("FJO_TOKEN", session.to_string())
            .env("FJO_HOST", &url)
            .args(args)
            .write_stdin(input)
            .assert()
            .success();
        let seen: Vec<_> = world.active.server.seen.lock().expect("the log").try_iter().collect();
        assert!(seen.iter().all(|(path, _)| !path.contains("access_token")), "{args:?}: {seen:?}");
        let text = std::fs::read_to_string(config.join("hosts.toml")).expect("hosts.toml");
        assert!(!text.contains("minted"), "{args:?}: {text}");
    }
}

const SESSION: &str = r#"{"v":1,"kind":"web-session","user":"me","remember":"env-session","remember_expires_at":"2099-01-01T00:00:00Z"}"#;

/// Bug this prevents: a job's `FJO_WEB_SESSION` used on the active host of a self-hosted runner,
/// or on the host of a checkout, when nobody named it.
#[test]
fn a_web_session_in_a_job_is_for_the_jobs_instance_unless_another_is_named() {
    let world = World::new(Layout::OwnAddress);
    let given = |way: Way, job: bool, whose: Option<Whose>| {
        let mut c =
            world.command(&world.unreadable, way, job, Some("env"), whose.unwrap_or(Whose::Users));
        if whose.is_none() {
            c.env_remove("FORGEJO_TOKEN").env_remove("GITHUB_TOKEN");
        }
        let out = c
            .env("FJO_WEB_SESSION", SESSION)
            .args(["auth", "export", "--web"])
            .output()
            .expect("runs");
        String::from_utf8_lossy(&out.stdout).contains("env-session")
    };
    assert!(given(Way::ActiveHost, false, None), "outside a job it is for the active host");
    assert!(!given(Way::ActiveHost, true, None), "in one, nobody named the active host");
    assert!(given(Way::HostFlag, true, None), "named");
    assert!(given(Way::FjoHost, true, None), "named");
    // The person's session goes where the job's own token does not.
    assert!(given(Way::HostFlag, true, Some(Whose::TheJobs)));
}

/// Bug this prevents: `fjo auth token -R other/o/r` printing the token of the host it did resolve,
/// for a script that then sends it to the one it named.
#[test]
fn an_auth_command_refuses_a_repository_on_another_instance() {
    let world = World::new(Layout::OwnAddress);
    let named = format!("{}/o/r", world.other.url());
    let commands: &[&[&str]] = &[
        &["auth", "token"],
        &["auth", "status"],
        &["auth", "setup-git", "--dry-run"],
        &["auth", "logout", "--yes"],
        &["auth", "export", "--web"],
    ];
    let refused = |mut c: Command| {
        let out = c.output().expect("runs");
        let said = String::from_utf8_lossy(&out.stderr).into_owned();
        assert_eq!(out.status.code(), Some(2), "{said}");
        assert!(out.stdout.is_empty(), "{}", String::from_utf8_lossy(&out.stdout));
        assert!(said.contains(&world.other.name()) && said.contains("--host"), "{said}");
    };
    for args in commands {
        let command =
            || world.command(&world.unreadable, Way::ActiveHost, false, Some("env"), Whose::Users);
        let mut flag = command();
        flag.args(*args).args(["-R", &named]);
        refused(flag);
        let mut variable = command();
        variable.args(*args).env("FJO_REPO", &named);
        refused(variable);
    }
    // The same instance is no contradiction, and neither is a repository that names none.
    for repo in [format!("{}/o/r", world.active.url()), "o/r".to_owned()] {
        let mut c =
            world.command(&world.unreadable, Way::ActiveHost, false, Some("env"), Whose::Users);
        c.args(["auth", "token", "-R", &repo]).assert().success().stdout(TOKEN);
    }
}

/// A link somebody sent must not be able to collect a token: only `--host` and its variables take
/// a host `hosts.toml` does not know, and the refusal says so.
#[test]
fn a_pasted_repository_on_an_unknown_host_is_refused_even_with_a_token() {
    let world = World::new(Layout::OwnAddress);
    let pasted = format!("{}/o/r", world.other.url());
    let out = world
        .command(&world.empty, Way::ActiveHost, false, None, Whose::Users)
        .args(["api", "user", "-R", &pasted])
        .output()
        .expect("runs");
    let said = String::from_utf8_lossy(&out.stderr).into_owned();
    assert_eq!(out.status.code(), Some(4), "{said}");
    assert!(said.contains(&format!("--host {}", world.other.name())), "{said}");
    assert!(said.contains("FJO_TOKEN"), "{said}");
    assert_eq!(world.receivers(), []);
}

/// Bug this prevents: with `FJO_HOST` naming one instance and the repository another, the
/// command reading, or deleting from, the repository of that name on the first.
#[test]
fn a_repository_on_another_instance_than_the_named_one_is_refused_before_any_request() {
    let world = World::new(Layout::OwnAddress);
    let named = format!("{}/o/r", world.other.url());
    let commands: &[&[&str]] = &[
        &["run", "delete", "#7", "--yes"],
        &["issue", "view", "1"],
        &["api", "repos/{owner}/{repo}"],
        &["raw", "repo", "get"],
    ];
    let tell_git = |key: &str, value: &str| {
        let done = fjo_testenv::git()
            .current_dir(world.checkout.path())
            .args(["config", key, value])
            .status()
            .expect("git runs");
        assert!(done.success());
    };
    let command = |args: &[&str]| {
        let mut c =
            world.command(&world.unreadable, Way::ActiveHost, false, Some("env"), Whose::Users);
        c.args(args).env("FJO_HOST", world.active.url());
        c
    };
    let refused = |mut c: Command, by: &str| {
        let out = c.output().expect("runs");
        let said = String::from_utf8_lossy(&out.stderr).into_owned();
        assert_eq!(out.status.code(), Some(2), "{c:?}: {said}");
        assert!(said.contains(by) && said.contains(&world.other.name()), "{c:?}: {said}");
        assert_eq!(world.receivers(), [], "{c:?}");
    };
    for args in commands {
        for var in ["FJO_REPO", "FORGEJO_REPO"] {
            let mut c = command(args);
            c.env(var, &named);
            refused(c, var);
        }
        let mut flag = command(args);
        flag.args(["-R", &named]);
        refused(flag, "-R");
        // As `fjo repo set-default` writes it.
        tell_git("remote.origin.fjo-resolved", &named);
        let mut c = command(args);
        c.current_dir(world.checkout.path());
        refused(c, "fjo-resolved");
    }
    // A checkout alone, whose repository is on the other instance too.
    tell_git("remote.origin.url", &format!("{named}.git"));
    for pin in ["base", "p/q"] {
        tell_git("remote.origin.fjo-resolved", pin);
        for args in commands {
            let mut c = command(args);
            c.current_dir(world.checkout.path());
            refused(c, "origin");
        }
    }
    // One that needs no repository does not mind where it is run.
    let mut c = command(&["raw", "repo", "get", "o", "r"]);
    c.current_dir(world.checkout.path()).assert().success();
    assert_eq!(world.receivers(), [On::Active]);
    // Given in full, the operation does not ask which repository this is about.
    // Nor does a preview of it, which refuses what the real run refuses and nothing else.
    for from in ["FJO_REPO", "-R"] {
        for (words, accepted) in [(&["o", "r"][..], true), (&[], false)] {
            for dry_run in [false, true] {
                let mut c = command(&["raw", "repo", "get"]);
                c.args(words).args(dry_run.then_some("--dry-run"));
                match from {
                    "-R" => c.args(["-R", &named]),
                    var => c.env(var, &named),
                };
                let out = c.output().expect("runs");
                let said = String::from_utf8_lossy(&out.stderr).into_owned();
                assert_eq!(out.status.success(), accepted, "{c:?}: {said}");
                let asked = if accepted && !dry_run { vec![On::Active] } else { vec![] };
                assert_eq!(world.receivers(), asked, "{c:?}");
            }
        }
    }
    let mut c = command(&["raw", "repo", "get", "o", "r"]);
    c.env("FJO_REPO", &named).assert().success();
    assert_eq!(world.receivers(), [On::Active]);
}

/// Bug this prevents: `repo set-default p/q --host B` in a checkout of A writing a bare `p/q`, which
/// every later command there reads as A's repository of that name.
#[test]
fn a_default_is_saved_only_for_the_instance_it_is_on() {
    let world = World::new(Layout::OwnAddress);
    let git = |args: &[&str]| {
        let out = fjo_testenv::git()
            .current_dir(world.checkout.path())
            .args(args)
            .output()
            .expect("git runs");
        String::from_utf8_lossy(&out.stdout).trim().to_owned()
    };
    let other = world.other.url();
    let set_default = |on: &Instance| {
        let mut c = world.command(&world.hosts, Way::Remote, false, Some("env"), Whose::Users);
        c.args(["repo", "set-default", "p/q", "--host", &on.url()]);
        let out = c.output().expect("runs");
        let said = String::from_utf8_lossy(&out.stderr).into_owned();
        assert_eq!(world.receivers(), [], "nothing has to be asked");
        let saved = git(&["config", "remote.origin.fjo-resolved"]);
        if !saved.is_empty() {
            let mut c = world.command(&world.hosts, Way::Remote, false, Some("env"), Whose::Users);
            c.args(["raw", "repo", "get"]).assert().success();
            let asked = if on.name() == world.other.name() { On::Other } else { On::Active };
            assert_eq!(world.receivers(), [asked], "{saved} is read back where it was saved for");
        }
        let _ = git(&["config", "--unset", "remote.origin.fjo-resolved"]);
        (out.status.code(), saved, said)
    };
    let qualified = |on: &Instance| format!("{}/p/q", on.name());
    for (remote, on_active, on_other) in [
        // On one of the two: a name for it, and none for the other one.
        (format!("{other}/o/r.git"), None, Some("p/q".to_owned())),
        // On neither: for a host fjo does not know there is no telling the repository.
        ("https://unknown.example/o/r.git".to_owned(), None, None),
        // An SSH alias does not say, so what is saved does.
        (
            "git@work-forge:o/r.git".to_owned(),
            Some(qualified(&world.active)),
            Some(qualified(&world.other)),
        ),
    ] {
        git(&["config", "remote.origin.url", &remote]);
        for (on, expected) in [(&world.active, &on_active), (&world.other, &on_other)] {
            let (code, saved, said) = set_default(on);
            assert_eq!(code, Some(if expected.is_some() { 0 } else { 2 }), "{remote}: {said}");
            assert_eq!(&saved, expected.as_deref().unwrap_or(""), "{remote}: {said}");
            if expected.is_none() {
                assert!(said.contains("origin is on") && said.contains(&on.name()), "{said}");
            }
        }
    }

    // With a better remote on the active instance, the name alone would be read there.
    git(&["config", "remote.origin.url", &format!("{}/o/r.git", world.active.url())]);
    git(&["remote", "add", "backup", &format!("{other}/o/r.git")]);
    let run = |words: &[&str]| {
        let mut c = world.command(&world.hosts, Way::Remote, false, Some("env"), Whose::Users);
        let out = c.args(words).output().expect("runs");
        assert!(out.status.success(), "{words:?}: {out:?}");
        String::from_utf8_lossy(&out.stderr).into_owned()
    };
    let warned = "no remote of this checkout is";
    assert!(run(&["repo", "set-default", "p/q", "--host", &other]).contains(warned));
    assert_eq!(git(&["config", "remote.backup.fjo-resolved"]), qualified(&world.other));
    run(&["raw", "repo", "get"]);
    assert_eq!(world.receivers(), [On::Other]);
    assert!(!run(&["repo", "set-default", "o/r", "--host", &other]).contains(warned));
    assert_eq!(git(&["config", "remote.backup.fjo-resolved"]), "base");

    // An SSH URL is on both, as they share a hostname: what is saved must say which.
    git(&["remote", "remove", "backup"]);
    git(&["config", "remote.origin.url", "git@127.0.0.1:o/r.git"]);
    for (on, asked) in [(&world.active, On::Active), (&world.other, On::Other)] {
        run(&["repo", "set-default", "o/r", "--host", &on.url()]);
        run(&["raw", "repo", "get"]);
        assert_eq!(world.receivers(), [asked]);
        git(&["config", "--unset", "remote.origin.fjo-resolved"]);
    }
}

/// Bug this prevents: a workflow that sets `FORGEJO_HOST` to the instance's public address
/// refused in the job's own checkout, which the runner made over another. The token made for the
/// job goes to the address the job runs on all the same.
#[test]
fn a_jobs_checkout_is_its_repository_under_the_instances_other_address() {
    let world = World::new(Layout::OwnAddress);
    let job = format!("{}/o/r", world.job.url());
    let out = fjo_testenv::git()
        .current_dir(world.checkout.path())
        .args(["config", "remote.origin.url", &job])
        .status()
        .expect("git runs");
    assert!(out.success());
    for (repository, whose, asked) in [
        (Some("o/r"), Whose::Users, vec![On::Other]),
        (Some("o/other"), Whose::Users, vec![]),
        (None, Whose::Users, vec![]),
        (Some("o/r"), Whose::TheJobs, vec![]),
    ] {
        let mut c = world.command(&world.hosts, Way::Remote, true, Some("env"), whose);
        c.env("FORGEJO_HOST", world.other.url());
        if let Some(repository) = repository {
            c.env("GITHUB_REPOSITORY", repository);
        }
        let out = c.args(["raw", "repo", "get"]).output().expect("runs");
        assert_eq!(out.status.success(), !asked.is_empty(), "{repository:?} {whose:?}: {out:?}");
        assert_eq!(world.receivers(), asked, "{repository:?} {whose:?}");
    }
    // What goes by the remotes themselves reads them the same way.
    let mut c = world.command(&world.hosts, Way::Remote, true, Some("env"), Whose::Users);
    c.env("FORGEJO_HOST", world.other.url()).env("GITHUB_REPOSITORY", "o/r");
    let out = c.args(["repo", "set-default", "o/r"]).output().expect("runs");
    let said = String::from_utf8_lossy(&out.stderr);
    assert!(out.status.success() && !said.contains("no remote of this checkout is"), "{said}");
    // So its branch is the repository's when `-R` names it.
    let mut c = world.command(&world.hosts, Way::Remote, true, Some("env"), Whose::Users);
    c.env("FORGEJO_HOST", world.other.url()).env("GITHUB_REPOSITORY", "o/r");
    let out = c.args(["api", "repos/{owner}/{repo}/branches/{branch}", "-R", "o/r"]).output();
    let out = out.expect("runs");
    assert!(out.status.success(), "{out:?}");
    assert_eq!(world.receivers(), [On::Other]);
}

/// The tests here that run git, run with git's repository variables set, as `git rebase --exec`
/// and a hook set them. Bug this prevents: they changed the repository the variables name.
#[test]
fn the_callers_repository_is_left_alone() {
    fjo_testenv::assert_tests_leave_the_callers_repository_alone(&[
        "a_default_is_saved_only",
        "a_jobs_checkout_is_its",
    ]);
}
