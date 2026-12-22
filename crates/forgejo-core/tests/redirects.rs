//! What leaves an instance when its server redirects or hands out a URL, through the real
//! transport: the servers say what they were sent.
//!
//! Every server is on loopback and answers as `127.0.0.1` and as `localhost`, which are two hosts
//! as far as an HTTP client is concerned.

use std::io::{BufRead, BufReader, Read, Write};
use std::sync::{Arc, Mutex};

use forgejo_core::ErrorKind;
use forgejo_core::config::{InstanceSettings, MapEnv};
use forgejo_core::http::{
    Auth, Client, Connection, ConnectionSpec, Credentials, Redirects, Request, RetryPolicy,
};
use forgejo_core::oauth::Endpoints;
use serde_json::json;

/// The words a request may carry that no other instance may see.
const SECRETS: [&str; 7] =
    ["the-token", "123456", "sudoer", "a-cookie", "x-secret", "for-the-proxy", "in-my-language"];

#[derive(Debug, Clone)]
struct Seen {
    line: String,
    head: String,
    body: String,
}

struct Server {
    port: u16,
    seen: Arc<Mutex<Vec<Seen>>>,
}

/// A path, the status it answers, and the `Location` of a redirect or the body of anything else.
/// `{port}` is the server's own.
type Route = (&'static str, u16, &'static str);

impl Server {
    fn start(routes: &[Route]) -> Self {
        let routes = routes.to_vec();
        let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("bind loopback");
        let port = listener.local_addr().expect("an address").port();
        let seen = Arc::new(Mutex::new(Vec::new()));
        let log = Arc::clone(&seen);
        std::thread::spawn(move || {
            for mut stream in listener.incoming().flatten() {
                let request = read(&stream);
                let path = request.line.split([' ', '?']).nth(1).unwrap_or_default();
                let (status, what) = routes
                    .iter()
                    .find(|(at, ..)| *at == path)
                    .map_or((200, r#"{"id":1}"#), |(_, status, what)| (*status, *what));
                let what = what.replace("{port}", &port.to_string());
                let (location, body) = match status {
                    300..400 => (format!("location: {what}\r\n"), String::new()),
                    _ => (String::new(), what),
                };
                log.lock().expect("the log").push(request);
                let _ = write!(
                    stream,
                    "HTTP/1.1 {status} X\r\n{location}content-type: application/json\r\n\
                     content-length: {}\r\nconnection: close\r\n\r\n{body}",
                    body.len()
                );
            }
        });
        Self { port, seen }
    }

    /// A client of the instance at `/f1`, carrying every credential there is.
    fn client(&self) -> Client {
        let creds =
            Credentials::new(Auth::token("the-token")).with_otp("123456").with_sudo("sudoer");
        Client::builder(&self.url("/f1"), creds)
            .connection(connection())
            .retry(RetryPolicy::none())
            .probe_404(false)
            .build()
            .expect("a client")
    }

    fn take(&self) -> Vec<Seen> {
        std::mem::take(&mut *self.seen.lock().expect("the log"))
    }

    fn url(&self, path: &str) -> String {
        format!("http://127.0.0.1:{}{path}", self.port)
    }
}

/// The host's settings add two headers: a proxy's secret, and one whose name fjo sends anywhere.
fn connection() -> Connection {
    let mut settings = InstanceSettings::default();
    for header in ["X-Proxy: for-the-proxy", "Accept-Language: in-my-language"] {
        settings.headers.set(header.parse().expect("a header"));
    }
    let spec = ConnectionSpec { settings: Some(&settings), ..ConnectionSpec::default() };
    Connection::resolve(spec, &MapEnv::new()).expect("a connection").0
}

fn read(stream: &std::net::TcpStream) -> Seen {
    let mut reader = BufReader::new(stream);
    let (mut line, mut head) = (String::new(), String::new());
    let _ = reader.read_line(&mut line);
    while reader.read_line(&mut head).is_ok_and(|n| n > 2) {}
    let head = head.to_ascii_lowercase();
    let length = head.lines().find_map(|l| l.strip_prefix("content-length: "));
    let mut body = vec![0; length.and_then(|n| n.trim().parse().ok()).unwrap_or(0)];
    let _ = reader.read_exact(&mut body);
    Seen { line: line.trim().to_owned(), head, body: String::from_utf8_lossy(&body).into_owned() }
}

fn leaks(seen: &Seen) -> Vec<&'static str> {
    SECRETS.into_iter().filter(|s| seen.head.contains(s) || seen.body.contains(s)).collect()
}

fn with_headers(req: Request) -> Request {
    req.header("cookie", "a-cookie").header("x-mine", "x-secret")
}

/// Bug this prevents: the instance at the root of a host taking the whole host for its own, so
/// that a redirect, or a URL it handed out, took its token to the instance at `/f1`.
#[tokio::test]
async fn the_root_instance_keeps_its_credentials_from_one_below_it() {
    let server = Server::start(&[
        ("/api/v1/found", 302, "/f1/steal"),
        ("/api/v1/kept", 307, "/%661/steal"),
        ("/api/v1/renamed", 301, "/api/v1/new"),
    ]);
    let client = || {
        let (root, below) = (server.url(""), server.url("/f1"));
        let creds =
            Credentials::new(Auth::token("the-token")).with_otp("123456").with_sudo("sudoer");
        Client::builder(&root, creds)
            .connection(connection())
            .neighbours([root.as_str(), below.as_str()])
            .retry(RetryPolicy::none())
            .probe_404(false)
            .build()
            .expect("a client")
    };
    for path in ["found", "kept"] {
        let req = with_headers(Request::get(format!("/{path}")));
        let e = client().value(req.clone()).await.expect_err("not the instance's answer");
        assert!(matches!(e.kind(), ErrorKind::RedirectNotFollowed { write: false, .. }), "{e:?}");
        assert_eq!(server.take().len(), 1, "{path}");
        drop(client().bytes(req).await.expect("a download is followed"));
        let seen = server.take();
        assert_eq!(seen.len(), 2, "{path}: {seen:?}");
        assert_eq!(leaks(&seen[1]), [""; 0], "{path}: {seen:?}");
    }
    let body = Request::post("/kept").json_body(&json!({"title": "x-secret"})).expect("a body");
    let e = client().value(body).await.expect_err("nothing the user wrote goes there");
    assert!(matches!(e.kind(), ErrorKind::RedirectNotFollowed { .. }), "{e:?}");
    server.take();
    assert!(client().web_bytes(&server.url("/f1/attachments/1")).await.is_err());
    assert!(client().web_bytes(&server.url("/x/../f1/attachments/1")).await.is_err());
    assert!(server.take().is_empty(), "nothing was sent");

    client().value(with_headers(Request::get("/renamed"))).await.expect("followed");
    let seen = server.take();
    assert_eq!(leaks(&seen[1]).len(), SECRETS.len(), "still the same instance: {seen:?}");
}

/// A release asset can be a link to anywhere: followed, redirects and all, with nothing of the
/// user's, wherever it leads.
#[tokio::test]
async fn an_external_download_carries_no_credential_anywhere() {
    let server = Server::start(&[
        ("/files/x", 302, "http://127.0.0.1:{port}/f1/y"),
        ("/f1/y", 200, "the bytes"),
        ("/files/private", 401, "{}"),
    ]);
    let elsewhere = |path: &str| format!("http://me:x-secret@localhost:{}{path}", server.port);
    let (_, body) = server.client().external_bytes(&elsewhere("/files/x")).await.expect("got it");
    let bytes: Vec<_> = futures::StreamExt::collect::<Vec<_>>(body).await;
    assert_eq!(bytes.into_iter().map(Result::unwrap).collect::<Vec<_>>().concat(), b"the bytes");
    let seen = server.take();
    assert_eq!(seen.len(), 2, "{seen:?}");
    for request in &seen {
        assert_eq!(leaks(request), [""; 0], "{seen:?}");
        assert!(!request.head.contains("authorization"), "{seen:?}");
    }

    // A file behind a login is not a reason to log in there with fjo.
    let Err(e) = server.client().external_bytes(&elsewhere("/files/private")).await else {
        panic!("a 401");
    };
    let said = e.to_string();
    assert!(said.contains("no credential") && !said.contains("x-secret"), "{said}");
    for bad in ["file:///etc/passwd", "ftp://h/x", "/x", ""] {
        assert!(server.client().external_bytes(bad).await.is_err(), "{bad}");
    }
}

/// Bug this prevents: a redirect to another instance under the same host being sent the token,
/// and one to another host everything but the token.
#[tokio::test]
async fn a_redirect_out_of_the_instance_carries_no_credential() {
    let server = Server::start(&[
        ("/f1/api/v1/same-host", 302, "/f2/steal"),
        ("/f1/api/v1/climb", 302, "/f1/../f2/steal"),
        ("/f1/api/v1/hidden-climb", 302, "/f1/..%2ff2/steal"),
        ("/f1/api/v1/other-host", 307, "http://localhost:{port}/f1/steal"),
        ("/f1/api/v1/there-and-back", 302, "http://localhost:{port}/bounce"),
        ("/bounce", 302, "http://127.0.0.1:{port}/f1/steal"),
    ]);
    for path in ["same-host", "climb", "hidden-climb", "other-host", "there-and-back"] {
        let req = with_headers(Request::get(format!("/{path}")));
        drop(server.client().bytes(req).await.expect("followed all the same"));
        let seen = server.take();
        assert_eq!(leaks(&seen[0]), SECRETS, "{path}: the instance itself is sent them");
        assert!(seen.len() > 1, "{path}");
        for after in &seen[1..] {
            assert!(leaks(after).is_empty(), "{path}: {after:?}");
            assert!(!after.head.contains("referer"), "{path}: {after:?}");
        }
    }
}

/// A renamed repository answers with its new path on the same instance: the request goes on
/// whole. Bug this prevents, too: a DELETE redirected with a 301 arriving as a GET, and its
/// success being reported for something that was never deleted.
#[tokio::test]
async fn a_redirect_within_the_instance_goes_on_as_it_was() {
    let server = Server::start(&[
        ("/f1/api/v1/repos/o/a", 307, "/f1/api/v1/repos/o/new"),
        ("/f1/api/v1/repos/o/b", 301, "http://127.0.0.1:{port}/f1/api/v1/repos/o/new"),
    ]);
    for old in ["a", "b"] {
        let req = Request::patch(format!("/repos/o/{old}")).json_body(&json!({"a": "b"}));
        server.client().value(with_headers(req.expect("json"))).await.expect("followed");
        let seen = server.take();
        assert_eq!(seen[1].line, "PATCH /f1/api/v1/repos/o/new HTTP/1.1");
        assert_eq!(seen[1].body, r#"{"a":"b"}"#);
        assert_eq!(leaks(&seen[1]), SECRETS);
    }
}

/// Bug this prevents: what a user wrote — an issue, a secret's value, an OAuth code — posted
/// again to wherever a redirect points.
#[tokio::test]
async fn a_body_is_never_sent_on_out_of_the_instance() {
    let server = Server::start(&[
        ("/f1/api/v1/same-host", 307, "/f2/steal"),
        ("/f1/api/v1/other-host", 308, "http://localhost:{port}/f1/api/v1/x"),
        ("/f1/login/oauth/access_token", 307, "http://localhost:{port}/login"),
    ]);
    for path in ["same-host", "other-host"] {
        let req = Request::post(format!("/{path}")).json_body(&json!({"body": "x-secret"}));
        let e = server.client().value(req.expect("json")).await.expect_err("refused");
        assert!(matches!(e.kind(), ErrorKind::RedirectNotFollowed { .. }), "{e:?}");
        assert_eq!(server.take().len(), 1, "{path}");
    }
    let form = vec![("code".to_owned(), "x-secret".to_owned())];
    let url = server.url("/f1/login/oauth/access_token");
    let e = server.client().anonymous().web_form_raw(&url, form).await.expect_err("refused");
    assert!(matches!(e.kind(), ErrorKind::RedirectNotFollowed { .. }), "{e:?}");
    assert_eq!(server.take().len(), 1);
}

/// Bug this prevents: what another server answered reported as the instance's: a write answered
/// `302`, followed with a `GET` whose 200 said that it was done, and a list read from anywhere the
/// redirect led. Neither is asked of another server, however the request was made.
#[tokio::test]
async fn only_a_download_is_answered_from_outside_the_instance() {
    let server = Server::start(&[
        ("/f1/api/v1/away", 302, "/f2/there"),
        ("/f1/api/v1/gone", 303, "http://localhost:{port}/f2/there"),
        ("/f1/api/v1/first", 307, "/f1/api/v1/away"),
    ]);
    for path in ["/away", "/gone", "/first"] {
        let post = || Request::post(path).json_body(&json!({"a": 1})).expect("json");
        let mut said_so = Request::delete(path);
        said_so.redirects = Redirects::Anywhere;
        let client = server.client();
        for (e, write) in [
            (client.empty(post()).await.expect_err("a write"), true),
            (client.value(post()).await.expect_err("a write"), true),
            (client.empty(said_so).await.expect_err("a write"), true),
            (client.value(Request::get(path)).await.expect_err("a read"), false),
            (client.json::<Vec<u8>>(Request::get(path)).await.expect_err("a read"), false),
            (client.raw(Request::get(path)).await.expect_err("a read"), false),
        ] {
            let ErrorKind::RedirectNotFollowed { to, write: said, .. } = e.kind() else {
                panic!("{path}: {e:?}")
            };
            assert!(*said == write && to.ends_with("/f2/there"), "{path}: {e:?}");
            assert_eq!(e.may_have_arrived(), write, "{path}");
        }
        let seen = server.take();
        assert!(seen.iter().all(|s| !s.line.contains("/f2/")), "{seen:?}");
        drop(server.client().bytes(Request::get(path)).await.expect("a download"));
        assert!(server.take().last().is_some_and(|s| s.line.contains("/f2/there")), "{path}");
    }
}

/// Bug this prevents: a release asset whose `browser_download_url` starts with the instance's
/// address and climbs out of it, collecting the token.
#[tokio::test]
async fn a_url_the_server_hands_out_has_to_be_on_the_instance() {
    let server = Server::start(&[(
        "/f1/attachments/1",
        307,
        "http://localhost:{port}/bucket/1?signature=ok",
    )]);
    let client = server.client();
    for path in [
        "/f2/steal",
        "/f1/../f2/steal",
        "/f1/%2e%2e/f2/steal",
        r"/f1/..\f2/steal",
        "/f1/..%2ff2/steal",
        "/f10/steal",
    ] {
        let url = server.url(path);
        assert!(client.web_bytes(&url).await.is_err(), "{path}");
        assert!(client.web_json::<serde_json::Value>(&url).await.is_err(), "{path}");
    }
    // Nor by climbing out of the API's own path.
    assert!(client.value(Request::get("/../../../f2/steal")).await.is_err());
    assert!(server.take().is_empty(), "refused before anything is sent");

    // An asset kept in object storage is downloaded, and object storage is told nothing.
    drop(client.web_bytes(&server.url("/f1/attachments/1")).await.expect("downloaded"));
    let seen = server.take();
    assert!(seen[1].line.starts_with("GET /bucket/1?signature=ok"), "{seen:?}");
    assert!(leaks(&seen[1]).is_empty(), "{seen:?}");
}

/// Bug this prevents: a write answered with a 301 or 302 asked for again as a `GET`, whose 200 was
/// reported as the write's success. Forgejo answers one for a renamed repository
/// (`RedirectToRepo`), where the write itself goes on; to anywhere else on the instance, such as a
/// login page a proxy shows, it is not followed.
#[tokio::test]
async fn a_write_is_never_answered_by_a_read() {
    let server = Server::start(&[
        ("/f1/api/v1/repos/o/old/issues", 301, "/f1/api/v1/repos/o/new/issues"),
        ("/f1/api/v1/repos/o/new/issues", 200, "{}"),
        ("/f1/api/v1/walled", 302, "/f1/login?to=walled"),
    ]);
    let post = |path: &str| Request::post(path).json_body(&json!({"title": "t"})).expect("json");
    server.client().value(post("/repos/o/old/issues")).await.expect("made");
    let seen = server.take();
    assert_eq!(seen[1].line, "POST /f1/api/v1/repos/o/new/issues HTTP/1.1");
    assert_eq!((seen.len(), seen[1].body.as_str()), (2, r#"{"title":"t"}"#));

    let e = server.client().empty(post("/walled")).await.expect_err("nothing was made");
    assert!(matches!(e.kind(), ErrorKind::RedirectNotFollowed { write: true, .. }), "{e:?}");
    assert_eq!(server.take().len(), 1);
}

/// Where an instance asked over `http` is over `https` is found out with nothing of the user's, and
/// is nowhere but the same instance. Bug this prevents: a configured header, which an access proxy
/// takes for a password, sent unencrypted by the request that is there to avoid just that.
#[tokio::test]
async fn an_instance_that_moved_to_https_says_so() {
    for (location, https) in [
        ("https://127.0.0.1:{port}/f1/api/v1/version", true),
        ("https://127.0.0.1/f1/api/v1/version", false),
        ("https://127.0.0.1:{port}/f1/login", false),
        ("https://127.0.0.1:{port}/api/v1/version", false),
        ("https://localhost:{port}/f1/api/v1/version", false),
        ("/f1/api/v1/version", false),
    ] {
        let server = Server::start(&[("/f1/api/v1/version", 308, location)]);
        let found = server.client().https_address().await;
        let want = https.then(|| format!("https://127.0.0.1:{}/f1", server.port));
        assert_eq!(found, want, "{location}");
        let seen = server.take();
        assert_eq!(seen.len(), 1);
        assert!(!seen[0].head.contains("authorization"), "{seen:?}");
        let secret = SECRETS.iter().find(|s| seen[0].head.contains(**s));
        assert_eq!(secret, None, "{seen:?}");
    }
}

#[tokio::test]
async fn an_oauth_endpoint_outside_the_instance_is_not_used() {
    let server = Server::start(&[(
        "/f1/.well-known/openid-configuration",
        200,
        r#"{"authorization_endpoint":"http://127.0.0.1:{port}/f1/%2e%2e/f2/authorize",
            "token_endpoint":"http://127.0.0.1:{port}/f1/../f2/token"}"#,
    )]);
    let found = Endpoints::discover(&server.client()).await;
    assert_eq!(found.token, server.url("/f1/login/oauth/access_token"));
    assert_eq!(found.authorize, server.url("/f1/login/oauth/authorize"));
}

/// Bug this prevents: an instance reached by an internal address naming its public one in its
/// `Link` headers, and the token following page two there.
#[tokio::test]
async fn the_next_page_is_asked_for_where_the_token_belongs() {
    use futures::TryStreamExt;
    let transport = forgejo_core::http::FakeTransport::new().on_sequence(
        forgejo_core::http::Method::GET,
        "/f1/api/v1/items",
        ["https://public.example/api/v1/items?page=2&cursor=c", ""]
            .map(|next| {
                let page = forgejo_core::http::transport::Canned::json(200, "[1]");
                match next {
                    "" => page.with_header("link", r#"<https://x>; rel="first""#),
                    next => page.with_header("link", format!(r#"<{next}>; rel="next""#)),
                }
            })
            .to_vec(),
    );
    let transport = Arc::new(transport);
    let client = Client::builder("http://127.0.0.1/f1", Auth::token("the-token"))
        .transport(transport.clone())
        .build()
        .expect("a client");
    let items: Vec<i64> =
        client.items::<i64>(Request::get("/items")).try_collect().await.expect("two");
    assert_eq!(items, [1, 1]);
    let calls = transport.calls();
    let last = calls.last().expect("a call");
    assert_eq!(last.url, "http://127.0.0.1/f1/api/v1/items?page=2&cursor=c");
}
