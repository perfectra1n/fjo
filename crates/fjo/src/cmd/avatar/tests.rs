use std::sync::Arc;

use forgejo_core::http::FakeTransport;
use forgejo_core::http::transport::Canned;

use super::*;
use crate::cmd::support::testing as t;

/// The signature and header of a PNG that says it is `w` by `h`; nothing here decodes one.
fn png(w: u32, h: u32) -> Vec<u8> {
    let mut png = b"\x89PNG\r\n\x1a\n\0\0\0\rIHDR".to_vec();
    png.extend(w.to_be_bytes());
    png.extend(h.to_be_bytes());
    png
}

fn saved(bytes: &[u8]) -> (tempfile::TempDir, String) {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("face");
    std::fs::write(&path, bytes).unwrap();
    let name = path.display().to_string();
    (dir, name)
}

const ROUTES: [(&[&str], &[&str], &str); 5] = [
    (&["repo", "avatar"], &[], "/api/v1/repos/o/r/avatar"),
    (&["repo", "avatar"], &["-R", "x/y"], "/api/v1/repos/x/y/avatar"),
    (&["org", "avatar"], &["acme"], "/api/v1/orgs/acme/avatar"),
    (&["user", "avatar"], &[], "/api/v1/user/avatar"),
    (&["user", "avatar"], &["--sudo", "ada"], "/api/v1/user/avatar"),
];

fn everywhere(method: &str, reply: &Canned) -> Arc<FakeTransport> {
    let on = |fake, (_, _, path): &(_, _, &str)| t::on(fake, method, path, reply.clone());
    Arc::new(ROUTES.iter().fold(t::transport(), on))
}

/// The file's bytes, as base64, on the route of what was named and on no other.
#[test]
fn set_sends_the_bytes_of_the_file_to_the_owner_named() {
    let bytes = [png(1, 1), vec![0, 0xff, 0xfe]].concat();
    let (_dir, file) = saved(&bytes);
    for (group, whose, path) in ROUTES {
        let fake = everywhere("POST", &t::empty());
        let argv = [group, &["set"], whose, &[&file]].concat();
        let said = t::run_both(&argv, &fake, t::checkout);
        said.result.unwrap_or_else(|e| panic!("{argv:?}: {e}"));
        assert_eq!(t::requests(&fake), [format!("POST {path}")], "{argv:?}");
        let sent = t::body(&fake, "POST", path);
        assert_eq!(sent, serde_json::json!({ "image": base64::encode(&bytes) }));
    }
}

/// Bug this prevents: a file Forgejo cannot use sent all the same, for a `500` that says nothing.
#[test]
fn what_is_no_image_is_refused_before_any_request() {
    for (bytes, says) in [
        (&b""[..], "is empty"),
        (b"<svg xmlns='http://www.w3.org/2000/svg'/>", "is not a PNG, JPEG, GIF or WebP image"),
        (b"RIFF\0\0\0\0WAVE", "is not a PNG"),
        (b"\x89PNG", "is not a PNG"),
    ] {
        let (_dir, file) = saved(bytes);
        for (group, whose, _) in ROUTES {
            let fake = everywhere("POST", &t::empty());
            let argv = [group, &["set"], whose, &[&file]].concat();
            let e = t::run_captured(&argv, Arc::clone(&fake), t::checkout).0.unwrap_err();
            assert_eq!(e.exit_code(), 2, "{e}");
            assert!(e.to_string().contains(says), "{e}");
            assert_eq!(fake.call_count(), 0);
        }
    }
}

/// Bug this prevents: Forgejo's `500` for an image that is too large read as a broken server.
#[test]
fn a_500_says_what_forgejo_does_not() {
    let failed = Canned::json(500, r#"{"message":"","url":"https://forge.test/api/swagger"}"#);
    for (image, says) in [
        (png(5000, 3000), "this image is 5000x3000 pixels"),
        (png(4096, 4096), "animated WebP of 256 KiB or more"),
    ] {
        let (_dir, file) = saved(&image);
        let fake = everywhere("POST", &failed);
        let argv = ["org", "avatar", "set", "acme", &file];
        let e = t::run_captured(&argv, fake, t::checkout).0.unwrap_err();
        assert!(e.ctx.hint.as_deref().unwrap_or_default().contains(says), "{e:?}");
    }
    // Any other failure keeps its own explanation.
    let (_dir, file) = saved(&png(5000, 5000));
    let fake =
        everywhere("POST", &Canned::json(403, r#"{"message":"Must be an organization owner"}"#));
    let e = t::run_captured(&["org", "avatar", "set", "acme", &file], fake, t::checkout);
    assert!(!format!("{:?}", e.0.unwrap_err()).contains("5000x5000"));
}

#[test]
fn a_size_is_read_from_each_kind_of_header() {
    let jpeg = b"\xff\xd8\xff\xe0\0\x04ab\xff\xc4\0\x03a\xff\xc2\0\x0b\x08\x01\x02\x03\x04";
    let webp = b"RIFF\0\0\0\0WEBPVP8X\0\0\0\0\0\0\0\0\x01\x02\0\x03\x04\0";
    for (bytes, format, size) in [
        (&png(5000, 7)[..], Format::Png, Some((5000, 7))),
        (b"GIF89a\x01\x02\x03\x04", Format::Gif, Some((0x201, 0x403))),
        (jpeg, Format::Jpeg, Some((0x304, 0x102))),
        (webp, Format::Webp, Some((0x202, 0x404))),
        (b"RIFF\0\0\0\0WEBPVP8 ", Format::Webp, None),
        (&png(5000, 7)[..20], Format::Png, None),
        (&jpeg[..12], Format::Jpeg, None),
        (b"\xff\xd8\xff\xda\0\0\0\0\0\0", Format::Jpeg, None),
    ] {
        assert_eq!(Format::of(bytes), Some(format));
        assert_eq!(format.size(bytes), size, "{format:?}");
    }
}

/// `remove` asks, sends one request, and claims no more than what Forgejo's answer means.
#[test]
fn remove_asks_and_takes_the_avatar_of_the_owner_named() {
    for (group, whose, path) in ROUTES {
        let fake = everywhere("DELETE", &t::empty());
        let argv = [group, &["remove"], whose].concat();
        let e = t::run_captured(&argv, Arc::clone(&fake), t::checkout).0.unwrap_err();
        assert!(e.to_string().contains("--yes"), "{e}");
        assert_eq!(fake.call_count(), 0);
        let argv = [&argv[..], &["--yes"]].concat();
        t::run_captured(&argv, Arc::clone(&fake), t::checkout).0.unwrap();
        assert_eq!(t::requests(&fake), [format!("DELETE {path}")]);
    }
}

#[test]
fn an_avatar_is_named_by_its_owner() {
    let slug = RepoSlug::new("o", "r");
    for (of, named) in [
        (Of::Repo(&slug), "the avatar of o/r"),
        (Of::Org("acme"), "the avatar of acme"),
        (Of::User(Some("ada")), "the avatar of ada"),
        (Of::User(None), "your avatar"),
    ] {
        assert_eq!(of.avatar(), named);
    }
}
