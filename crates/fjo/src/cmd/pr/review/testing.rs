//! What the tests of writing a review share: pull request 42, its diff, and a pending review.

use std::sync::Arc;

use forgejo_core::http::FakeTransport;
use forgejo_core::http::transport::{Canned, RecordedCall};

use crate::cmd::support::testing;

pub const HEAD: &str = "abc1234000000000000000000000000000000000";
pub const PR: &str = r#"{"number":42,"title":"t","state":"open","head":{"ref":"feature","label":"feature","sha":"abc1234000000000000000000000000000000000"},"base":{"ref":"main","label":"main","sha":"def"},"merge_base":"def0000000000000000000000000000000000000"}"#;
pub const PULL: &str = "/api/v1/repos/o/r/pulls/42";
pub const REVIEWS: &str = "/api/v1/repos/o/r/pulls/42/reviews";

/// A pending review of the caller's.
pub const DRAFT: &str =
    r#"[{"id":9,"state":"PENDING","body":"my notes","comments_count":2,"user":{"login":"me"}}]"#;

/// The answer for the pull request's own ref, at `sha`.
pub fn own_ref(sha: &str) -> Canned {
    Canned::json(200, format!(r#"[{{"ref":"refs/pull/42/head","object":{{"sha":"{sha}"}}}}]"#))
}

pub const OWN_REF: &str = "/api/v1/repos/o/r/git/refs/pull/42/head";

/// Forgejo's answer to a review that is sent: review 10, as asked for and with every comment.
pub fn taken(call: &RecordedCall) -> Canned {
    let sent: serde_json::Value = serde_json::from_str(&call.body_str()).expect("a review");
    let comments = sent["comments"].as_array().map_or(0, Vec::len);
    let review = serde_json::json!({
        "id": 10, "state": sent["event"], "comments_count": comments, "user": {"login": "me"},
    });
    Canned::json(200, review.to_string())
}

/// `README.md` changed, `src/old.rs` renamed and changed, one file added and one deleted.
pub const DIFF: &str = "\
diff --git a/README.md b/README.md
--- a/README.md
+++ b/README.md
@@ -1,3 +1,3 @@
 keep
-old
+new
 end
diff --git a/src/old.rs b/src/new.rs
similarity index 90%
rename from src/old.rs
rename to src/new.rs
--- a/src/old.rs
+++ b/src/new.rs
@@ -9,2 +9,3 @@
 a
+b
 c
diff --git a/added.rs b/added.rs
new file mode 100644
--- /dev/null
+++ b/added.rs
@@ -0,0 +1 @@
+x
diff --git a/gone.rs b/gone.rs
deleted file mode 100644
--- a/gone.rs
+++ /dev/null
@@ -1 +0,0 @@
-x
";

/// `fjo pr review 42 <words>` against `fake`.
pub fn review(words: &[&str], fake: &Arc<FakeTransport>) -> testing::Said {
    let mut argv = vec!["pr", "review", "42", "-R", "o/r"];
    argv.extend_from_slice(words);
    testing::run_both(&argv, fake, testing::checkout)
}
