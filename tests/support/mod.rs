//! In-process fake GitHub serving spec/fixtures, as described in
//! spec/README.md ("Fake GitHub").
#![allow(dead_code)]

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use base64::Engine;
use serde_json::{Value, json};
use tinysandbox_github::transport::{HttpRequest, HttpResponse, Method, Transport, TransportFuture};

pub const API: &str = "https://api.github.test";
pub const GRAPHQL: &str = "https://api.github.test/graphql";
pub const RAW: &str = "https://raw.github.test";

pub fn spec_dir() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("spec")
}

#[derive(Clone)]
pub struct Entry {
    pub name: String,
    pub mode: String,
    pub kind: String,
    pub sha: String,
}

pub struct Fixture {
    pub default_branch: String,
    pub branches: HashMap<String, String>,
    pub tags: HashMap<String, String>,
    pub commits: HashMap<String, String>,
    pub trees: HashMap<String, Vec<Entry>>,
    pub blobs: HashMap<String, Vec<u8>>,
}

pub fn load_fixture(name: &str) -> Fixture {
    let text = std::fs::read_to_string(spec_dir().join("fixtures").join(format!("{name}.json")))
        .unwrap_or_else(|err| panic!("fixture {name}: {err}"));
    let json: Value = serde_json::from_str(&text).expect("fixture parses");
    let map = |key: &str| -> HashMap<String, String> {
        json[key]
            .as_object()
            .map(|object| {
                object
                    .iter()
                    .map(|(k, v)| (k.clone(), v.as_str().expect("string").to_owned()))
                    .collect()
            })
            .unwrap_or_default()
    };
    let commits = json["commits"]
        .as_object()
        .expect("commits")
        .iter()
        .map(|(sha, commit)| (sha.clone(), commit["tree"].as_str().expect("tree").to_owned()))
        .collect();
    let trees = json["trees"]
        .as_object()
        .expect("trees")
        .iter()
        .map(|(sha, entries)| {
            let entries = entries
                .as_array()
                .expect("entries")
                .iter()
                .map(|entry| Entry {
                    name: entry["name"].as_str().expect("name").to_owned(),
                    mode: entry["mode"].as_str().expect("mode").to_owned(),
                    kind: entry["type"].as_str().expect("type").to_owned(),
                    sha: entry["sha"].as_str().expect("sha").to_owned(),
                })
                .collect();
            (sha.clone(), entries)
        })
        .collect();
    let blobs = json["blobs"]
        .as_object()
        .expect("blobs")
        .iter()
        .map(|(sha, data)| {
            let bytes = base64::engine::general_purpose::STANDARD
                .decode(data.as_str().expect("base64"))
                .expect("valid base64");
            (sha.clone(), bytes)
        })
        .collect();
    Fixture {
        default_branch: json["defaultBranch"].as_str().expect("defaultBranch").to_owned(),
        branches: map("branches"),
        tags: map("tags"),
        commits,
        trees,
        blobs,
    }
}

#[derive(Clone)]
pub struct Fault {
    pub kind: String,
    pub status: u16,
    pub times: u64,
    pub headers: Vec<(String, String)>,
    pub body: Vec<u8>,
}

#[derive(Default, Clone)]
pub struct FakeOptions {
    pub private: bool,
    pub token: Option<String>,
    pub child_tree_status: Option<u16>,
    pub truncate_recursive_above: Option<usize>,
    pub graphql_text_limit: Option<usize>,
    pub faults: Vec<Fault>,
    /// Delays every response, so concurrent callers overlap.
    pub delay: Option<std::time::Duration>,
}

impl FakeOptions {
    pub fn from_json(fake: &Value) -> Self {
        let faults = fake["faults"]
            .as_array()
            .map(|faults| {
                faults
                    .iter()
                    .map(|fault| Fault {
                        kind: fault["kind"].as_str().expect("fault kind").to_owned(),
                        status: fault["status"].as_u64().expect("fault status") as u16,
                        times: fault["times"].as_u64().unwrap_or(1),
                        headers: fault["headers"]
                            .as_object()
                            .map(|headers| {
                                headers
                                    .iter()
                                    .map(|(k, v)| (k.clone(), v.as_str().expect("header").to_owned()))
                                    .collect()
                            })
                            .unwrap_or_default(),
                        body: fault["body"].as_str().unwrap_or("").as_bytes().to_vec(),
                    })
                    .collect()
            })
            .unwrap_or_default();
        Self {
            private: fake["private"].as_bool().unwrap_or(false),
            token: fake["token"].as_str().map(str::to_owned),
            child_tree_status: fake["childTreeStatus"].as_u64().map(|s| s as u16),
            truncate_recursive_above: fake["truncateRecursiveAbove"].as_u64().map(|n| n as usize),
            graphql_text_limit: fake["graphqlTextLimit"].as_u64().map(|n| n as usize),
            faults,
            delay: None,
        }
    }
}

pub struct FakeGithub {
    name: String,
    fixture: Fixture,
    options: FakeOptions,
    state: Mutex<State>,
}

struct State {
    faults: Vec<Fault>,
    counts: HashMap<String, u64>,
}

impl FakeGithub {
    pub fn new(name: &str, options: FakeOptions) -> Arc<Self> {
        Arc::new(Self {
            name: name.to_owned(),
            fixture: load_fixture(name),
            state: Mutex::new(State {
                faults: options.faults.clone(),
                counts: HashMap::new(),
            }),
            options,
        })
    }

    pub fn count(&self, kind: &str) -> u64 {
        self.state.lock().unwrap().counts.get(kind).copied().unwrap_or(0)
    }

    fn respond(&self, request: &HttpRequest) -> HttpResponse {
        let url = request.url.as_str();
        let kind = classify(url);
        {
            let mut state = self.state.lock().unwrap();
            *state.counts.entry(kind.to_owned()).or_default() += 1;
            if let Some(fault) = state.faults.iter_mut().find(|f| f.kind == kind && f.times > 0) {
                fault.times -= 1;
                return HttpResponse {
                    status: fault.status,
                    headers: fault.headers.clone(),
                    body: fault.body.clone(),
                };
            }
        }
        let auth = request
            .header("authorization")
            .map(|value| value.trim_start_matches("Bearer ").to_owned());
        if let (Some(expected), Some(given)) = (&self.options.token, &auth)
            && expected != given {
                return status(401, "Bad credentials");
            }
        if kind == "graphql" {
            if auth.is_none() {
                return status(401, "This endpoint requires you to be authenticated.");
            }
            return self.graphql(request);
        }
        if self.options.private && auth.is_none() {
            return status(404, "Not Found");
        }
        match kind {
            "resolve" | "tree" | "blob" => self.rest(kind, request),
            "raw" => self.raw(request),
            _ => status(404, "Not Found"),
        }
    }

    fn repo_rest<'a>(&self, url: &'a str) -> Option<&'a str> {
        let rest = url.strip_prefix(API)?.strip_prefix("/repos/fixture/")?;
        rest.strip_prefix(self.name.as_str())?.strip_prefix('/')
    }

    fn rest(&self, kind: &str, request: &HttpRequest) -> HttpResponse {
        let Some(rest) = self.repo_rest(&request.url) else {
            return status(404, "Not Found");
        };
        let accept = request.header("accept").unwrap_or("");
        match kind {
            "resolve" => {
                if accept != "application/vnd.github.sha" {
                    return status(415, "wrong Accept");
                }
                let git_ref = decode(rest.strip_prefix("commits/").unwrap_or(""));
                match self.resolve(&git_ref) {
                    Some(sha) => HttpResponse {
                        status: 200,
                        headers: vec![("etag".into(), format!("\"{sha}\""))],
                        body: sha.into_bytes(),
                    },
                    None => status(422, &format!("No commit found for SHA: {git_ref}")),
                }
            }
            "tree" => {
                let rest = rest.strip_prefix("git/trees/").unwrap_or("");
                let (treeish, recursive) = match rest.split_once('?') {
                    Some((treeish, query)) => (treeish, query == "recursive=1"),
                    None => (rest, false),
                };
                self.tree(treeish, recursive)
            }
            _ => {
                if accept != "application/vnd.github.raw" {
                    return status(415, "wrong Accept");
                }
                let sha = rest.strip_prefix("git/blobs/").unwrap_or("");
                match self.fixture.blobs.get(sha) {
                    Some(bytes) => ranged(bytes, request.header("range")),
                    None => status(404, "Not Found"),
                }
            }
        }
    }

    fn resolve(&self, git_ref: &str) -> Option<String> {
        let fixture = &self.fixture;
        if git_ref == "HEAD" {
            return fixture.branches.get(&fixture.default_branch).cloned();
        }
        if let Some(name) = git_ref.strip_prefix("refs/heads/") {
            return fixture.branches.get(name).cloned();
        }
        if let Some(name) = git_ref.strip_prefix("refs/tags/") {
            return fixture.tags.get(name).cloned();
        }
        if let Some(sha) = fixture.branches.get(git_ref).or_else(|| fixture.tags.get(git_ref)) {
            return Some(sha.clone());
        }
        if git_ref.len() >= 7 && git_ref.bytes().all(|b| b.is_ascii_hexdigit()) {
            let matches: Vec<&String> =
                fixture.commits.keys().filter(|sha| sha.starts_with(git_ref)).collect();
            if matches.len() == 1 {
                return Some(matches[0].clone());
            }
        }
        None
    }

    /// Resolves `{commit}/{path}` or a tree path under a commit to an entry.
    fn walk(&self, commit: &str, path: &str) -> Result<(String, String), u16> {
        let mut sha = self.fixture.commits.get(commit).ok_or(404u16)?.clone();
        let mut kind = "tree".to_owned();
        for segment in path.split('/').filter(|s| !s.is_empty()) {
            if kind != "tree" {
                return Err(404);
            }
            let entry = self.fixture.trees[&sha]
                .iter()
                .find(|entry| entry.name == segment)
                .ok_or(404u16)?;
            sha = entry.sha.clone();
            kind = entry.kind.clone();
        }
        Ok((sha, kind))
    }

    fn tree(&self, treeish: &str, recursive: bool) -> HttpResponse {
        let sha = if let Some((commit, path)) = treeish.split_once(':') {
            match self.walk(commit, &decode(path)) {
                Ok((sha, kind)) if kind == "tree" => sha,
                Ok(_) => return status(422, "Invalid object requested. SHA must identify a commit or a tree."),
                Err(code) => return status(code, "Not Found"),
            }
        } else if let Some(tree) = self.fixture.commits.get(treeish) {
            tree.clone()
        } else if self.fixture.trees.contains_key(treeish) {
            if let Some(code) = self.options.child_tree_status {
                return status(code, "child tree fault");
            }
            treeish.to_owned()
        } else {
            return status(404, "Not Found");
        };
        let mut entries = Vec::new();
        self.list(&sha, "", recursive, &mut entries);
        let mut truncated = false;
        if recursive
            && let Some(limit) = self.options.truncate_recursive_above
                && entries.len() > limit {
                    entries.truncate(limit);
                    truncated = true;
                }
        let body = json!({ "sha": sha, "truncated": truncated, "tree": entries });
        HttpResponse {
            status: 200,
            headers: vec![("content-type".into(), "application/json".into())],
            body: serde_json::to_vec(&body).unwrap(),
        }
    }

    fn list(&self, sha: &str, prefix: &str, recursive: bool, out: &mut Vec<Value>) {
        for entry in &self.fixture.trees[sha] {
            let path = format!("{prefix}{}", entry.name);
            let mut value = json!({ "path": path, "mode": entry.mode, "type": entry.kind, "sha": entry.sha });
            if entry.kind == "blob" {
                value["size"] = json!(self.fixture.blobs[&entry.sha].len());
            }
            out.push(value);
            if recursive && entry.kind == "tree" {
                self.list(&entry.sha, &format!("{path}/"), true, out);
            }
        }
    }

    fn raw(&self, request: &HttpRequest) -> HttpResponse {
        let prefix = format!("{RAW}/fixture/{}/", self.name);
        let Some(rest) = request.url.strip_prefix(&prefix) else {
            return status(404, "Not Found");
        };
        let Some((commit, path)) = rest.split_once('/') else {
            return status(404, "Not Found");
        };
        match self.walk(commit, &decode(path)) {
            Ok((sha, kind)) if kind == "blob" => ranged(&self.fixture.blobs[&sha], request.header("range")),
            _ => status(404, "Not Found"),
        }
    }

    fn graphql(&self, request: &HttpRequest) -> HttpResponse {
        let body: Value = serde_json::from_slice(request.body.as_deref().unwrap_or(b"{}")).unwrap();
        let query = body["query"].as_str().unwrap_or("");
        let variables = &body["variables"];
        if variables["owner"] != "fixture" || variables["name"] != self.name.as_str() {
            let response = json!({ "data": { "repository": null }, "errors": [{ "type": "NOT_FOUND" }] });
            return HttpResponse { status: 200, headers: vec![], body: serde_json::to_vec(&response).unwrap() };
        }
        let limit = self.options.graphql_text_limit.unwrap_or(512_000);
        let mut repository = serde_json::Map::new();
        let marker = "object(oid: \"";
        for (index, _) in query.match_indices(marker) {
            let sha = &query[index + marker.len()..index + marker.len() + 40];
            let before = query[..index].trim_end().trim_end_matches(':').trim_end();
            let alias: String = before
                .chars()
                .rev()
                .take_while(|c| c.is_ascii_alphanumeric() || *c == '_')
                .collect::<Vec<_>>()
                .into_iter()
                .rev()
                .collect();
            let value = match self.fixture.blobs.get(sha) {
                None => Value::Null,
                Some(bytes) => {
                    let text = std::str::from_utf8(bytes).ok().filter(|_| !bytes.contains(&0));
                    match text {
                        None => json!({ "oid": sha, "byteSize": bytes.len(), "isBinary": true, "isTruncated": false, "text": null }),
                        Some(text) => {
                            let truncated = bytes.len() > limit;
                            let mut cut = limit.min(text.len());
                            while !text.is_char_boundary(cut) {
                                cut -= 1;
                            }
                            json!({ "oid": sha, "byteSize": bytes.len(), "isBinary": false, "isTruncated": truncated, "text": &text[..cut] })
                        }
                    }
                }
            };
            repository.insert(alias, value);
        }
        let response = json!({ "data": { "repository": repository } });
        HttpResponse { status: 200, headers: vec![], body: serde_json::to_vec(&response).unwrap() }
    }
}

impl Transport for FakeGithub {
    fn send(&self, request: HttpRequest) -> TransportFuture {
        let response = self.respond(&request);
        assert!(request.header("user-agent").is_some(), "every request sends a User-Agent");
        if request.method == Method::Post {
            assert_eq!(request.header("content-type"), Some("application/json"));
        }
        let delay = self.options.delay;
        Box::pin(async move {
            if let Some(delay) = delay {
                tokio::time::sleep(delay).await;
            }
            Ok(response)
        })
    }
}

fn classify(url: &str) -> &'static str {
    if url == GRAPHQL {
        "graphql"
    } else if url.starts_with(RAW) {
        "raw"
    } else if url.contains("/commits/") {
        "resolve"
    } else if url.contains("/git/trees/") {
        "tree"
    } else if url.contains("/git/blobs/") {
        "blob"
    } else {
        "other"
    }
}

fn status(code: u16, message: &str) -> HttpResponse {
    HttpResponse {
        status: code,
        headers: vec![],
        body: serde_json::to_vec(&json!({ "message": message })).unwrap(),
    }
}

fn ranged(bytes: &[u8], range: Option<&str>) -> HttpResponse {
    let Some(spec) = range.and_then(|range| range.strip_prefix("bytes=")) else {
        return HttpResponse { status: 200, headers: vec![], body: bytes.to_vec() };
    };
    let (start, end) = spec.split_once('-').expect("range has a dash");
    let start: usize = start.parse().expect("range start");
    let end: usize = end.parse::<usize>().expect("range end").min(bytes.len().saturating_sub(1));
    if start >= bytes.len() {
        return status(416, "Range Not Satisfiable");
    }
    HttpResponse {
        status: 206,
        headers: vec![("content-range".into(), format!("bytes {start}-{end}/{}", bytes.len()))],
        body: bytes[start..=end].to_vec(),
    }
}

/// Percent-decodes a URL path.
pub fn decode(path: &str) -> String {
    let bytes = path.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut index = 0;
    while index < bytes.len() {
        if bytes[index] == b'%' && index + 2 < bytes.len() {
            let hex = std::str::from_utf8(&bytes[index + 1..index + 3]).unwrap();
            out.push(u8::from_str_radix(hex, 16).expect("percent escape"));
            index += 3;
        } else {
            out.push(bytes[index]);
            index += 1;
        }
    }
    String::from_utf8(out).expect("decoded path is UTF-8")
}

/// Hold content responses until the test releases them. Dropping the
/// transport future also signals completion so cancellation is observable.
pub struct Gate {
    pub fake: Arc<FakeGithub>,
    pub started: tokio::sync::Notify,
    pub resume: Arc<tokio::sync::Semaphore>,
    pub stopped: Arc<tokio::sync::Notify>,
}

impl Gate {
    pub fn new(options: FakeOptions) -> Arc<Self> {
        Arc::new(Self {
            fake: FakeGithub::new("basic", options),
            started: tokio::sync::Notify::new(),
            resume: Arc::new(tokio::sync::Semaphore::new(0)),
            stopped: Arc::new(tokio::sync::Notify::new()),
        })
    }
}

struct OnDrop(Arc<tokio::sync::Notify>);

impl Drop for OnDrop {
    fn drop(&mut self) {
        self.0.notify_one();
    }
}

impl Transport for Gate {
    fn send(&self, request: HttpRequest) -> TransportFuture {
        let pause = matches!(classify(&request.url), "blob" | "raw");
        let response = self.fake.send(request);
        if !pause {
            return response;
        }
        let finished = OnDrop(self.stopped.clone());
        let permits = self.resume.clone();
        self.started.notify_one();
        Box::pin(async move {
            let _finished = finished;
            permits.acquire().await.unwrap().forget();
            response.await
        })
    }
}
