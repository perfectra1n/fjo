//! An instance that moved to `https`, driven as a process against a server that has a certificate
//! and sends whoever asks it in plain HTTP to the same place over TLS.

use std::io::{BufRead, BufReader, Read, Write};
use std::net::{TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use tokio_rustls::rustls::pki_types::pem::PemObject;
use tokio_rustls::rustls::pki_types::{CertificateDer, PrivateKeyDer};
use tokio_rustls::rustls::{ServerConfig, ServerConnection, StreamOwned, crypto};

mod common;
use common::kept_in;

fn fixture(name: &str) -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("../forgejo-core/tests/fixtures/tls").join(name)
}

/// Each request: `http` or `https`, then all of it.
type Log = Arc<Mutex<Vec<String>>>;

/// A server on `localhost`, by its port. Over TLS it answers what `answer` says to a path.
fn serve(answer: impl Fn(&str) -> String + Send + 'static) -> (u16, Log) {
    let certs = CertificateDer::pem_file_iter(fixture("server.pem")).expect("server.pem");
    let key = PrivateKeyDer::from_pem_file(fixture("server.key")).expect("server.key");
    let config = ServerConfig::builder_with_provider(crypto::aws_lc_rs::default_provider().into())
        .with_safe_default_protocol_versions()
        .expect("versions")
        .with_no_client_auth()
        .with_single_cert(certs.map(|c| c.expect("a certificate")).collect(), key)
        .expect("a server's configuration");
    let config = Arc::new(config);
    let listener = TcpListener::bind("127.0.0.1:0").expect("bind loopback");
    let port = listener.local_addr().expect("an address").port();
    let log = Log::default();
    let seen = Arc::clone(&log);
    std::thread::spawn(move || {
        for tcp in listener.incoming().flatten() {
            let mut first = [0u8];
            if tcp.peek(&mut first).unwrap_or(0) == 0 {
                continue;
            }
            if first[0].is_ascii_alphabetic() {
                let to = |path: &str| {
                    format!(
                        "HTTP/1.1 307 X\r\nlocation: https://localhost:{port}{path}\r\n\
                         content-length: 0\r\nconnection: close\r\n\r\n"
                    )
                };
                reply::<TcpStream>("http", tcp, &seen, to);
            } else {
                let tls = ServerConnection::new(Arc::clone(&config)).expect("a connection");
                let ok = |path: &str| {
                    let body = answer(path);
                    format!(
                        "HTTP/1.1 200 X\r\ncontent-type: application/json\r\ncontent-length: {}\
                         \r\nconnection: close\r\n\r\n{body}",
                        body.len()
                    )
                };
                reply("https", StreamOwned::new(tls, tcp), &seen, ok);
            }
        }
    });
    (port, log)
}

fn reply<S: Read + Write>(scheme: &str, stream: S, seen: &Log, answer: impl Fn(&str) -> String) {
    let mut reader = BufReader::new(stream);
    let mut asked = format!("{scheme} ");
    while reader.read_line(&mut asked).is_ok_and(|n| n > 2) {}
    let length = asked
        .to_ascii_lowercase()
        .lines()
        .find_map(|l| l.strip_prefix("content-length:").and_then(|n| n.trim().parse::<u64>().ok()));
    let _ = reader.by_ref().take(length.unwrap_or(0)).read_to_string(&mut asked);
    let path = asked.split_whitespace().nth(2).unwrap_or_default().to_owned();
    seen.lock().expect("the log").push(asked);
    let _ = reader.get_mut().write_all(answer(&path).as_bytes());
    let _ = reader.get_mut().flush();
}

fn take(log: &Log) -> Vec<String> {
    std::mem::take(&mut *log.lock().expect("the log"))
}

/// `hosts.toml` in `dir`, as private as fjo makes it.
fn save(dir: &Path, hosts: &str) {
    let at = dir.join("hosts.toml");
    std::fs::write(&at, hosts).expect("hosts.toml");
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&at, std::fs::Permissions::from_mode(0o600)).expect("its mode");
    }
}

/// `fjo args`, with its configuration in `dir`: its exit code, stdout and stderr. The test's
/// CA is one the system trusts.
fn fjo(dir: &Path, args: &[&str], stdin: &str) -> (i32, String, String) {
    let mut c = fjo_testenv::command(env!("CARGO_BIN_EXE_fjo"));
    c.env_clear()
        .env("HOME", dir)
        .env("FJO_CONFIG_DIR", dir)
        .envs(kept_in(dir))
        .env("FJO_CREDENTIAL_STORE", "file");
    c.env("PATH", std::env::var_os("PATH").unwrap_or_default());
    c.env("SSL_CERT_FILE", fixture("ca.pem")).current_dir(dir).args(args);
    c.stdin(std::process::Stdio::piped());
    c.stdout(std::process::Stdio::piped()).stderr(std::process::Stdio::piped());
    let mut child = c.spawn().expect("fjo runs");
    let _ = child.stdin.take().expect("a pipe").write_all(stdin.as_bytes());
    let out = child.wait_with_output().expect("fjo ends");
    let text = |bytes: &[u8]| String::from_utf8_lossy(bytes).into_owned();
    (out.status.code().unwrap_or(-1), text(&out.stdout), text(&out.stderr))
}

/// Bug this prevents: a session made while the instance was at `http://` never renewed once it is
/// saved with `https://`, since its renewal address no longer looked like the instance's; for a
/// command and for git alike. It is asked over `https` alone, and kept with that address.
#[test]
fn a_session_from_before_https_is_renewed_over_https() {
    let (port, log) = serve(|path| {
        match path {
        "/f1/login/oauth/access_token" => {
            r#"{"access_token":"fresh","refresh_token":"r2","token_type":"bearer","expires_in":3600}"#
        }
        _ => r#"{"id":1,"login":"me"}"#,
    }
    .to_owned()
    });
    let at = format!("localhost:{port}/f1");
    let session_at = |dir: &Path, endpoint: &str| {
        let session = format!(
            r#"{{"v":1,"kind":"oauth2","access_token":"stale","refresh_token":"r1","expires_at":"2020-01-01T00:00:00Z","client_id":"c","token_endpoint":"{endpoint}"}}"#
        );
        let hosts = format!(
            "active = \"{at}\"\n[[hosts]]\nname = \"{at}\"\nurl = \"https://{at}\"\n\
             active_login = \"me\"\n[[hosts.logins]]\nuser = \"me\"\ntoken = '{session}'\n"
        );
        save(dir, &hosts);
    };
    let git = format!("protocol=https\nhost=localhost:{port}\npath=f1/o/r.git\n\n");
    for (args, stdin) in [(&["api", "user"][..], ""), (&["auth", "git-credential", "get"], &git)] {
        let dir = tempfile::tempdir().expect("a temporary directory");
        session_at(dir.path(), &format!("http://{at}/login/oauth/access_token"));
        let (code, out, err) = fjo(dir.path(), args, stdin);
        assert_eq!((code, err.as_str()), (0, ""), "{args:?}: {out}");
        let asked = take(&log);
        assert!(asked[0].starts_with("https POST /f1/login/oauth/access_token"), "{asked:?}");
        assert!(asked[0].contains("refresh_token=r1"), "{asked:?}");
        assert!(asked.iter().all(|a| a.starts_with("https ")), "{asked:?}");
        let kept = std::fs::read_to_string(dir.path().join("hosts.toml")).expect("hosts.toml");
        assert!(kept.contains(&format!("https://{at}/login/oauth/access_token")), "{kept}");
        assert!(kept.contains("r2") && !kept.contains("http://"), "{kept}");
    }

    // Anywhere else is no more this instance than before.
    for endpoint in [
        "http://localhost:1/f1/login/oauth/access_token".to_owned(),
        format!("http://127.0.0.1:{port}/f1/login/oauth/access_token"),
        format!("http://localhost:{port}/f2/login/oauth/access_token"),
    ] {
        let dir = tempfile::tempdir().expect("a temporary directory");
        session_at(dir.path(), &endpoint);
        let (_, _, err) = fjo(dir.path(), &["api", "user"], "");
        assert!(err.contains("is outside"), "{endpoint}: {err}");
        let asked = take(&log);
        assert!(asked.iter().all(|a| !a.contains("r1")), "{endpoint}: {asked:?}");
    }
}

/// Bug this prevents: `fjo api` advising to log in at another server, because that one, to which
/// the instance had sent a download on, redirects its own `http://` to `https://`.
#[test]
fn another_servers_https_is_not_the_instances() {
    let (elsewhere, log) = serve(|_| r#"{"a":1}"#.to_owned());
    let instance = TcpListener::bind("127.0.0.1:0").expect("bind loopback");
    let at = instance.local_addr().expect("an address").to_string();
    let seen = Log::default();
    std::thread::spawn(move || {
        for tcp in instance.incoming().flatten() {
            reply("http", tcp, &seen, |_| {
                format!(
                    "HTTP/1.1 302 X\r\nlocation: http://localhost:{elsewhere}/file\r\n\
                     content-length: 0\r\nconnection: close\r\n\r\n"
                )
            });
        }
    });
    let dir = tempfile::tempdir().expect("a temporary directory");
    let hosts = format!(
        "active = \"{at}\"\n[[hosts]]\nname = \"{at}\"\nurl = \"http://{at}\"\n\
         [[hosts.logins]]\nuser = \"me\"\ntoken = \"s3cret\"\n"
    );
    save(dir.path(), &hosts);
    let (code, out, err) = fjo(dir.path(), &["api", "file"], "");
    assert_eq!(code, 0, "{err}");
    assert!(out.contains("\"a\""), "{out}");
    let asked = take(&log);
    assert_eq!(asked.len(), 2, "{asked:?}");
    assert!(asked.iter().all(|a| !a.contains("s3cret")), "{asked:?}");
    assert!(!err.contains("auth login"), "{err}");
}
