//! Which server receives the token in the environment, end to end through the real binary.
//!
//! `FJO_TOKEN`/`FORGEJO_TOKEN` say nothing about the instance they are for, so every way a host
//! can be chosen is crossed here with every place a token can be read from, inside a Forgejo
//! Actions job and outside one, and the servers themselves say what they were sent.

use std::io::{Read, Write};
use std::sync::{Arc, Mutex};

use assert_cmd::Command;

/// The environment's token, which no server but the expected one may see.
const TOKEN: &str = "env-token";

/// A loopback server that answers every request as Forgejo's `GET /user` would, and keeps the
/// `Authorization` header of each.
struct Server {
    /// `127.0.0.1:PORT`.
    authority: String,
    seen: Arc<Mutex<Vec<String>>>,
}

impl Server {
    fn start() -> Self {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("bind loopback");
        let authority = listener.local_addr().expect("an address").to_string();
        let seen = Arc::new(Mutex::new(Vec::new()));
        let log = Arc::clone(&seen);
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
                let auth = head
                    .lines()
                    .filter_map(|l| l.split_once(':'))
                    .find(|(name, _)| name.eq_ignore_ascii_case("authorization"))
                    .map_or(String::new(), |(_, v)| v.trim().to_owned());
                log.lock().expect("the log").push(auth);
                let body = r#"{"id":1,"login":"me"}"#;
                let _ = write!(
                    stream,
                    "HTTP/1.1 200 OK\r\ncontent-type: application/json\r\ncontent-length: {}\r\n\
                     connection: close\r\n\r\n{body}",
                    body.len()
                );
            }
        });
        Self { authority, seen }
    }

    fn url(&self) -> String {
        format!("http://{}", self.authority)
    }

    /// Whether the environment's token arrived since the last call.
    fn got_the_token(&self) -> bool {
        let seen = std::mem::take(&mut *self.seen.lock().expect("the log"));
        seen.iter().any(|auth| auth.contains(TOKEN))
    }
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

struct World {
    job: Server,
    active: Server,
    other: Server,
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
    fn new() -> Self {
        let (job, active, other) = (Server::start(), Server::start(), Server::start());
        let configured = |login: &str| {
            let dir = tmp();
            let host = |s: &Server| {
                format!("[[hosts]]\nname = \"{}\"\nurl = \"{}\"\n{login}\n", s.authority, s.url())
            };
            let text =
                format!("active = \"{}\"\n\n{}{}", active.authority, host(&active), host(&other));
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
            let done = std::process::Command::new("git")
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
    ) -> Command {
        let mut c = Command::cargo_bin("fjo").expect("the fjo binary is built for its own tests");
        for (var, _) in std::env::vars_os() {
            let name = var.to_string_lossy();
            if ["FJO_", "FJ_", "FORGEJO_", "GITHUB_", "GIT_"].iter().any(|p| name.starts_with(p)) {
                c.env_remove(&var);
            }
        }
        c.env("FJO_CONFIG_DIR", config.path()).env("FORGEJO_TOKEN", TOKEN);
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

    fn servers(&self) -> [(On, &Server); 3] {
        [(On::Job, &self.job), (On::Active, &self.active), (On::Other, &self.other)]
    }

    /// The instances that were sent the token since the last call.
    fn receivers(&self) -> Vec<On> {
        self.servers().into_iter().filter(|(_, s)| s.got_the_token()).map(|(on, _)| on).collect()
    }

    fn observe(
        &self,
        config: &tempfile::TempDir,
        way: Way,
        job: bool,
        store: Option<&str>,
    ) -> Outcome {
        let run = |args: &[&str], input: String| {
            self.command(config, way, job, store)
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
            .servers()
            .into_iter()
            .filter_map(|(on, server)| {
                let request = format!("protocol=http\nhost={}\n\n", server.authority);
                let out = run(&["auth", "git-credential", "get"], request);
                assert!(out.status.success(), "a helper never fails");
                String::from_utf8_lossy(&out.stdout).contains(TOKEN).then_some(on)
            })
            .collect();
        Outcome { api, status, auth_token, git }
    }
}

/// Bug this prevents: "is there an environment token" and "whose is it" being two questions with
/// two answers. With `FJO_CREDENTIAL_STORE=file` a job's token went to the fallback host, to the
/// active host, to the checkout's host, and to all three through git; and `auth status` sent the
/// token of the host `FORGEJO_HOST` names to every other one.
#[test]
fn the_environments_token_reaches_the_host_it_is_for_and_no_other() {
    let world = World::new();
    let mut wrong = Vec::new();
    let mut check = |what: &str, config: &tempfile::TempDir, stores: &[Option<&str>]| {
        for (way, job, expected) in ways() {
            // A last resort is one only while nothing is configured.
            let config = if matches!(way, Way::Fallback) { &world.empty } else { config };
            for &store in stores {
                let got = world.observe(config, way, job, store);
                if got != expected {
                    wrong.push(format!(
                        "{what}, {way:?}, in a job: {job}, store {store:?}:\n  expected \
                         {expected:?}\n       got {got:?}"
                    ));
                }
            }
        }
    };
    let every_store = [None, Some("file"), Some("keyring"), Some("env")];
    check("no login recorded", &world.hosts, &every_store);
    // `file` and `keyring` read that store alone for an account that has a login recorded.
    check("a login with no readable token", &world.unreadable, &[None, Some("env")]);
    assert!(wrong.is_empty(), "{} wrong:\n{}", wrong.len(), wrong.join("\n"));
}

/// Bug this prevents: `fjo auth token -R other/o/r` printing the token of the host it did resolve,
/// for a script that then sends it to the one it named.
#[test]
fn an_auth_command_refuses_a_repository_on_another_instance() {
    let world = World::new();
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
        assert!(said.contains(&world.other.authority) && said.contains("--host"), "{said}");
    };
    for args in commands {
        let command = || world.command(&world.unreadable, Way::ActiveHost, false, Some("env"));
        let mut flag = command();
        flag.args(*args).args(["-R", &named]);
        refused(flag);
        let mut variable = command();
        variable.args(*args).env("FJO_REPO", &named);
        refused(variable);
    }
    // The same instance is no contradiction, and neither is a repository that names none.
    for repo in [format!("{}/o/r", world.active.url()), "o/r".to_owned()] {
        let mut c = world.command(&world.unreadable, Way::ActiveHost, false, Some("env"));
        c.args(["auth", "token", "-R", &repo]).assert().success().stdout(TOKEN);
    }
}

/// A link somebody sent must not be able to collect a token: only `--host` and its variables take
/// a host `hosts.toml` does not know, and the refusal says so.
#[test]
fn a_pasted_repository_on_an_unknown_host_is_refused_even_with_a_token() {
    let world = World::new();
    let pasted = format!("{}/o/r", world.other.url());
    let out = world
        .command(&world.empty, Way::ActiveHost, false, None)
        .args(["api", "user", "-R", &pasted])
        .output()
        .expect("runs");
    let said = String::from_utf8_lossy(&out.stderr).into_owned();
    assert_eq!(out.status.code(), Some(4), "{said}");
    assert!(said.contains(&format!("--host {}", world.other.authority)), "{said}");
    assert!(said.contains("FJO_TOKEN"), "{said}");
    assert_eq!(world.receivers(), []);
}
