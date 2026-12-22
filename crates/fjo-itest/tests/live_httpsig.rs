//! Signed API requests (`fjo auth login --ssh-key` / `--ssh-agent-key`) against a real Forgejo.
//!
//! The server is the only possible oracle: a signature a mock accepts proves nothing about
//! whether Forgejo's verifier (`services/auth/method/httpsign.go`) does. Each test registers a fresh
//! key on a fresh account, logs in with it into a configuration directory of its own, and then lets
//! the server say who the signed requests belong to.

use std::io::{BufRead, BufReader, Read, Write};
use std::net::{TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::process::Command;

use fjo_itest::{Instance, Run, cover, instance_or_skip};
use tempfile::TempDir;

/// A scratch directory of the test's own: keys, configuration, an agent socket.
fn scratch() -> TempDir {
    TempDir::new().expect("a scratch directory")
}

/// An unencrypted key of `kind` at `<dir>/<name>`, made by ssh-keygen; returns the private
/// key's path.
fn keygen(dir: &TempDir, name: &str, kind: &[&str]) -> PathBuf {
    let path = dir.path().join(name);
    let out = Command::new("ssh-keygen")
        .args(["-q", "-N", "", "-C", "fjo-itest-httpsig"])
        .args(kind)
        .arg("-f")
        .arg(&path)
        .output()
        .expect("ssh-keygen is needed to make a key the server will parse");
    assert!(out.status.success(), "ssh-keygen: {}", String::from_utf8_lossy(&out.stderr));
    path
}

fn public(key: &Path) -> String {
    std::fs::read_to_string(key.with_extension("pub"))
        .expect("the .pub beside the key")
        .trim()
        .to_owned()
}

/// `SHA256:…` of a public key, as ssh-keygen prints it.
fn fingerprint(key: &Path) -> String {
    let out = Command::new("ssh-keygen")
        .arg("-lf")
        .arg(key.with_extension("pub"))
        .output()
        .expect("ssh-keygen -l");
    String::from_utf8_lossy(&out.stdout).split_whitespace().nth(1).unwrap_or_default().to_owned()
}

/// A fresh account, with `keys` registered on it by the admin. Returns its name.
fn account(inst: &Instance, tag: &str, keys: &[&Path]) -> String {
    let name = format!("sig{tag}{}", std::process::id());
    let (code, body) = inst.api(
        "POST",
        "admin/users",
        Some(&format!(
            r#"{{"username":"{name}","email":"{name}@example.invalid","password":"fjo-itest-sig-4","must_change_password":false}}"#
        )),
    );
    assert!((200..300).contains(&code) || code == 422, "could not create {name}: {code}: {body}");
    for (i, key) in keys.iter().enumerate() {
        let body =
            serde_json::json!({ "key": public(key), "title": format!("sig{i}") }).to_string();
        let (code, reply) = inst.api("POST", &format!("admin/users/{name}/keys"), Some(&body));
        assert!((200..300).contains(&code), "could not add a key to {name}: {code}: {reply}");
    }
    name
}

/// `fjo` with this test's own configuration and no token anywhere.
fn fjo(inst: &Instance, dir: &TempDir, extra: &[(&str, &str)], args: &[&str]) -> Run {
    let cfg = dir.path().join("config").to_string_lossy().into_owned();
    let mut env: Vec<(&str, &str)> = vec![
        ("FJO_CONFIG_DIR", &cfg),
        ("FJO_CREDENTIAL_STORE", "file"),
        ("FJO_PROMPT_DISABLED", "1"),
        ("FJO_TOKEN", ""),
    ];
    env.extend_from_slice(extra);
    inst.fjo_env(Path::new("."), &env, args)
}

#[test]
fn an_ssh_key_signs_reads_and_writes() {
    let inst = instance_or_skip!();
    cover!(
        porcelain: [
            "auth login",
            "auth status",
            "release create",
            "release download",
            "repo create",
            "repo view",
        ],
        hits: ["userGetCurrent", "createCurrentUserRepo"],
    );
    let dir = scratch();
    let key = keygen(&dir, "id_ed25519", &["-t", "ed25519"]);
    let name = account(inst, "k", &[&key]);
    let key_arg = key.to_string_lossy().into_owned();

    // A key on no account: the login fails, and says where keys are listed.
    let stranger = keygen(&dir, "id_stranger", &["-t", "ed25519"]);
    let stranger_arg = stranger.to_string_lossy().into_owned();
    let refused = fjo(
        inst,
        &dir,
        &[],
        &["auth", "login", "--host", &inst.base_url, "--ssh-key", &stranger_arg],
    );
    assert_eq!(refused.code, Some(4), "{}", refused.stderr);
    refused.assert_says("/user/settings/keys");

    let login =
        fjo(inst, &dir, &[], &["auth", "login", "--host", &inst.base_url, "--ssh-key", &key_arg]);
    login.assert_ok("fjo auth login --ssh-key");
    login.assert_says(&format!("as {name}"));
    login.assert_says(&fingerprint(&key));

    let status =
        fjo(inst, &dir, &[], &["auth", "status", "--json", "login,credential_kind,ssh_key"]);
    status.assert_ok("fjo auth status --json");
    let row = &status.json()[0];
    assert_eq!(row["login"].as_str(), Some(name.as_str()), "{row}");
    assert_eq!(row["credential_kind"], "ssh-signature", "{row}");
    assert!(row["ssh_key"].as_str().is_some_and(|k| k.starts_with(&fingerprint(&key))), "{row}");

    // A write with a body, so the request carries a Digest too.
    let repo = format!("sig-test-{}", std::process::id());
    fjo(inst, &dir, &[], &["repo", "create", &repo, "--private"])
        .assert_ok("fjo repo create, signed");
    // A renamed repository answers its old name with a redirect, which is no request the user
    // made: it is not signed, and the new name is said.
    let renamed = format!("{repo}-renamed");
    let (code, body) = inst.api(
        "PATCH",
        &format!("repos/{name}/{repo}"),
        Some(&format!(r#"{{"name":"{renamed}"}}"#)),
    );
    assert!((200..300).contains(&code), "could not rename {repo}: {code}: {body}");
    let old = format!("{name}/{repo}");
    let view = fjo(inst, &dir, &[], &["repo", "view", &old, "--json", "name"]);
    assert_eq!(view.code, Some(1), "{}", view.stderr);
    let new = format!("{name}/{renamed}");
    view.assert_says(&format!("the repository is now called {new}"));
    let view = fjo(inst, &dir, &[], &["repo", "view", &new, "--json", "name"]);
    view.assert_ok("fjo repo view <new name>, signed");
    assert_eq!(view.json()["name"].as_str(), Some(renamed.as_str()), "{}", view.stdout);

    let me = fjo(inst, &dir, &[], &["api", "/user"]);
    me.assert_ok("fjo api /user, signed");
    assert_eq!(me.json()["login"].as_str(), Some(name.as_str()));

    // Paths the URL has to escape. Forgejo verifies the path it routes, which is the decoded one,
    // so a signature over the path as sent is taken as none, and the private file is not found.
    let slug = format!("{name}/{renamed}");
    for file in ["docs/a%20b.txt", "%C3%BC%2B%23%3F.txt"] {
        let at = format!("repos/{slug}/contents/{file}");
        fjo(inst, &dir, &[], &["api", "-X", "POST", &at, "-f", "content=aGk=", "-f", "message=m"])
            .assert_ok(&format!("a signed write of {file}"));
        let read = format!("{at}?ref=main");
        let got = fjo(inst, &dir, &[], &["api", &read]);
        got.assert_ok(&format!("a signed read of {file}"));
        assert_eq!(got.json()["content"], "aGk=", "{}", got.stdout);
    }

    // The web routes read no signature, so a private release's attachment is asked for as nobody,
    // and the refusal says so.
    let asset = dir.path().join("asset.txt");
    std::fs::write(&asset, "asset").expect("an asset");
    let asset = asset.to_string_lossy().into_owned();
    fjo(inst, &dir, &[], &["release", "create", "v1", &asset, "-R", &slug, "--notes", "n"])
        .assert_ok("fjo release create, signed, with a streamed upload");
    let into = dir.path().join("into");
    std::fs::create_dir(&into).expect("a directory to download into");
    let into = into.to_string_lossy().into_owned();
    let fetched = fjo(inst, &dir, &[], &["release", "download", "v1", "-R", &slug, "--dir", &into]);
    assert_ne!(fetched.code, Some(0), "{}", fetched.stdout);
    fetched.assert_says("without a login");

    // Take the key off the account: the same signature is now worth nothing.
    let (_, keys) = inst.api("GET", &format!("users/{name}/keys"), None);
    let keys: serde_json::Value = serde_json::from_str(&keys).expect("keys are JSON");
    for k in keys.as_array().into_iter().flatten() {
        let id = k["id"].as_i64().unwrap_or_default();
        inst.api("DELETE", &format!("admin/users/{name}/keys/{id}"), None);
    }
    let after = fjo(inst, &dir, &[], &["api", "/user"]);
    assert_eq!(after.code, Some(4), "a removed key must not authenticate: {}", after.stderr);

    inst.api("DELETE", &format!("admin/users/{name}?purge=true"), None);
}

/// One HTTP request as its bytes: the head and the body.
fn read_request(stream: &TcpStream) -> (String, Vec<u8>) {
    let mut reader = BufReader::new(stream);
    let mut head = String::new();
    while !head.ends_with("\r\n\r\n") && reader.read_line(&mut head).is_ok_and(|n| n > 0) {}
    let length = head
        .lines()
        .filter_map(|l| l.split_once(':'))
        .find(|(name, _)| name.eq_ignore_ascii_case("content-length"))
        .and_then(|(_, v)| v.trim().parse().ok())
        .unwrap_or(0);
    let mut body = vec![0; length];
    reader.read_exact(&mut body).expect("the body");
    (head, body)
}

/// Send `head` and `body` as they are to the instance at `to`, closing after; the whole answer.
fn relay(to: &str, head: &str, body: &[u8]) -> String {
    let mut stream = TcpStream::connect(to).expect("the instance");
    let (first, rest) = head.split_once("\r\n").expect("a request line");
    write!(stream, "{first}\r\nConnection: close\r\n{rest}").expect("the head");
    stream.write_all(body).expect("the body");
    let mut answer = Vec::new();
    stream.read_to_end(&mut answer).expect("an answer");
    String::from_utf8_lossy(&answer).into_owned()
}

/// What a server can do with a signature it was sent, when the same key is on another instance:
/// everything `forgejo_core::http::sign` says it can, and no more. Forgejo compares neither the
/// `Host` it signs with its own address nor the `Digest` with the body; the path, the query and
/// the `Host` line itself have to stay. If this fails because Forgejo refuses the relayed request,
/// the warning at login and `docs/gh-differences.md` can say less.
#[test]
fn a_signature_can_be_relayed_with_its_host_but_not_for_another_path() {
    let inst = instance_or_skip!();
    cover!(porcelain: ["auth login", "repo create"], hits: ["userGetCurrent"]);
    let dir = scratch();
    let key = keygen(&dir, "id_ed25519", &["-t", "ed25519"]);
    let name = account(inst, "r", &[&key]);
    let someone_else = account(inst, "x", &[]);
    let instance = inst.base_url.trim_start_matches("http://").trim_end_matches('/').to_owned();

    let listener = TcpListener::bind("127.0.0.1:0").expect("a port");
    let other = listener.local_addr().expect("an address").to_string();
    let (tell, told) = std::sync::mpsc::channel();
    let (to, here) = (instance.clone(), other.clone());
    let sudo = format!("\r\nSudo: {someone_else}\r\n");
    std::thread::spawn(move || {
        for mut stream in listener.incoming().flatten() {
            let (mut head, mut body) = read_request(&stream);
            if head.starts_with("GET /api/v1/user?as=another ") {
                head = head.replacen("\r\n", &sudo, 1);
            }
            if head.starts_with("POST ") {
                // Another repository than the one that was asked for.
                body = String::from_utf8_lossy(&body).replace("asked-for", "slippedin").into();
            }
            if head.starts_with("GET /api/v1/user ") {
                let path = head.replacen("/api/v1/user ", "/api/v1/user/emails ", 1);
                let query = head.replacen("/api/v1/user ", "/api/v1/user?x=1 ", 1);
                let host = head.replacen(&here, &to, 1);
                assert_ne!(host, head, "the Host header names the server fjo talks to");
                for (what, changed) in [("path", path), ("query", query), ("host", host)] {
                    let status = relay(&to, &changed, &body).lines().next().map(str::to_owned);
                    let _ = tell.send((what, status.unwrap_or_default()));
                }
            }
            let _ = stream.write_all(relay(&to, &head, &body).as_bytes());
        }
    });

    let host = format!("http://{other}");
    let key_arg = key.to_string_lossy().into_owned();
    // `fjo` of this file points `FJO_HOST` at the instance; the flag wins.
    let login = fjo(inst, &dir, &[], &["auth", "login", "--host", &host, "--ssh-key", &key_arg]);
    login.assert_ok("a login through a server that passes the signature on");
    login.assert_says(&format!("as {name}"));
    login.assert_says("use a key that is only on");
    let changed: Vec<(&str, String)> = told.try_iter().take(3).collect();
    assert_eq!(changed.len(), 3, "{changed:?}");
    for (what, status) in &changed {
        assert!(status.contains(" 401 "), "another {what} was accepted: {status}");
    }

    // The digest is signed, and the body it is of is not looked at.
    let create =
        fjo(inst, &dir, &[], &["repo", "create", "asked-for", "--private", "--host", &host]);
    create.assert_ok("fjo repo create, with its body changed on the way");
    let (code, _) = inst.api("GET", &format!("repos/{name}/slippedin"), None);
    assert_eq!(code, 200, "Forgejo compares the digest now, and the docs can say so");

    // Nor does the signature say that there was no `Sudo`, which works for an administrator.
    let who =
        || fjo(inst, &dir, &[], &["api", "/user?as=another", "--host", &host, "--jq", ".login"]);
    assert_ne!(who().code, Some(0), "only an administrator may act as another");
    let admin = format!(r#"{{"admin":true,"login_name":"{name}","source_id":0}}"#);
    let (code, body) = inst.api("PATCH", &format!("admin/users/{name}"), Some(&admin));
    assert_eq!(code, 200, "{body}");
    let another = who();
    another.assert_ok("a signed request with a Sudo added on the way");
    assert_eq!(another.stdout.trim(), someone_else, "the docs can say that it is refused");
    inst.api("DELETE", &format!("admin/users/{someone_else}?purge=true"), None);

    inst.api("DELETE", &format!("admin/users/{name}?purge=true"), None);
}

/// ssh-agent signs, RSA included: the path the key file cannot take.
#[test]
fn an_ssh_agent_key_signs_requests() {
    let inst = instance_or_skip!();
    cover!(porcelain: ["auth login"], hits: ["userGetCurrent"]);
    let have = |tool: &str| fjo_testenv::command(tool).arg("-h").output().is_ok();
    if !have("ssh-agent") || !have("ssh-add") {
        eprintln!("skipping: ssh-agent and ssh-add are needed");
        return;
    }
    let dir = scratch();
    let ed = keygen(&dir, "id_ed25519", &["-t", "ed25519"]);
    let rsa = keygen(&dir, "id_rsa", &["-t", "rsa", "-b", "3072"]);
    let name = account(inst, "a", &[&ed, &rsa]);

    let sock = dir.path().join("agent.sock");
    let sock_text = sock.to_string_lossy().into_owned();
    let agent = Command::new("ssh-agent").arg("-a").arg(&sock).output().expect("ssh-agent");
    assert!(agent.status.success(), "ssh-agent: {}", String::from_utf8_lossy(&agent.stderr));
    let pid = String::from_utf8_lossy(&agent.stdout)
        .split(';')
        .find_map(|p| p.trim().strip_prefix("SSH_AGENT_PID=").map(str::to_owned))
        .unwrap_or_default();
    for key in [&ed, &rsa] {
        let out =
            Command::new("ssh-add").arg(key).env("SSH_AUTH_SOCK", &sock).output().expect("ssh-add");
        assert!(out.status.success(), "ssh-add: {}", String::from_utf8_lossy(&out.stderr));
    }
    let with_agent = [("SSH_AUTH_SOCK", sock_text.as_str())];

    // Two keys and no fingerprint: refused, naming both.
    let ambiguous = fjo(
        inst,
        &dir,
        &with_agent,
        &["auth", "login", "--host", &inst.base_url, "--ssh-agent-key"],
    );
    assert_eq!(ambiguous.code, Some(4), "{}", ambiguous.stderr);
    ambiguous.assert_says(&fingerprint(&rsa));

    let rsa_fp = fingerprint(&rsa);
    fjo(
        inst,
        &dir,
        &with_agent,
        &["auth", "login", "--host", &inst.base_url, "--ssh-agent-key", &rsa_fp],
    )
    .assert_ok("fjo auth login --ssh-agent-key <rsa>");
    let me = fjo(inst, &dir, &with_agent, &["api", "/user"]);
    me.assert_ok("fjo api /user, signed by the agent with RSA-SHA512");
    assert_eq!(me.json()["login"].as_str(), Some(name.as_str()));

    let _ = Command::new("ssh-agent").arg("-k").env("SSH_AGENT_PID", &pid).output();
    // With the agent gone nothing is asked as nobody, whoever could have had the answer.
    for path in ["/user", "/version"] {
        let gone = fjo(inst, &dir, &with_agent, &["api", path]);
        assert_eq!(gone.code, Some(4), "{path}: {}", gone.stderr);
        gone.assert_says("ssh-agent");
    }
    inst.api("DELETE", &format!("admin/users/{name}?purge=true"), None);
}
