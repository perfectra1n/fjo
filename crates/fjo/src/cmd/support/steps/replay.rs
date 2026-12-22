//! The commands a partly done report prints, run.
//!
//! Each command line runs against a server and a checkout that keep what they are sent, once
//! without a failure and then once for each request and git step it makes, with that one refused.
//! Whatever the report then says to run is run. Afterwards the server and the checkout must be as
//! the run without a failure left them, and must have been sent the same writes, each once.

use std::cell::{Cell, RefCell};
use std::path::Path;
use std::rc::Rc;
use std::sync::{Arc, Mutex};

use forgejo_core::context::git::{FakeGit, GitOutput};
use forgejo_core::error::{Error, ErrorKind};
use forgejo_core::http::FakeTransport;
use forgejo_core::http::transport::{Canned, RecordedCall};
use serde_json::{Value, json};

use crate::cmd::support::testing;

const NO: &str = r#"{"message":"not allowed"}"#;

/// The instance: `o/r` with an issue 5, a pull request 6, a release `v1`, a run 7 with two failed
/// jobs, and a board, and a closed board of `o` itself, all in one JSON document.
struct Forge {
    state: Value,
    /// Every write that went through, git's among them.
    writes: Vec<String>,
    /// How many requests and git steps there have been, and which of them is refused.
    asked: usize,
    refused: Option<usize>,
}

impl Forge {
    fn new(refused: Option<usize>) -> Self {
        let label = |id: i64, name: &str| json!({"id": id, "name": name, "color": "ff0000"});
        let state = json!({
            "issues": {"5": issue(5, &[label(1, "bug"), label(2, "to do")]), "6": issue(6, &[]),
                "7": issue(7, &[]), "8": issue(8, &[])},
            // `[a, b]`: issue a waits for issue b.
            "waits": [["5", "8"]],
            "labels": {"o/r": [label(1, "bug"), label(2, "to do"), label(3, "new")],
                       "x/y": [label(1, "bug"), label(2, "a b"), label(3, "c")]},
            "comments": [],
            // `[on, file]`: the number of an issue, or `comments` for the one comment there is.
            "files": [["5", {"id": 1, "name": "Cargo.toml"}], ["5", {"id": 2, "name": "b"}]],
            "pull": {"id": 60, "number": 6, "title": "T", "state": "open",
                "html_url": "https://forge.test/o/r/pulls/6",
                "milestone": {"id": 4, "title": "1.0"},
                "head": side("fix/a"), "base": side("main"), "requested_reviewers": []},
            "branches": ["main", "fix/a"],
            "reviewers": [],
            "resolved": [],
            "releases": [{"id": 7, "tag_name": "v1", "assets": [{"id": 1, "name": "Cargo.toml"}]}],
            "tags": ["v1"],
            "topics": ["old"],
            "synced": [],
            "users": {},
            "repos": [],
            "jobs": {"11": job(11, 7), "12": job(12, 7), "13": job(13, 8)},
            "threads": {"1": "unread", "2": "unread", "3": "unread"},
            "board": {"on": [], "todo": []},
            "owned": {"title": "Q1", "closed": true},
        });
        Self { state, writes: Vec::new(), asked: 0, refused }
    }

    /// Whether this one is refused.
    fn refuses(&mut self) -> bool {
        self.asked += 1;
        self.refused == Some(self.asked - 1)
    }

    fn answer(&mut self, call: &RecordedCall) -> Canned {
        let web = !call.path.starts_with("/api/");
        if self.refuses() {
            // Forgejo refuses to delete a branch by a rule that no other command gets round, so
            // what stops this one is a failure.
            let branch = call.method.as_str() == "DELETE" && call.path.contains("/branches/");
            let status = if branch { 500 } else { 403 };
            return if web { Canned::html(400, "<p>no</p>") } else { Canned::json(status, NO) };
        }
        let method = call.method.to_string();
        let body = call.body_str();
        let sent: Value = serde_json::from_str(&body).unwrap_or(Value::Null);
        let path = call.path.trim_start_matches("/api/v1/").trim_start_matches('/');
        let parts: Vec<&str> = path.split('/').collect();
        let reply = self.route(&method, &parts, &sent, call);
        let Some((status, reply)) = reply else {
            panic!("the server has nothing at {method} {} ({body})", call.path)
        };
        if method != "GET" && status < 400 {
            let body = if call.body.is_some() { body } else { "a file".to_owned() };
            // An empty list asks for nothing, so it is the same request without it.
            let body = body.replace(",\"team_reviewers\":[]", "");
            let query = if call.query.is_empty() { "" } else { "?" };
            self.writes.push(format!("{method} {}{query}{} {body}", call.path, call.query));
        }
        let link = "<https://forge.test/x?page=1>; rel=\"first\"";
        match reply {
            Value::String(to) if status == 303 => Canned::new(status).with_header("location", to),
            Value::String(page) => Canned::html(status, page),
            Value::Null => Canned::json(status, ""),
            other => Canned::json(status, other.to_string()).with_header("link", link),
        }
    }

    fn route(
        &mut self,
        method: &str,
        parts: &[&str],
        sent: &Value,
        call: &RecordedCall,
    ) -> Option<(u16, Value)> {
        let s = &mut self.state;
        let ok = |v: &Value| Some((200, v.clone()));
        let gone = Some((404, json!({"message": "not there"})));
        let done = Some((204, Value::Null));
        Some(match (method, parts) {
            ("GET", ["user"]) => (200, json!({"id": 1, "login": "ann"})),
            ("GET", ["repos", owner, name]) => (200, repo(owner, name)),

            ("GET", ["repos", "o", "r", "issues"]) => {
                (200, json!([{"id": 10, "number": 1, "created_at": "2026-01-02T03:04:05Z"}]))
            }
            ("GET", ["repos", "o", "r", "issues", "comments", "1"]) => {
                // On the issue that was commented on last.
                let last = s["comments"].as_array()?.last();
                let on = last.and_then(|c| c[0].as_str()).unwrap_or("5");
                let url = format!("https://forge.test/o/r/issues/{on}");
                (200, json!({"id": 1, "body": "B", "issue_url": url}))
            }
            ("PATCH", ["repos", "o", "r", "issues", "comments", "1"]) => {
                push(&mut s["comments"], json!(["5", sent["body"], "edited"]));
                (200, json!({"id": 1}))
            }
            (_, ["repos", "o", "r", "issues", on, rest @ ..]) if rest.contains(&"assets") => {
                return attachments(&mut s["files"], method, on, rest.last()?, call);
            }

            (_, ["repos", "o", "r", "issues", rest @ ..]) => {
                return issues(s, method, rest, sent);
            }

            ("GET", ["repos", owner, name, "labels"]) => {
                return ok(&s["labels"][format!("{owner}/{name}")]);
            }
            ("POST", ["repos", "o", "r", "labels"]) => {
                let labels = &mut s["labels"]["o/r"];
                let mut label = sent.clone();
                label["id"] = json!(10 + labels.as_array()?.len());
                push(labels, label.clone());
                (201, label)
            }
            ("PATCH", ["repos", "o", "r", "labels", id]) => {
                let labels = s["labels"]["o/r"].as_array_mut()?;
                let label = labels.iter_mut().find(|l| is_id(&l["id"], id))?;
                for (key, value) in sent.as_object()? {
                    label[key] = value.clone();
                }
                (200, label.clone())
            }

            ("GET", ["repos", "o", "r", "pulls"]) => {
                let open = (s["pull"]["state"] == "open").then(|| s["pull"].clone());
                (200, open.into_iter().collect())
            }
            ("GET", ["repos", "o", "r", "pulls", "6"]) => return ok(&s["pull"]),
            ("PATCH", ["repos", "o", "r", "pulls", "6"]) => {
                for (key, value) in sent.as_object()? {
                    s["pull"][key] = value.clone();
                }
                (201, s["pull"].clone())
            }
            ("POST", ["repos", "o", "r", "pulls"]) => {
                push(&mut s["repos"], json!({"pull": sent["title"]}));
                (201, s["pull"].clone())
            }
            ("POST", ["repos", "o", "r", "pulls", "6", "requested_reviewers"]) => {
                push(&mut s["reviewers"], sent["reviewers"].clone());
                for login in sent["reviewers"].as_array().into_iter().flatten() {
                    push(&mut s["pull"]["requested_reviewers"], json!({"login": login}));
                }
                (201, json!([]))
            }
            ("GET", ["repos", "o", "r", "pulls", "6", "reviews"]) => {
                let asked = s["pull"]["requested_reviewers"].as_array().into_iter().flatten();
                let asked = asked.map(|u| json!({"id": 1, "state": "REQUEST_REVIEW", "user": u}));
                let review = json!({"id": 9, "state": "COMMENT", "comments_count": 2});
                (200, std::iter::once(review).chain(asked).collect())
            }
            ("GET", ["repos", "o", "r", "pulls", "6", "reviews", "9", "comments"]) => {
                let thread = |id: i64, path: &str| json!({"id": id, "pull_request_review_id": 9, "path": path, "position": id});
                (200, json!([thread(123, "a.rs"), thread(130, "b.rs")]))
            }
            ("POST", ["repos", "o", "r", "pulls", "6", "reviews", "9", "comments"]) => {
                push(&mut s["comments"], json!(["6", sent["body"]]));
                (
                    201,
                    json!({"id": 124, "html_url": "https://forge.test/o/r/pulls/6#issuecomment-124"}),
                )
            }
            ("POST", ["o", "r", "issues", "resolve_conversation"]) => {
                push(&mut s["resolved"], json!(call.body_str()));
                (200, json!("<p>ok</p>"))
            }
            ("DELETE", ["repos", "o", "r", kind @ ("branches" | "tags"), name]) => {
                let name = name.replace("%2F", "/");
                return match take(&mut s[*kind], |b| *b == name) {
                    true => done,
                    // Forgejo's answer for a branch that is not there.
                    false if *kind == "branches" => Some((500, json!({"message": "not exist"}))),
                    false => gone,
                };
            }
            ("GET", ["repos", "o", "r", "branches", name]) => {
                let name = name.replace("%2F", "/");
                let there = s["branches"].as_array()?.iter().any(|b| *b == name);
                return if there { Some((200, json!({"name": name}))) } else { gone };
            }

            ("GET", ["repos", "o", "r", "git", "refs", "pull", "6", "head"]) => {
                (200, json!([{"ref": "refs/pull/6/head", "object": {"sha": SHA}}]))
            }
            ("GET", ["repos", "o", "r", "git", "refs", "tags"]) => {
                let tags = s["tags"].as_array()?.iter();
                let refs =
                    tags.filter_map(|t| Some(json!({"ref": format!("refs/tags/{}", t.as_str()?)})));
                (200, refs.collect())
            }
            ("GET", ["repos", "o", "r", "releases"]) => (200, s["releases"].clone()),
            ("GET", ["repos", "o", "r", "tags", name]) => {
                let there = s["tags"].as_array()?.iter().any(|t| *t == *name);
                return if there { Some((200, json!({"name": name}))) } else { gone };
            }
            ("GET", ["repos", "o", "r", "releases", "tags", tag]) => {
                let mut releases = s["releases"].as_array()?.iter();
                return match releases.find(|r| r["tag_name"] == *tag) {
                    Some(release) => ok(release),
                    None => gone,
                };
            }
            ("POST", ["repos", "o", "r", "releases"]) => {
                let tag = &sent["tag_name"];
                let release = json!({"id": 8, "tag_name": tag, "assets": [],
                    "html_url": format!("https://forge.test/o/r/releases/tag/{}", tag.as_str()?)});
                push(&mut s["releases"], release.clone());
                (201, release)
            }
            ("DELETE", ["repos", "o", "r", "releases", id]) => {
                return if take(&mut s["releases"], |r| is_id(&r["id"], id)) { done } else { gone };
            }
            (_, ["repos", "o", "r", "releases", id, rest @ ..]) => {
                let releases = s["releases"].as_array_mut()?;
                let release = releases.iter_mut().find(|r| is_id(&r["id"], id))?;
                match (method, rest) {
                    ("GET", []) => return ok(release),
                    ("POST", ["assets"]) => {
                        let id = 20 + call.query.len();
                        let asset = json!({"id": id, "name": call.query_param("name")?});
                        push(&mut release["assets"], asset.clone());
                        (201, asset)
                    }
                    ("PATCH", ["assets", id]) => {
                        let assets = release["assets"].as_array_mut()?;
                        let asset = assets.iter_mut().find(|a| is_id(&a["id"], id))?;
                        asset["name"] = sent["name"].clone();
                        (201, asset.clone())
                    }
                    ("DELETE", ["assets", id]) => {
                        return if take(&mut release["assets"], |a| is_id(&a["id"], id)) {
                            done
                        } else {
                            gone
                        };
                    }
                    _ => return None,
                }
            }

            ("GET", ["repos", "o", "r", "topics"]) => (200, json!({"topics": s["topics"]})),
            ("PUT", ["repos", "o", "r", "topics"]) => {
                s["topics"] = sent["topics"].clone();
                return done;
            }
            ("PUT", ["repos", "o", "r", "topics", topic]) => {
                push(&mut s["topics"], json!(topic));
                return done;
            }
            ("DELETE", ["repos", "o", "r", "topics", topic]) => {
                return if take(&mut s["topics"], |t| t == topic) { done } else { gone };
            }
            ("GET", ["repos", "o", "r", "push_mirrors"]) => (200, json!([{"remote_name": "m"}])),
            ("POST", ["repos", "o", "r", sync @ ("mirror-sync" | "push_mirrors-sync")]) => {
                push(&mut s["synced"], json!(sync));
                (200, Value::Null)
            }
            ("POST", ["admin", "users"]) => {
                let login = sent["username"].as_str()?;
                s["users"][login] = json!({"admin": false});
                (201, json!({"login": login}))
            }
            ("GET", ["users", login]) => (200, json!({"id": 3, "login": login})),
            ("PATCH", ["admin", "users", login]) => {
                s["users"][*login]["admin"] = sent["admin"].clone();
                (200, json!({"login": login}))
            }
            ("POST", ["user", "repos"]) => {
                push(&mut s["repos"], sent["name"].clone());
                (201, repo("o", "r"))
            }
            ("GET", ["orgs", "acme", "teams"]) => (200, json!([{"id": 5, "name": "Dev Team"}])),
            ("POST", ["orgs", org, "repos"]) => {
                let name = sent["name"].as_str()?;
                push(&mut s["repos"], json!(format!("{org}/{name}")));
                (201, repo(org, name))
            }
            ("PUT", ["repos", owner, name, "teams", team]) => {
                push(&mut s["repos"], json!({"team": team, "of": format!("{owner}/{name}")}));
                return done;
            }
            ("POST", ["repos", "t", "base", "generate"]) => {
                let (owner, name) = (sent["owner"].as_str()?, sent["name"].as_str()?);
                push(&mut s["repos"], json!(format!("{owner}/{name}")));
                (201, repo(owner, name))
            }
            ("PATCH", ["repos", owner, name]) => {
                push(&mut s["repos"], json!({"edit": sent, "of": format!("{owner}/{name}")}));
                (200, repo(owner, name))
            }
            ("POST", ["repos", "o", "r", "forks"]) => {
                if s["repos"].as_array()?.iter().any(|r| r == "me/r") {
                    return Some((409, json!({"message": "already exists"})));
                }
                push(&mut s["repos"], json!("me/r"));
                (202, repo("me", "r"))
            }

            ("GET", ["repos", "o", "r", "commits", ..]) => (200, json!({"sha": SHA})),
            ("GET", ["repos", "o", "r", "actions", "runs"]) => {
                (200, json!({"total_count": 2, "workflow_runs": [run(s, 7), run(s, 8)]}))
            }
            ("GET", ["repos", "o", "r", "actions", "runs", id]) => (200, run(s, id.parse().ok()?)),
            ("GET", ["repos", "o", "r", "actions", "runs", id, "jobs"]) => {
                let jobs = s["jobs"].as_object()?.values();
                (200, jobs.filter(|j| is_id(&j["run_id"], id)).cloned().collect())
            }
            ("GET", ["repos", "o", "r", "actions", "jobs", id]) => return ok(&s["jobs"][*id]),
            ("POST", ["repos", "o", "r", "actions", "jobs", id, "rerun"]) => {
                s["jobs"][*id]["status"] = json!("waiting");
                s["jobs"][*id]["attempt"] = json!(2);
                (201, Value::Null)
            }
            ("PATCH", ["notifications", "threads", id]) => {
                s["threads"][*id] = json!(call.query_param("to-status")?);
                (205, json!({"id": id.parse::<i64>().ok()?}))
            }

            ("GET", ["o", "r", "projects"]) => {
                let link = r#"<div class="milestone-list"><li class="milestone-card"><a class="muted tw-break-anywhere" href="/o/r/projects/1">Board</a></li></div>"#;
                (200, json!(link))
            }
            ("GET", ["o", "r", "projects", "1"]) => {
                let page = r#"<h2 class="tw-mb-0 tw-flex-1 tw-break-anywhere">Board</h2><div class="project-column" data-id="3" data-sorting="0"><p class="project-column-title-label">To do</p></div>"#;
                (200, json!(page))
            }
            ("GET", ["o", "r", "issues", _]) => (200, json!(r#"<div data-issue-id="50"></div>"#)),
            ("POST", ["o", "r", "issues", "projects"]) => {
                push(&mut s["board"]["on"], json!(call.body_str()));
                (200, json!("<p>ok</p>"))
            }
            ("POST", ["o", "r", "projects", "1", "3", "move"]) => {
                push(&mut s["board"]["todo"], sent.clone());
                (200, json!("<p>ok</p>"))
            }
            ("GET", ["o", "-", "projects"]) => {
                let (title, closed) = (s["owned"]["title"].as_str()?, s["owned"]["closed"] == true);
                let asked = call.query_param("state")? == "closed";
                let offers = if closed { "open" } else { "close" };
                let row = format!(
                    r#"<li class="milestone-card">
                    <a class="muted tw-break-anywhere" href="/o/-/projects/2">{title}</a>
                    <a href data-url="/o/-/projects/2/{offers}"></a></li>"#
                );
                let row = if asked == closed { row.as_str() } else { "" };
                (200, json!(format!(r#"<div class="milestone-list">{row}</div>"#)))
            }
            ("GET", ["o", "-", "projects", "2", "edit"]) => {
                let title = s["owned"]["title"].as_str()?;
                let page = format!(
                    r#"<input name="title" value="{title}"><textarea name="content">d</textarea>
                    <input type="hidden" name="card_type" value="text_only">"#
                );
                (200, json!(page))
            }
            ("POST", ["o", "-", "projects", "2", "edit"]) => {
                let body = call.body_str();
                let title = body.split('&').find_map(|field| field.strip_prefix("title="))?;
                s["owned"] = json!({"title": title, "closed": false});
                (303, json!("/o/-/projects"))
            }
            ("POST", ["o", "-", "projects", "2", "close"]) => {
                s["owned"]["closed"] = json!(true);
                (200, json!("<p>ok</p>"))
            }
            // Most of it is not here: what the server says of itself, a label of a team.
            ("GET", _) => return gone,
            _ => return None,
        })
    }
}

const SHA: &str = "0123456789abcdef0123456789abcdef01234567";

fn issue(number: i64, labels: &[Value]) -> Value {
    json!({"id": number * 10, "number": number, "title": "T", "body": "B", "state": "open",
        "pin_order": 0, "assignees": [], "labels": labels})
}

fn side(branch: &str) -> Value {
    json!({"ref": branch, "sha": SHA,
        "repo": {"full_name": "o/r", "name": "r", "owner": {"login": "o"}}})
}

fn job(id: i64, run: i64) -> Value {
    json!({"id": id, "run_id": run, "name": format!("job-{id}"), "status": "failure", "attempt": 1})
}

/// A run, which is as far as its jobs are: one with a job waiting again has failed no longer.
fn run(s: &Value, id: i64) -> Value {
    let jobs = s["jobs"].as_object().into_iter().flat_map(|jobs| jobs.values());
    let mut its = jobs.filter(|j| j["run_id"] == id);
    let status = if its.any(|j| j["status"] == "waiting") { "waiting" } else { "failure" };
    json!({"id": id, "index_in_repo": id, "status": status, "commit_sha": SHA,
        "workflow_id": format!("w{id}.yml")})
}

fn repo(owner: &str, name: &str) -> Value {
    let at = format!("https://forge.test/{owner}/{name}");
    let mut repo = json!({"id": 9, "name": name, "full_name": format!("{owner}/{name}"),
        "created_at": "2026-01-02T03:04:05Z",
        "html_url": at, "clone_url": format!("{at}.git"), "mirror": true,
        "owner": {"login": owner}});
    if owner == "me" {
        repo["fork"] = json!(true);
        repo["parent"] = self::repo("o", name);
    }
    repo
}

/// The files of issue or comment `on`; the last part of the path is one's id.
fn attachments(
    files: &mut Value,
    method: &str,
    on: &str,
    id: &str,
    call: &RecordedCall,
) -> Option<(u16, Value)> {
    Some(match method {
        "GET" => {
            let there = files.as_array()?.iter().filter(|f| f[0] == *on);
            (200, there.map(|f| f[1].clone()).collect())
        }
        "POST" => {
            let id = 20 + call.query.len();
            let file = json!({"id": id, "name": call.query_param("name")?});
            push(files, json!([on, file]));
            files.as_array_mut()?.sort_by_key(Value::to_string);
            (201, file)
        }
        _ if take(files, |f| f[0] == *on && is_id(&f[1]["id"], id)) => (204, Value::Null),
        _ => (404, json!({"message": "not there"})),
    })
}

/// The routes below `repos/o/r/issues`.
fn issues(s: &mut Value, method: &str, parts: &[&str], sent: &Value) -> Option<(u16, Value)> {
    let ok = |v: &Value| Some((200, v.clone()));
    let gone = Some((404, json!({"message": "not there"})));
    let done = Some((204, Value::Null));
    Some(match (method, parts) {
        // #4 is pinned beside whichever the world has.
        ("GET", ["pinned"]) => {
            let all = s["issues"].as_object()?.values();
            let more = all.filter(|issue| issue["pin_order"].as_i64() > Some(0)).cloned();
            (200, std::iter::once(json!({"number": 4})).chain(more).collect())
        }
        ("GET", [n]) => return ok(&s["issues"][*n]),
        ("PATCH", [n]) => {
            let issue = &mut s["issues"][*n];
            for (key, value) in sent.as_object()? {
                issue[key] = match key.as_str() {
                    "assignees" => value.as_array()?.iter().map(|u| json!({"login": u})).collect(),
                    "milestone" if *value == 0 => Value::Null,
                    _ => value.clone(),
                };
            }
            let issue = issue.clone();
            if *n == "6" && sent["milestone"] == 0 {
                s["pull"]["milestone"] = Value::Null;
            }
            (201, issue)
        }
        ("POST", []) => {
            let mut made = issue(9, &[]);
            made["title"] = sent["title"].clone();
            s["issues"]["9"] = made.clone();
            (201, made)
        }
        (_, [n, side @ ("dependencies" | "blocks")]) => {
            return dependencies(s, method, (n, side), sent);
        }
        ("POST", [n, "comments"]) => {
            push(&mut s["comments"], json!([n, sent["body"]]));
            (201, json!({"id": 1}))
        }
        ("POST", [n, "labels"]) => {
            let known = s["labels"]["o/r"].as_array()?.clone();
            for id in sent["labels"].as_array()? {
                let label = known.iter().find(|l| l["id"] == *id)?;
                push(&mut s["issues"][*n]["labels"], label.clone());
            }
            return ok(&s["issues"][*n]["labels"]);
        }
        // By name, as Forgejo reads it before it takes it for an id.
        ("DELETE", [n, "labels", name]) => {
            let name = name.replace("%20", " ");
            return if take(&mut s["issues"][*n]["labels"], |l| l["name"] == *name) {
                done
            } else {
                gone
            };
        }
        ("POST", [n, "pin"]) => {
            if s["issues"][*n]["pin_order"] != 0 {
                return Some((400, json!({"message": "already pinned"})));
            }
            s["issues"][*n]["pin_order"] = json!(1);
            return done;
        }
        ("DELETE", [n, "pin"]) => {
            s["issues"][*n]["pin_order"] = json!(0);
            return done;
        }
        ("PATCH", [n, "pin", at]) => {
            s["issues"][*n]["pin_order"] = json!(at.parse::<i64>().ok()?);
            return done;
        }
        ("PUT", [n, "lock"]) => {
            if s["issues"][*n]["is_locked"] == true {
                return Some((409, Value::Null));
            }
            s["issues"][*n]["is_locked"] = json!(true);
            return done;
        }
        _ => return None,
    })
}

/// What issue `n` waits for (`dependencies`) or holds up (`blocks`).
fn dependencies(
    s: &mut Value,
    method: &str,
    (n, side): (&str, &str),
    sent: &Value,
) -> Option<(u16, Value)> {
    let pair = |a: &str, b: &str| match side {
        "dependencies" => json!([a, b]),
        _ => json!([b, a]),
    };
    let waits = s["waits"].as_array()?;
    if method == "GET" {
        let issues = s["issues"].as_object()?.iter();
        let there = issues.filter(|(other, _)| waits.contains(&pair(n, other)));
        return Some((200, there.map(|(_, i)| i.clone()).collect()));
    }
    let pair = pair(n, &sent["index"].to_string());
    let there = waits.contains(&pair);
    Some(match method {
        "POST" if there => (500, json!({"message": "issue dependency does already exist"})),
        "POST" => {
            push(&mut s["waits"], pair);
            // One made late is the same dependency.
            s["waits"].as_array_mut()?.sort_by_key(Value::to_string);
            (201, s["issues"][n].clone())
        }
        _ => {
            take(&mut s["waits"], |w| *w == pair);
            (200, s["issues"][n].clone())
        }
    })
}

fn push(list: &mut Value, item: Value) {
    list.as_array_mut().expect("a list").push(item);
}

/// Whether `value` is the number a path names as `id`.
fn is_id(value: &Value, id: &str) -> bool {
    value.as_i64().is_some_and(|n| id.parse() == Ok(n))
}

fn take(list: &mut Value, is: impl Fn(&Value) -> bool) -> bool {
    let list = list.as_array_mut().expect("a list");
    let before = list.len();
    list.retain(|item| !is(item));
    list.len() < before
}

thread_local! {
    /// The checkout, which every git of a run and of the commands after it works in.
    static CHECKOUT: RefCell<FakeGit> = RefCell::new(FakeGit::repo());
}

/// The server and the checkout of one run, and of the commands that finish it.
struct World {
    forge: Arc<Mutex<Forge>>,
    transport: Arc<FakeTransport>,
}

/// What a run came to: the server, the checkout's remotes and configuration, and every write.
type After = (Value, Vec<String>, Vec<String>);

impl World {
    /// With the request or git step number `refused` refused.
    fn new(git: fn() -> FakeGit, refused: Option<usize>) -> Self {
        let forge = Arc::new(Mutex::new(Forge::new(refused)));
        let server = Arc::clone(&forge);
        let answer = move |call: &RecordedCall| server.lock().expect("the server").answer(call);
        let transport = Arc::new(testing::transport().fallback_fn(answer));
        CHECKOUT.with(|c| *c.borrow_mut() = git());
        let at_git = Arc::clone(&forge);
        crate::runtime::testing::watch_git(Some(Rc::new(move |dir, words| {
            let writes = matches!(words[0].as_str(), "clone" | "push")
                || words[0] == "remote" && words.len() > 2
                || words.len() == 4 && words[..2] == ["config", "--local"];
            if !writes {
                return None;
            }
            let mut forge = at_git.lock().expect("the server");
            if forge.refuses() {
                return Some(GitOutput::failure(128, "fatal: the disk is full"));
            }
            forge.writes.push(git_line(dir, words));
            None
        })));
        Self { forge, transport }
    }

    fn fjo(&self, argv: &[&str]) -> Result<(), Error> {
        testing::run_argv(argv, Arc::clone(&self.transport), || {
            CHECKOUT.with(|c| c.borrow().clone())
        })
    }

    /// Paste `line`: commands joined by `&&`, each run only once the one before it worked.
    fn paste(&self, line: &str) -> Result<(), String> {
        line.split(" && ").try_for_each(|command| {
            let words = testing::shell_words(command);
            let words: Vec<&str> = words.iter().map(String::as_str).collect();
            match words.as_slice() {
                ["fjo", argv @ ..] => {
                    let ran = self.fjo(argv).map_err(|e| format!("{command}: {e:?}"));
                    // A body it was given in a file of its own.
                    if let Some(at) = argv.iter().position(|w| *w == "--body-file") {
                        std::fs::remove_file(argv[at + 1])
                            .map_err(|e| format!("{command}: {e}"))?;
                    }
                    ran
                }
                ["git", "-C", dir, argv @ ..] => git(Some(Path::new(dir)), argv),
                ["git", argv @ ..] => git(None, argv),
                _ => Err(format!("not a command: {command}")),
            }
        })
    }

    fn after(&self) -> After {
        use forgejo_core::context::git::GitCtx as _;
        let forge = self.forge.lock().expect("the server");
        let git = CHECKOUT.with(|c| c.borrow().clone());
        let remotes = git.remotes().expect("remotes").into_iter();
        let mut kept: Vec<String> = remotes.map(|r| format!("{} {:?}", r.name, r.fetch)).collect();
        kept.extend(git.config_snapshot().into_iter().map(|(k, v)| format!("{k}={v}")));
        kept.sort();
        let mut writes = forge.writes.clone();
        writes.sort();
        (forge.state.clone(), kept, writes)
    }
}

/// What `after` has that `clean` does not, and the other way round.
fn difference(after: &After, clean: &After) -> String {
    let mut out = String::new();
    for (sign, one, other) in [("+", after, clean), ("-", clean, after)] {
        for (key, value) in one.0.as_object().expect("the state") {
            if other.0[key] != *value {
                out.push_str(&format!("\n  {sign} {key} {value}"));
            }
        }
        for (ours, theirs) in [(&one.1, &other.1), (&one.2, &other.2)] {
            let mut theirs = theirs.clone();
            for line in ours {
                match theirs.iter().position(|l| l == line) {
                    Some(at) => _ = theirs.remove(at),
                    None => out.push_str(&format!("\n  {sign} {line}")),
                }
            }
        }
    }
    out
}

fn git_line(dir: Option<&Path>, words: &[String]) -> String {
    let at = dir.map(|d| format!(" -C {}", d.display())).unwrap_or_default();
    format!("git{at} {}", words.join(" "))
}

/// `git <argv>` in `dir`, as pasted.
fn git(dir: Option<&Path>, argv: &[&str]) -> Result<(), String> {
    let ran = crate::runtime::testing::run_git(dir, || CHECKOUT.with(|c| c.borrow().clone()), argv);
    ran.map_err(|e| format!("git {argv:?}: {e:?}"))
}

/// The commands `e` says to run, as they are printed, or `None` for an error that says nothing
/// was done.
fn printed(e: &Error) -> Option<Vec<String>> {
    match e.kind() {
        ErrorKind::PartlyDone { retry, .. } => {
            Some(retry.iter().map(ToString::to_string).collect())
        }
        ErrorKind::TargetsFailed { retry, .. } => {
            Some(retry.iter().map(ToString::to_string).collect())
        }
        _ => None,
    }
}

/// Two files there are where the tests run.
const FILE: &str = "Cargo.toml";
const OTHER: &str = "src/lib.rs";

/// A command line, and the checkout it runs in.
type Case<'a> = (&'a [&'a str], fn() -> FakeGit);

/// Bug this prevents: a report whose commands do not finish the job: one that fails when it is
/// pasted, one that repeats what was done, one that leaves something out.
#[test]
fn the_commands_a_partly_done_report_prints_finish_what_the_command_began() {
    let clone: fn() -> FakeGit = testing::checkout;
    let elsewhere: fn() -> FakeGit = || {
        let git = FakeGit::repo().with_branch("main").with_rev("HEAD");
        git.with_remote("mine", "https://forge.test/z/z.git")
    };
    let other_origin: fn() -> FakeGit =
        || FakeGit::repo().with_branch("main").with_remote("origin", "https://forge.test/z/z.git");
    let two_of_it: fn() -> FakeGit =
        || testing::checkout().with_remote("upstream", "https://forge.test/o/r.git");
    let older_default: fn() -> FakeGit = || {
        testing::checkout()
            .with_remote("upstream", "https://forge.test/them/proj.git")
            .with_config("remote.origin.fjo-resolved", "x/y")
            .with_config("remote.upstream.fjo-resolved", "base")
    };
    let cases: &[Case] = &[
        (&["issue", "close", "5", "-c", "done"], clone),
        (&["issue", "lock", "5", "-r", "resolved", "--json", "number"], clone),
        (
            &["issue", "create", "--title", "T", "-b", "", "--blocks", "8", "--attachment", FILE],
            clone,
        ),
        (&["issue", "comment", "5", "-b", "x", "--attachment", FILE, "--attachment", OTHER], clone),
        (&["pr", "comment", "6", "-b", "x", "--attachment", FILE, "--attachment", OTHER], clone),
        (&["issue", "comment", "5", "--edit", "1", "-b", "x", "--attachment", FILE], clone),
        (&["issue", "attachment", "upload", "5", FILE, OTHER, "--clobber"], clone),
        (
            &[
                "issue",
                "edit",
                "5",
                "--add-label",
                "new",
                "--remove-label",
                "bug",
                "--remove-label",
                "to do",
                "--title",
                "New one",
            ],
            clone,
        ),
        (
            &[
                "issue",
                "edit",
                "5",
                "--remove-label",
                "bug",
                "-b",
                "one\ntwo",
                "--add-assignee",
                "bob",
            ],
            clone,
        ),
        (
            &[
                "issue",
                "create",
                "--title",
                "T",
                "-b",
                "x",
                "--blocked-by",
                "7",
                "--blocks",
                "8",
                "-p",
                "board",
            ],
            clone,
        ),
        (
            &[
                "issue",
                "edit",
                "5",
                "--add-label",
                "new",
                "--remove-label",
                "bug",
                "--deadline",
                "2026-12-31",
                "--ref",
                "main",
                "--remove-blocked-by",
                "8",
                "--add-blocks",
                "8",
                "--add-blocked-by",
                "7",
                "--remove-project",
            ],
            clone,
        ),
        (&["issue", "pin", "5", "--position", "2"], clone),
        (&["issue", "unpin", "5", "--json", "number"], clone),
        (&["pr", "close", "6", "-c", "done", "-d"], clone),
        (
            &[
                "pr", "create", "-B", "main", "-H", "fix/a", "--title", "T", "-b", "", "-r", "cy",
                "-r", "bob",
            ],
            clone,
        ),
        (
            &[
                "pr",
                "create",
                "-B",
                "main",
                "-H",
                "fix/a",
                "--title",
                "T",
                "-b",
                "",
                "-r",
                "bob",
                "--blocked-by",
                "7",
                "--blocks",
                "8",
                "--project",
                "Board",
            ],
            clone,
        ),
        (&["pr", "edit", "6", "--add-label", "new", "--title", "N", "--add-blocks", "8"], clone),
        (
            &[
                "pr",
                "edit",
                "6",
                "-m",
                "",
                "--deadline",
                "2026-12-31",
                "--add-blocked-by",
                "7",
                "--add-blocks",
                "8",
                "-p",
                "Board",
            ],
            clone,
        ),
        (&["pr", "reply", "6", "--to", "123", "-b", "ok", "--resolve"], clone),
        (&["pr", "resolve", "6", "--comment", "123", "--comment", "130"], clone),
        (&["release", "delete", "v1", "--cleanup-tag", "--yes"], clone),
        (&["release", "create", "v2", "Cargo.toml", "src/lib.rs"], clone),
        (&["release", "create", "v2", "Cargo.toml", "--json", "assets"], clone),
        (&["release", "upload", "v1", "Cargo.toml", "src/lib.rs", "--clobber"], clone),
        (&["release", "upload", "v1", "Cargo.toml", "--name=-x"], clone),
        (&["release", "upload", "v1", "src/lib.rs", "--name", "Cargo.toml", "--clobber"], clone),
        (&["topic", "add", "aa", "bb", "cc"], clone),
        (&["topic", "remove", "old"], clone),
        (&["topic", "set", "aa", "bb"], clone),
        (&["mirror", "sync"], clone),
        (
            &[
                "admin",
                "user",
                "create",
                "ann",
                "--email",
                "a@example.org",
                "--password",
                "x",
                "--admin",
            ],
            clone,
        ),
        (&["label", "clone", "x/y"], clone),
        (&["label", "clone", "x/y", "--update-existing"], clone),
        (&["label", "import", "src/cmd/dry_run_tests/fixtures/labels.txt"], clone),
        (&["run", "rerun", "7", "--failed"], clone),
        (&["ci", "rerun", SHA], clone),
        (&["notification", "read", "1", "2", "3"], clone),
        (&["repo", "create", "r", "--private", "--source", "/src/r", "--push"], elsewhere),
        (&["repo", "create", "r", "--private", "--clone"], elsewhere),
        (&["repo", "create", "r", "--private", "--clone", "--cwd", "/"], elsewhere),
        (
            &[
                "repo",
                "create",
                "acme/r",
                "--private",
                "--team",
                "dev team",
                "--source",
                "/src/r",
                "--push",
            ],
            elsewhere,
        ),
        (
            &[
                "repo",
                "create",
                "r",
                "--private",
                "--from-template",
                "t/base",
                "--as-template",
                "--clone",
            ],
            elsewhere,
        ),
        (&["repo", "clone", "me/r"], elsewhere),
        (&["repo", "clone", "me/r", "there", "--cwd", "/"], elsewhere),
        (&["repo", "fork", "o/r", "--clone"], elsewhere),
        (&["repo", "fork", "o/r", "--clone", "--cwd", "/"], elsewhere),
        (&["repo", "fork", "o/r", "--remote"], clone),
        (&["repo", "fork", "o/r", "--remote"], elsewhere),
        (&["repo", "fork", "o/r", "--remote"], other_origin),
        // The branch follows `origin`, and `upstream` is the repository as well.
        (&["repo", "fork", "o/r", "--remote"], two_of_it),
        (&["repo", "fork", "o/r", "--remote", "--remote-name", "me"], two_of_it),
        (&["repo", "set-default", "o/r"], older_default),
        (&["repo", "set-default", "p/q"], older_default),
        (&["repo", "fork", "o/r", "--remote", "--upstream-name", "zz"], older_default),
        (&["project", "card", "add", "5", "--project", "Board", "--column", "To do"], clone),
        (&["project", "edit", "Q1", "--title", "Q2", "--owner", "o"], clone),
    ];
    let wrong = RefCell::new(Vec::new());
    let reports = Cell::new(0);
    for (argv, checkout) in cases {
        let clean = World::new(*checkout, None);
        clean.fjo(argv).unwrap_or_else(|e| panic!("{argv:?}: {e:?}"));
        let steps = clean.forge.lock().expect("the server").asked;
        let clean = clean.after();
        for refused in 0..steps {
            let world = World::new(*checkout, Some(refused));
            let say =
                |what: String| wrong.borrow_mut().push(format!("{argv:?} at {refused}: {what}"));
            match world.fjo(argv) {
                Ok(()) => {}
                Err(e) => {
                    let Some(commands) = printed(&e) else {
                        let writes = world.after().2;
                        if !writes.is_empty() {
                            say(format!("says only {e}, after {writes:?}"));
                        }
                        continue;
                    };
                    reports.set(reports.get() + 1);
                    if commands.is_empty() {
                        say(format!("prints no command: {e:?}"));
                    }
                    for line in &commands {
                        if let Err(e) = world.paste(line) {
                            say(format!("`{line}` fails: {e}"));
                        }
                    }
                    if world.after() != clean {
                        say(format!("{commands:?} differ: {}", difference(&world.after(), &clean)));
                    }
                }
            }
        }
    }
    crate::runtime::testing::watch_git(None);
    let wrong = wrong.into_inner();
    assert!(wrong.is_empty(), "{} wrong:\n{}", wrong.len(), wrong.join("\n"));
    assert!(reports.get() > cases.len(), "only {} reports", reports.get());
}
