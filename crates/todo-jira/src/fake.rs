//! A fake Jira Data Center over plain HTTP on 127.0.0.1, for tests (design
//! 5.13): it answers the requests the adapter makes from synthetic data, and
//! records them. No work data: issues are `PLAT-n` on `jira.example.com`.

use std::collections::HashMap;
use std::net::SocketAddr;
use std::sync::{Arc, Mutex};

use serde_json::{Value, json};
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::net::TcpListener;

/// One request the fake received.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Seen {
    pub method: String,
    /// With its query string.
    pub target: String,
    pub authorization: Option<String>,
    pub body: String,
}

/// How the fake answers a path: a status and a JSON body (none when it is
/// `null`, as for a 204), or a handler.
type Handler = Arc<dyn Fn(&Seen) -> (u16, Value, Vec<(String, String)>) + Send + Sync>;

#[derive(Default)]
struct State {
    token: String,
    seen: Vec<Seen>,
    /// By path without its query.
    routes: HashMap<String, Handler>,
}

/// A running fake; dropped, it stops accepting.
pub struct FakeJira {
    addr: SocketAddr,
    state: Arc<Mutex<State>>,
    task: tokio::task::JoinHandle<()>,
}

impl Drop for FakeJira {
    fn drop(&mut self) {
        self.task.abort();
    }
}

impl FakeJira {
    /// Serves on a free port; requests need `Authorization: Bearer <token>`.
    pub async fn start(token: &str) -> FakeJira {
        let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
        let addr = listener.local_addr().expect("addr");
        let state = Arc::new(Mutex::new(State {
            token: token.to_owned(),
            ..State::default()
        }));
        let s = state.clone();
        let task = tokio::spawn(async move {
            while let Ok((stream, _)) = listener.accept().await {
                let s = s.clone();
                tokio::spawn(async move {
                    let _ = serve(stream, s).await;
                });
            }
        });
        let fake = FakeJira { addr, state, task };
        fake.route("/rest/api/2/myself", |_| {
            (
                200,
                json!({
                    "key": "JIRAUSER10100",
                    "name": "dana",
                    "displayName": "Dana Example",
                    "emailAddress": "dana@example.com",
                    "timeZone": "America/Los_Angeles",
                    "active": true
                }),
                vec![],
            )
        });
        fake
    }

    /// `http://127.0.0.1:<port>`.
    pub fn base_url(&self) -> String {
        format!("http://{}", self.addr)
    }

    /// Answers `path` (without a query) with `handler`.
    pub fn route(
        &self,
        path: &str,
        handler: impl Fn(&Seen) -> (u16, Value, Vec<(String, String)>) + Send + Sync + 'static,
    ) {
        self.state
            .lock()
            .unwrap()
            .routes
            .insert(path.to_owned(), Arc::new(handler));
    }

    /// Every request so far, in order.
    pub fn seen(&self) -> Vec<Seen> {
        self.state.lock().unwrap().seen.clone()
    }
}

async fn serve(stream: tokio::net::TcpStream, state: Arc<Mutex<State>>) -> std::io::Result<()> {
    let (read, mut write) = stream.into_split();
    let mut reader = BufReader::new(read);
    loop {
        let mut line = String::new();
        if reader.read_line(&mut line).await? == 0 {
            return Ok(());
        }
        let mut parts = line.split_whitespace();
        let (method, target) = (
            parts.next().unwrap_or_default().to_owned(),
            parts.next().unwrap_or_default().to_owned(),
        );
        let mut length = 0usize;
        let mut authorization = None;
        loop {
            let mut h = String::new();
            reader.read_line(&mut h).await?;
            let h = h.trim_end();
            if h.is_empty() {
                break;
            }
            if let Some((k, v)) = h.split_once(':') {
                match k.trim().to_ascii_lowercase().as_str() {
                    "content-length" => length = v.trim().parse().unwrap_or(0),
                    "authorization" => authorization = Some(v.trim().to_owned()),
                    _ => {}
                }
            }
        }
        let mut body = vec![0; length];
        reader.read_exact(&mut body).await?;
        let seen = Seen {
            method,
            target,
            authorization,
            body: String::from_utf8_lossy(&body).into_owned(),
        };
        let (status, value, headers) = {
            let mut st = state.lock().unwrap();
            st.seen.push(seen.clone());
            let path = seen.target.split('?').next().unwrap_or_default().to_owned();
            let expected = format!("Bearer {}", st.token);
            if seen.authorization.as_deref() != Some(expected.as_str()) {
                (
                    401,
                    json!({"errorMessages": ["You are not authenticated."]}),
                    vec![],
                )
            } else if let Some(h) = st.routes.get(&path).cloned().or_else(|| {
                // `/a/*` answers every path under `/a/` that has no route.
                st.routes
                    .iter()
                    .filter_map(|(k, h)| {
                        k.strip_suffix('*')
                            .filter(|p| path.starts_with(p))
                            .map(|_| h.clone())
                    })
                    .next()
            }) {
                drop(st);
                h(&seen)
            } else {
                (404, json!({"errorMessages": ["Not found"]}), vec![])
            }
        };
        let text = if value.is_null() {
            String::new()
        } else {
            value.to_string()
        };
        let mut head = format!(
            "HTTP/1.1 {status} X\r\ncontent-type: application/json\r\ncontent-length: {}\r\n",
            text.len()
        );
        for (k, v) in headers {
            head.push_str(&format!("{k}: {v}\r\n"));
        }
        head.push_str("\r\n");
        write.write_all(head.as_bytes()).await?;
        write.write_all(text.as_bytes()).await?;
    }
}

/// BRME's transitions (ADR-0007): their target statuses and categories.
const WORKFLOW: [(&str, &str, &str, &str); 3] = [
    ("61", "Open", "Open", "new"),
    ("91", "In Progress (2)", "In Progress", "indeterminate"),
    ("71", "Closed", "Closed", "done"),
];

/// The resolutions a close offers.
const RESOLUTIONS: [(&str, &str); 3] = [("10000", "Done"), ("10101", "Won't Do"), ("1", "Fixed")];

/// `GET` and `POST /issue/{id}/transitions` over `issues`.
fn transitions(
    seen: &Seen,
    issues: &Arc<Mutex<Vec<Value>>>,
    now: &(dyn Fn() -> String + Send + Sync),
) -> (u16, Value, Vec<(String, String)>) {
    let path = seen.target.split('?').next().unwrap_or_default();
    let Some(id) = path
        .strip_prefix("/rest/api/2/issue/")
        .and_then(|p| p.strip_suffix("/transitions"))
    else {
        return (404, json!({"errorMessages": ["Not found"]}), vec![]);
    };
    let mut all = issues.lock().unwrap();
    let Some(issue) = all.iter_mut().find(|v| v["id"] == id) else {
        return (
            404,
            json!({"errorMessages": ["Issue Does Not Exist"]}),
            vec![],
        );
    };
    if seen.method == "GET" {
        let list: Vec<Value> = WORKFLOW
            .iter()
            .map(|(tid, name, to, key)| {
                let mut t = json!({"id": tid, "name": name, "to": {"name": to, "statusCategory": {"key": key}}, "fields": {}});
                if *key == "done" {
                    t["fields"]["resolution"] = json!({
                        "required": true,
                        "name": "Resolution",
                        "allowedValues": RESOLUTIONS.iter().map(|(id, n)| json!({"id": id, "name": n})).collect::<Vec<_>>()
                    });
                }
                t
            })
            .collect();
        return (200, json!({ "transitions": list }), vec![]);
    }
    let body: Value = serde_json::from_str(&seen.body).unwrap_or_default();
    let tid = body["transition"]["id"].as_str().unwrap_or_default();
    let Some((_, _, to, key)) = WORKFLOW.iter().find(|(t, ..)| *t == tid) else {
        return (
            400,
            json!({"errorMessages": ["It seems that you have tried to perform a workflow operation that is not valid"]}),
            vec![],
        );
    };
    // By id or name, as Jira takes it; its own spelling is what it stores.
    let r = &body["fields"]["resolution"];
    let resolution = RESOLUTIONS
        .iter()
        .find(|(id, n)| r["id"].as_str() == Some(*id) || r["name"].as_str() == Some(*n));
    if *key == "done" && resolution.is_none() {
        return (
            400,
            json!({"errorMessages": [], "errors": {"resolution": "Resolution is required."}}),
            vec![],
        );
    }
    let f = &mut issue["fields"];
    f["status"] = json!({"name": to, "statusCategory": {"key": key}});
    f["resolution"] = match resolution {
        Some((id, n)) if *key == "done" => json!({"id": id, "name": n}),
        _ => Value::Null,
    };
    f["updated"] = json!(now());
    (204, Value::Null, vec![])
}

/// A synthetic issue as Data Center's search returns one.
pub fn issue_json(id: u32, title: &str, category: &str, updated: &str) -> Value {
    json!({
        "id": id.to_string(),
        "key": format!("PLAT-{id}"),
        "fields": {
            "summary": title,
            "description": null,
            "issuetype": {"name": "Task"},
            "status": {"name": "Open", "statusCategory": {"key": category}},
            "priority": {"name": "Major"},
            "assignee": {"key": "JIRAUSER10100", "name": "dana", "displayName": "Dana Example", "emailAddress": "dana@example.com"},
            "labels": [],
            "components": [],
            "fixVersions": [],
            "created": "2026-10-01T09:00:00.000+0000",
            "updated": updated
        }
    })
}

/// The directory's synthetic users: key, name, display name, email (empty:
/// hidden), active.
pub const USERS: [(&str, &str, &str, &str, bool); 4] = [
    (
        "JIRAUSER10100",
        "dana",
        "Dana Example",
        "dana@example.com",
        true,
    ),
    (
        "JIRAUSER10200",
        "jlee",
        "Jordan Lee",
        "jordan.lee@example.com",
        true,
    ),
    ("JIRAUSER10300", "sam", "Sam Example", "", true),
    (
        "JIRAUSER10400",
        "gone",
        "Gone Example",
        "gone@example.com",
        false,
    ),
];

fn user_json(u: &(&str, &str, &str, &str, bool)) -> Value {
    let mut v = json!({"key": u.0, "name": u.1, "displayName": u.2, "active": u.4});
    if !u.3.is_empty() {
        v["emailAddress"] = json!(u.3);
    }
    v
}

/// A query parameter of `seen`, decoded as a form value.
fn query_param(seen: &Seen, name: &str) -> Option<String> {
    let query = seen.target.split_once('?')?.1;
    query.split('&').find_map(|kv| {
        let (k, v) = kv.split_once('=')?;
        (k == name).then(|| {
            let v = v.replace('+', " ");
            let mut out = Vec::new();
            let b = v.as_bytes();
            let mut i = 0;
            while i < b.len() {
                if b[i] == b'%'
                    && let Some(x) = v
                        .get(i + 1..i + 3)
                        .and_then(|h| u8::from_str_radix(h, 16).ok())
                {
                    out.push(x);
                    i += 3;
                    continue;
                }
                out.push(b[i]);
                i += 1;
            }
            String::from_utf8_lossy(&out).into_owned()
        })
    })
}

impl FakeJira {
    /// Serves the user directory over [`USERS`]: `GET /user/search?username=`
    /// matches the start of a name, display name word or email address, as
    /// Data Center does, inactive users too; `GET /user?key=` one by key.
    pub fn serve_users(&self) {
        self.serve_users_from(&USERS);
    }

    /// Serves the user directory with `users`, as [`FakeJira::serve_users`]
    /// does [`USERS`]: `(key, name, displayName, email, active)`.
    pub fn serve_users_from(
        &self,
        users: &'static [(&'static str, &'static str, &'static str, &'static str, bool)],
    ) {
        self.route("/rest/api/2/user/search", move |seen| {
            let q = query_param(seen, "username")
                .unwrap_or_default()
                .to_lowercase();
            let found: Vec<Value> = users
                .iter()
                .filter(|u| {
                    !q.is_empty()
                        && (u.1.starts_with(&q)
                            || u.3.starts_with(&q)
                            || u.2.to_lowercase().split(' ').any(|w| w.starts_with(&q)))
                })
                .map(user_json)
                .collect();
            (200, Value::Array(found), vec![])
        });
        self.route("/rest/api/2/user", move |seen| {
            let key = query_param(seen, "key").unwrap_or_default();
            match users.iter().find(|u| u.0 == key) {
                Some(u) => (200, user_json(u), vec![]),
                None => (
                    404,
                    json!({"errorMessages": [format!("The user with the key '{key}' does not exist")]}),
                    vec![],
                ),
            }
        });
    }

    /// Serves discovery: five priorities, a Story Points and a Sprint field.
    pub fn serve_discovery(&self) {
        self.route("/rest/api/2/priority", |_| {
            let p: Vec<Value> = ["Blocker", "Critical", "Major", "Minor", "Trivial"]
                .iter()
                .map(|n| json!({"name": n}))
                .collect();
            (200, Value::Array(p), vec![])
        });
        self.route("/rest/api/2/field", |_| {
            (
                200,
                json!([
                    {"id": "summary", "name": "Summary", "custom": false},
                    {"id": "customfield_10002", "name": "Story Points", "custom": true,
                     "schema": {"type": "number", "custom": "com.atlassian.jira.plugin.system.customfieldtypes:float"}},
                    {"id": "customfield_10004", "name": "Sprint", "custom": true,
                     "schema": {"type": "array", "custom": "com.pyxis.greenhopper.jira:gh-sprint"}}
                ]),
                vec![],
            )
        });
    }

    /// Serves writes as BRME's workflow takes them (ADR-0007): `PUT
    /// /issue/{id}` sets summary, priority, labels and duedate in `issues`,
    /// and `…/transitions` lists Open, In Progress (2) and Closed, which
    /// requires a resolution, and applies one. Each write bumps `updated` to
    /// `now`, as Jira does. A write to an id not in `issues` is a 404.
    pub fn serve_writes(
        &self,
        issues: Arc<Mutex<Vec<Value>>>,
        now: impl Fn() -> String + Send + Sync + 'static,
    ) {
        let now = Arc::new(now);
        let id_of = |seen: &Seen, tail: &str| {
            let path = seen.target.split('?').next().unwrap_or_default();
            path.strip_prefix("/rest/api/2/issue/")
                .and_then(|p| p.strip_suffix(tail))
                .map(str::to_owned)
        };
        // POST /issue: a new issue, its id after the highest, in the project
        // asked for; a project other than PLAT has no such issue type.
        let (made, when) = (issues.clone(), now.clone());
        self.route("/rest/api/2/issue", move |seen| {
            if seen.method != "POST" {
                return (405, json!({"errorMessages": ["method"]}), vec![]);
            }
            let body: Value = serde_json::from_str(&seen.body).unwrap_or_default();
            let f = &body["fields"];
            let project = f["project"]["key"].as_str().unwrap_or_default();
            if f["summary"].as_str().unwrap_or_default().is_empty() {
                return (400, json!({"errorMessages": [], "errors": {"summary": "You must specify a summary of the issue."}}), vec![]);
            }
            if project != "PLAT" {
                return (400, json!({"errorMessages": [], "errors": {"issuetype": "valid issue type is required"}}), vec![]);
            }
            let mut all = made.lock().unwrap();
            let id = all.iter().filter_map(|v| v["id"].as_str()?.parse::<u32>().ok()).max().unwrap_or(0) + 1;
            let mut issue = issue_json(id, f["summary"].as_str().unwrap_or_default(), "new", &when());
            for k in ["description", "labels", "duedate", "priority"] {
                if !f[k].is_null() {
                    issue["fields"][k] = f[k].clone();
                }
            }
            issue["fields"]["issuetype"] = f["issuetype"].clone();
            // Made now, as the lost-answer search reads it.
            issue["fields"]["created"] = json!(
                jiff::Timestamp::now()
                    .strftime("%Y-%m-%dT%H:%M:%S%.3f+0000")
                    .to_string()
            );
            issue["fields"]["reporter"] = json!({"key": "JIRAUSER10100", "name": "dana", "displayName": "Dana Example", "emailAddress": "dana@example.com"});
            let key = issue["key"].clone();
            all.push(issue);
            (201, json!({"id": id.to_string(), "key": key}), vec![])
        });
        let (list, at) = (issues.clone(), now.clone());
        self.route("/rest/api/2/issue/*", move |seen| {
            let Some(id) = id_of(seen, "").filter(|id| !id.contains('/')) else {
                return transitions(seen, &list, &*at);
            };
            let mut all = list.lock().unwrap();
            // By id or by key, as Jira takes either.
            let Some(issue) = all
                .iter_mut()
                .find(|v| v["id"] == id.as_str() || v["key"] == id.as_str())
            else {
                return (
                    404,
                    json!({"errorMessages": ["Issue Does Not Exist"]}),
                    vec![],
                );
            };
            match seen.method.as_str() {
                "GET" => (200, issue.clone(), vec![]),
                "PUT" => {
                    let body: Value = serde_json::from_str(&seen.body).unwrap_or_default();
                    for (k, v) in body["fields"].as_object().cloned().unwrap_or_default() {
                        issue["fields"][k] = v;
                    }
                    issue["fields"]["updated"] = json!(at());
                    (204, Value::Null, vec![])
                }
                _ => (405, json!({"errorMessages": ["method"]}), vec![]),
            }
        });
    }

    /// Serves `issues` to searches, `page` at a time. It reads the JQL as
    /// the adapter writes it: `updated >= "yyyy/MM/dd HH:mm"` (in UTC, the
    /// zone tests give the user), `id > n`, `id in (…)`, `resolution =
    /// Unresolved` (an issue with a `resolution` field is resolved) and
    /// `ORDER BY id`, else in the list's order. `issues` can change between
    /// calls (a shared list).
    pub fn serve_search(&self, issues: Arc<Mutex<Vec<Value>>>, page: usize) {
        self.route("/rest/api/2/search", move |seen| {
            let body: Value = serde_json::from_str(&seen.body).unwrap_or_default();
            // As Data Center answers a body it cannot read: validateQuery is
            // a boolean in POST /search.
            if !body["validateQuery"].is_null() && !body["validateQuery"].is_boolean() {
                return (
                    400,
                    json!({"errorMessages": ["Cannot deserialize value of type `java.lang.Boolean`"]}),
                    vec![],
                );
            }
            let jql = body["jql"].as_str().unwrap_or_default().to_owned();
            let start = body["startAt"].as_u64().unwrap_or(0) as usize;
            let since = jql
                .split("updated >= \"")
                .nth(1)
                .and_then(|t| t.split('"').next())
                .map(|t| {
                    let wall =
                        jiff::civil::DateTime::strptime("%Y/%m/%d %H:%M", t).expect("a JQL date");
                    wall.to_zoned(jiff::tz::TimeZone::UTC)
                        .expect("UTC")
                        .timestamp()
                });
            let after = jql
                .split("id > ")
                .nth(1)
                .and_then(|t| t.split(' ').next())
                .and_then(|t| t.parse::<u64>().ok());
            let wanted: Option<Vec<String>> = jql
                .split("id in (")
                .nth(1)
                .and_then(|t| t.split(')').next())
                .map(|t| t.split(',').map(|s| s.trim().to_owned()).collect());
            let unresolved = jql.contains("resolution = Unresolved");
            let updated = |v: &Value| {
                v["fields"]["updated"]
                    .as_str()
                    .and_then(crate::issue::parse_time)
            };
            let id = |v: &Value| {
                v["id"]
                    .as_str()
                    .and_then(|i| i.parse::<u64>().ok())
                    .unwrap_or(0)
            };
            let mut all: Vec<Value> = issues
                .lock()
                .unwrap()
                .iter()
                .filter(|v| since.is_none_or(|s| updated(v).is_some_and(|u| u >= s)))
                .filter(|v| after.is_none_or(|a| id(v) > a))
                .filter(|v| {
                    wanted
                        .as_ref()
                        .is_none_or(|w| w.iter().any(|x| v["id"] == x.as_str()))
                })
                .filter(|v| !unresolved || v["fields"]["resolution"].is_null())
                .cloned()
                .collect();
            if jql.contains("ORDER BY id") {
                all.sort_by_key(id);
            } else {
                all.sort_by_key(|v| (updated(v), id(v)));
            }
            let slice: Vec<Value> = all.iter().skip(start).take(page).cloned().collect();
            (
                200,
                json!({"startAt": start, "maxResults": page, "total": all.len(), "issues": slice}),
                vec![],
            )
        });
    }
}
