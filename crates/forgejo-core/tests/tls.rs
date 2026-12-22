//! TLS end to end, hermetic: a rustls server on `127.0.0.1:0`, and forgejo-core's real transport
//! built from a [`Connection`].
//!
//! The certificates are committed test fixtures in `tests/fixtures/tls/`, made once by
//! `tests/fixtures/tls/gen.sh` (an EC test CA, a server certificate for `localhost` and
//! `127.0.0.1`, and a client certificate, all valid for a century). Their keys protect nothing
//! and are used nowhere else.

use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use forgejo_core::config::{HostKey, Insecure, InstanceSettings, MapEnv, PemPath};
use forgejo_core::error::{ErrorKind, Phase};
use forgejo_core::http::multipart::Part;
use forgejo_core::http::{Auth, Body, Client, Connection, ConnectionSpec, Request, Source};
use forgejo_core::types::HttpTimeout;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio_rustls::rustls;
use tokio_rustls::rustls::pki_types::pem::PemObject;
use tokio_rustls::rustls::pki_types::{CertificateDer, PrivateKeyDer};

const FIXTURES: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/tests/fixtures/tls");

fn fixture(name: &str) -> PemPath {
    PemPath::resolve(Path::new(name), Path::new(FIXTURES)).expect("fixture")
}

/// How the test server answers once the handshake is done.
#[derive(Clone, Copy)]
enum Answer {
    /// `200` with a small JSON body at once.
    Json,
    /// The body one byte every 150 ms: 2.55 s in all.
    Dribble,
    /// The head, then nothing.
    Stall,
    /// `302` to this URL: `{port}` is filled in with the redirecting server's own port.
    Redirect(&'static str),
}

/// What a server asks of its clients.
#[derive(Clone, Copy, PartialEq, Eq)]
enum ClientCert {
    NotAsked,
    /// Asked for, and logged as sent or not; a client without one is served all the same.
    Asked,
    Required,
}

/// Each request a server read: its target, and whether a client certificate came with it.
type Log = Arc<std::sync::Mutex<Vec<(String, bool)>>>;

/// Serve HTTPS on a fresh port. A path with `/start` in it is answered with `answer`, and any
/// other as [`Answer::Json`] when that is a redirect.
async fn serve(client: ClientCert, answer: Answer) -> (u16, Log) {
    let provider = Arc::new(rustls::crypto::aws_lc_rs::default_provider());
    let certs: Vec<CertificateDer<'static>> =
        CertificateDer::pem_file_iter(format!("{FIXTURES}/server.pem"))
            .expect("server.pem")
            .collect::<Result<_, _>>()
            .expect("certs");
    let key = PrivateKeyDer::from_pem_file(format!("{FIXTURES}/server.key")).expect("server.key");
    let builder = rustls::ServerConfig::builder_with_provider(provider.clone())
        .with_safe_default_protocol_versions()
        .expect("versions");
    let config = if client != ClientCert::NotAsked {
        let mut roots = rustls::RootCertStore::empty();
        for ca in CertificateDer::pem_file_iter(format!("{FIXTURES}/ca.pem")).expect("ca.pem") {
            roots.add(ca.expect("ca")).expect("root");
        }
        let verifier =
            rustls::server::WebPkiClientVerifier::builder_with_provider(Arc::new(roots), provider);
        let verifier =
            if client == ClientCert::Asked { verifier.allow_unauthenticated() } else { verifier };
        let verifier = verifier.build().expect("verifier");
        builder.with_client_cert_verifier(verifier).with_single_cert(certs, key)
    } else {
        builder.with_no_client_auth().with_single_cert(certs, key)
    }
    .expect("server config");
    let acceptor = tokio_rustls::TlsAcceptor::from(Arc::new(config));
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.expect("bind");
    let port = listener.local_addr().expect("addr").port();
    let log = Log::default();
    let seen = Arc::clone(&log);
    tokio::spawn(async move {
        loop {
            let Ok((tcp, _)) = listener.accept().await else { return };
            let (acceptor, seen) = (acceptor.clone(), Arc::clone(&seen));
            tokio::spawn(async move {
                // Asked in plain HTTP, it sends the request on to itself over TLS.
                let mut first = [0u8; 1];
                if tcp.peek(&mut first).await.unwrap_or(0) == 1 && first[0].is_ascii_alphabetic() {
                    return send_on(tcp, port).await;
                }
                let Ok(mut tls) = acceptor.accept(tcp).await else { return };
                let mut buf = [0u8; 4096];
                let read = tls.read(&mut buf).await.unwrap_or(0);
                let request = String::from_utf8_lossy(&buf[..read]).into_owned();
                let target = request.split_whitespace().nth(1).unwrap_or_default().to_owned();
                let certified = tls.get_ref().1.peer_certificates().is_some();
                seen.lock().expect("log").push((target.clone(), certified));
                if let Answer::Redirect(to) = answer
                    && target.contains("/start")
                {
                    let to = to.replace("{port}", &port.to_string());
                    let head = format!(
                        "HTTP/1.1 302 Found\r\nLocation: {to}\r\nContent-Length: 0\r\n\
                         Connection: close\r\n\r\n"
                    );
                    let _ = tls.write_all(head.as_bytes()).await;
                    let _ = tls.shutdown().await;
                    return;
                }
                let body = br#"{"version":"1.0"}"#;
                let head = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\
                     Connection: close\r\n\r\n",
                    body.len()
                );
                let _ = tls.write_all(head.as_bytes()).await;
                match answer {
                    Answer::Json | Answer::Redirect(_) => {
                        let _ = tls.write_all(body).await;
                    }
                    Answer::Dribble => {
                        for b in body {
                            let _ = tls.write_all(&[*b]).await;
                            let _ = tls.flush().await;
                            tokio::time::sleep(Duration::from_millis(150)).await;
                        }
                    }
                    Answer::Stall => {
                        let _ = tls.flush().await;
                        std::future::pending::<()>().await;
                    }
                }
                let _ = tls.shutdown().await;
            });
        }
    });
    (port, log)
}

/// Answer one plain request with a `307` to the same place over `https`.
async fn send_on(mut tcp: tokio::net::TcpStream, port: u16) {
    let mut buf = [0u8; 4096];
    let read = tcp.read(&mut buf).await.unwrap_or(0);
    let request = String::from_utf8_lossy(&buf[..read]);
    let target = request.split_whitespace().nth(1).unwrap_or_default();
    let head = format!(
        "HTTP/1.1 307 Temporary Redirect\r\nLocation: https://localhost:{port}{target}\r\n\
         Content-Length: 0\r\nConnection: close\r\n\r\n"
    );
    let _ = tcp.write_all(head.as_bytes()).await;
    let _ = tcp.shutdown().await;
}

fn connection(settings: &InstanceSettings, timeout: HttpTimeout) -> Connection {
    let host = HostKey::parse("localhost").expect("host");
    let spec = ConnectionSpec {
        host: Some(&host),
        flag_insecure: false,
        settings: Some(settings),
        timeout,
    };
    Connection::resolve(spec, &MapEnv::new()).expect("connection").0
}

async fn version(port: u16, conn: Connection) -> forgejo_core::Result<serde_json::Value> {
    ask(port, conn, "/version").await
}

async fn ask(port: u16, conn: Connection, at: &str) -> forgejo_core::Result<serde_json::Value> {
    let client = Client::builder(&format!("https://localhost:{port}"), Auth::None)
        .connection(conn)
        .retry(forgejo_core::http::RetryPolicy::none())
        .build()?;
    client.value(Request::get(at)).await
}

#[tokio::test]
async fn an_untrusted_server_fails_without_ca_file_and_works_with_it() {
    let (port, _) = serve(ClientCert::NotAsked, Answer::Json).await;
    let e = version(port, connection(&InstanceSettings::default(), HttpTimeout::NONE))
        .await
        .expect_err("untrusted");
    match e.kind() {
        ErrorKind::Tls { problem, .. } => {
            assert_eq!(*problem, forgejo_core::error::TlsProblem::UntrustedIssuer, "{e:?}");
        }
        other => panic!("{other:?}"),
    }
    let settings = InstanceSettings { ca_file: Some(fixture("ca.pem")), ..Default::default() };
    let v = version(port, connection(&settings, HttpTimeout::NONE)).await.expect("trusted");
    assert_eq!(v["version"], "1.0");
}

/// An instance reached over `http` that answers over `https` is told of with the address to use,
/// path prefix included, and one reached over `https` is not.
#[tokio::test]
async fn an_answer_that_came_over_https_after_all_is_told_of() {
    let (port, log) = serve(ClientCert::NotAsked, Answer::Json).await;
    let settings = InstanceSettings { ca_file: Some(fixture("ca.pem")), ..Default::default() };
    for (scheme, told) in
        [("http", vec![format!("https://localhost:{port}/f1")]), ("https", vec![])]
    {
        let said = Arc::new(std::sync::Mutex::new(Vec::new()));
        let heard = Arc::clone(&said);
        let client = Client::builder(&format!("{scheme}://localhost:{port}/f1"), Auth::None)
            .connection(connection(&settings, HttpTimeout::NONE))
            .on_upgrade(move |root: &str| heard.lock().expect("said").push(root.to_owned()))
            .build()
            .expect("client");
        client.value(Request::get("/version")).await.expect("answered");
        assert_eq!(*said.lock().expect("said"), told, "{scheme}");
    }
    assert_eq!(log.lock().expect("log").len(), 2);
}

#[tokio::test]
async fn a_server_requiring_a_client_cert_fails_without_it_and_works_with_it() {
    let (port, _) = serve(ClientCert::Required, Answer::Json).await;
    let trusted = InstanceSettings { ca_file: Some(fixture("ca.pem")), ..Default::default() };
    let e = version(port, connection(&trusted, HttpTimeout::NONE)).await.expect_err("no cert");
    match e.kind() {
        ErrorKind::Tls { problem, .. } => {
            assert_eq!(*problem, forgejo_core::error::TlsProblem::ClientCertificate, "{e:?}");
        }
        other => panic!("{other:?}"),
    }
    let with_cert = InstanceSettings {
        client_cert: Some(fixture("client.pem")),
        client_key: Some(fixture("client.key")),
        ..trusted
    };
    let v = version(port, connection(&with_cert, HttpTimeout::NONE)).await.expect("with cert");
    assert_eq!(v["version"], "1.0");
}

#[tokio::test]
async fn insecure_skips_verification() {
    let (port, _) = serve(ClientCert::NotAsked, Answer::Json).await;
    let settings = InstanceSettings { insecure: Insecure::SkipVerification, ..Default::default() };
    let v = version(port, connection(&settings, HttpTimeout::NONE)).await.expect("unverified");
    assert_eq!(v["version"], "1.0");
}

#[tokio::test]
async fn read_timeout_cuts_a_stalled_response_but_not_a_slow_steady_one() {
    let trusted = InstanceSettings { ca_file: Some(fixture("ca.pem")), ..Default::default() };
    let timeout = HttpTimeout::after(Duration::from_secs(2));

    let (port, _) = serve(ClientCert::NotAsked, Answer::Dribble).await;
    let v = version(port, connection(&trusted, timeout)).await.expect("steady bytes");
    assert_eq!(v["version"], "1.0");

    let (port, _) = serve(ClientCert::NotAsked, Answer::Stall).await;
    let e = ask(port, connection(&trusted, timeout), "/a file").await.expect_err("stalled");
    let ErrorKind::Timeout { host, after, phase, stalled } = e.kind() else { panic!("{e:?}") };
    assert_eq!(*host, format!("localhost:{port}"), "whatever the path is");
    assert_eq!((*after, *phase, *stalled), (Duration::from_secs(2), Phase::Body, true));
}

/// A plain HTTP server on a fresh port that takes a request's body `per_step` bytes every
/// 16 ms, until `body` of them came, and then answers after `think`; `None` for never.
async fn slow_reader(body: usize, per_step: usize, think: Option<Duration>) -> u16 {
    let socket = tokio::net::TcpSocket::new_v4().expect("socket");
    // So that the body waits in the client rather than in the system's buffers.
    socket.set_recv_buffer_size(128 * 1024).expect("buffer");
    socket.bind("127.0.0.1:0".parse().expect("addr")).expect("bind");
    let listener = socket.listen(8).expect("listen");
    let port = listener.local_addr().expect("addr").port();
    tokio::spawn(async move {
        loop {
            let Ok((mut tcp, _)) = listener.accept().await else { return };
            tokio::spawn(async move {
                let mut buf = vec![0u8; per_step];
                let mut read = 0;
                while read < body {
                    let Ok(n @ 1..) = tcp.read(&mut buf).await else { return };
                    read += n;
                    tokio::time::sleep(Duration::from_millis(16)).await;
                }
                match think {
                    Some(think) => tokio::time::sleep(think).await,
                    None => std::future::pending().await,
                }
                let answer = "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\n\
                              Content-Length: 2\r\n\r\n{}";
                let _ = tcp.write_all(answer.as_bytes()).await;
                let _ = tcp.read(&mut buf).await;
            });
        }
    });
    port
}

/// Bug this prevents: `http_timeout` running from the start of the request, so a large upload
/// over a slow line was cut off while it moved. Every way a body is sent.
#[tokio::test]
async fn an_upload_that_keeps_moving_is_never_a_stall() {
    const SIZE: usize = 24 * 1024 * 1024;
    const LIMIT: Duration = Duration::from_secs(4);
    let part = Part::bytes("attachment", vec![b'x'; SIZE]);
    let raw = Source::Bytes(vec![b'x'; SIZE]);
    let bodies = [
        Request::post("/x").body(Body::Json("x".repeat(SIZE).into())),
        Request::post("/x").body(Body::Multipart(vec![part])),
        Request::post("/x")
            .body(Body::Octets { mime: "application/octet-stream".into(), src: raw }),
    ];
    let uploads = bodies.map(|request| async move {
        let port = slow_reader(SIZE, 64 * 1024, Some(Duration::from_millis(500))).await;
        let client = Client::builder(&format!("http://127.0.0.1:{port}"), Auth::None)
            .connection(connection(&InstanceSettings::default(), HttpTimeout::after(LIMIT)))
            .retry(forgejo_core::http::RetryPolicy::none())
            .build()
            .expect("client");
        let begun = std::time::Instant::now();
        client.value(request).await.expect("it kept moving");
        assert!(begun.elapsed() > LIMIT, "too fast to show anything: {:?}", begun.elapsed());
    });
    futures::future::join_all(uploads).await;
}

/// A server that takes the request and never answers: an error that says it was `http_timeout`,
/// and each further attempt announced, so three limits in a row are not one long silence.
#[tokio::test]
async fn a_silent_server_is_given_up_on_and_each_retry_is_said() {
    let port = slow_reader(1, 4096, None).await;
    let limit = Duration::from_millis(300);
    let said = Arc::new(std::sync::Mutex::new(Vec::new()));
    let sink = Arc::clone(&said);
    let client = Client::builder(&format!("http://127.0.0.1:{port}"), Auth::None)
        .connection(connection(&InstanceSettings::default(), HttpTimeout::after(limit)))
        .on_wait(move |n| sink.lock().expect("said").push((n.attempt, n.reason)))
        .build()
        .expect("client");
    let e = client.value(Request::get("/version")).await.expect_err("never answered");
    let ErrorKind::Timeout { after, phase, stalled, .. } = e.kind() else { panic!("{e:?}") };
    assert_eq!((*after, *phase, *stalled), (limit, Phase::Headers, true));
    let timed_out = forgejo_core::http::retry::RetryReason::TimedOut(limit);
    assert_eq!(*said.lock().expect("said"), [(1, timed_out), (2, timed_out)]);
}

/// Bug this prevents: a connection that never opened (here the TLS handshake is not answered)
/// reported as a request that was sent, so that a write "may have completed", and a `DELETE` sent
/// again had its 404 taken for the first one's success.
#[tokio::test]
async fn a_connection_that_does_not_open_in_time_sent_nothing() {
    let port = slow_reader(1, 1, None).await;
    let limit = Duration::from_millis(300);
    let client = Client::builder(&format!("https://localhost:{port}"), Auth::None)
        .connection(connection(&InstanceSettings::default(), HttpTimeout::after(limit)))
        .retry(forgejo_core::http::RetryPolicy::none())
        .build()
        .expect("client");
    let large = Body::Json("x".repeat(1024 * 1024).into());
    for req in [Request::delete("/x"), Request::post("/x").body(large)] {
        let e = client.value(req).await.expect_err("never opened");
        let ErrorKind::Timeout { phase, stalled, .. } = e.kind() else { panic!("{e:?}") };
        assert_eq!((*phase, *stalled), (Phase::Connect, true));
        assert!(e.never_sent() && !e.may_have_arrived(), "{e:?}");
    }
}

/// An upload the server stops reading: a timeout while sending, not while waiting.
#[tokio::test]
async fn an_upload_that_stops_is_a_timeout_while_sending() {
    let port = slow_reader(1, 4096, None).await;
    let limit = Duration::from_millis(500);
    let client = Client::builder(&format!("http://127.0.0.1:{port}"), Auth::None)
        .connection(connection(&InstanceSettings::default(), HttpTimeout::after(limit)))
        .build()
        .expect("client");
    let body = Body::Json("x".repeat(32 * 1024 * 1024).into());
    let e = client.value(Request::post("/x").body(body)).await.expect_err("never read");
    let ErrorKind::Timeout { phase, .. } = e.kind() else { panic!("{e:?}") };
    assert_eq!(*phase, Phase::Send);
}

/// A download from `https://localhost:{instance}`, which redirects to `location`, with the
/// instance's CA and a client certificate configured.
async fn download_through(location: &'static str) -> forgejo_core::Result<()> {
    let (instance, _) = serve(ClientCert::NotAsked, Answer::Redirect(location)).await;
    let settings = InstanceSettings {
        ca_file: Some(fixture("ca.pem")),
        client_cert: Some(fixture("client.pem")),
        client_key: Some(fixture("client.key")),
        ..Default::default()
    };
    let client = Client::builder(&format!("https://localhost:{instance}"), Auth::token("t"))
        .connection(connection(&settings, HttpTimeout::NONE))
        .retry(forgejo_core::http::RetryPolicy::none())
        .build()?;
    client.bytes(Request::get("/repos/o/r/start/1")).await.map(|_| ())
}

/// Bug this prevents: a download redirected to object storage reached with the instance's
/// client certificate and its private CA, so a server there could ask for and receive the
/// user's identity, and a certificate the private CA issued was trusted for a host the user
/// never configured. The storage host (here signed by that same CA) is reached with the
/// system's roots alone, and its failure is its own, not the instance's settings'.
#[tokio::test]
async fn a_hop_off_the_instance_gets_neither_its_ca_nor_its_client_certificate() {
    let (storage, log) = serve(ClientCert::Asked, Answer::Json).await;
    let location: &'static str = Box::leak(
        format!("https://127.0.0.1:{storage}/bucket/asset?X-Amz-Signature=s3cret").into(),
    );
    let e = download_through(location).await.expect_err("storage is not trusted");
    let ErrorKind::TlsElsewhere { host, cause, problem } = e.kind() else {
        panic!("{:?}", e.kind())
    };
    assert_eq!(host, &format!("127.0.0.1:{storage}"));
    assert_eq!(*problem, forgejo_core::error::TlsProblem::UntrustedIssuer, "{e:?}");
    assert!(!cause.contains("s3cret"), "a presigned URL's signature in the error: {cause}");
    assert!(log.lock().expect("log").is_empty(), "nothing got through");
}

fn with_cert(insecure: Insecure) -> InstanceSettings {
    InstanceSettings {
        ca_file: Some(fixture("ca.pem")),
        client_cert: Some(fixture("client.pem")),
        client_key: Some(fixture("client.key")),
        insecure,
        ..Default::default()
    }
}

/// Bug this prevents: "off the instance" read as "off the host" for the client certificate, so
/// that another application under the same host name, at another path, was shown the user's
/// identity. The chain coming back does not get it back either.
#[tokio::test]
async fn another_path_on_the_same_host_is_not_shown_the_client_certificate() {
    for (location, shown) in [("/f1/next", true), ("/f2/next", false)] {
        let (port, log) = serve(ClientCert::Asked, Answer::Redirect(location)).await;
        // Checks off, so that the instance's own CA is not what keeps the other hop out.
        let conn = connection(&with_cert(Insecure::SkipVerification), HttpTimeout::NONE);
        let client = Client::builder(&format!("https://localhost:{port}/f1"), Auth::token("t"))
            .connection(conn)
            .retry(forgejo_core::http::RetryPolicy::none())
            .build()
            .expect("client");
        let _ = client.bytes(Request::get("/start")).await.expect("followed");
        let log = log.lock().expect("log").clone();
        let want = [("/f1/api/v1/start".to_owned(), true), (location.to_owned(), shown)];
        assert_eq!(log, want, "{location}");
    }
}

/// Bug this prevents: an asset that is a link to somewhere else downloaded over the instance's
/// own connection: its private CA vouching for that host, its client certificate shown there.
#[tokio::test]
async fn an_external_download_gets_nothing_of_the_instances() {
    let (elsewhere, log) = serve(ClientCert::Asked, Answer::Json).await;
    for insecure in [Insecure::Verify, Insecure::SkipVerification] {
        let client = Client::builder("https://git.example.org", Auth::token("t"))
            .connection(connection(&with_cert(insecure), HttpTimeout::NONE))
            .retry(forgejo_core::http::RetryPolicy::none())
            .build()
            .expect("client");
        let url = format!("https://localhost:{elsewhere}/asset");
        let Err(e) = client.external_bytes(&url).await else { panic!("trusted: {insecure}") };
        assert!(matches!(e.kind(), ErrorKind::TlsElsewhere { .. }), "{:?}", e.kind());
    }
    assert!(log.lock().expect("log").is_empty(), "nothing got through");
}
