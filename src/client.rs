//! GitHub REST, raw, and GraphQL requests with retries.

use std::sync::Arc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use percent_encoding::{AsciiSet, NON_ALPHANUMERIC, utf8_percent_encode};
use serde::Deserialize;

use crate::config::Config;
use crate::error::{ErrorKind, GithubError, GithubResult};
use crate::oid::Oid;
use crate::transport::{HttpRequest, HttpResponse, Method};
use crate::tree::FileInfo;

/// Characters kept literal in a path segment: RFC 3986 unreserved.
const SEGMENT: &AsciiSet = &NON_ALPHANUMERIC
    .remove(b'-')
    .remove(b'.')
    .remove(b'_')
    .remove(b'~');

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Kind {
    Resolve,
    Tree,
    Blob,
    Raw,
    Graphql,
}

impl Kind {
    fn uses_api_headers(self) -> bool {
        matches!(self, Self::Resolve | Self::Tree | Self::Blob)
    }
}

pub(crate) struct TreeListing {
    pub truncated: bool,
    pub entries: Vec<TreeEntry>,
}

#[derive(Debug, Deserialize)]
pub(crate) struct TreeEntry {
    pub path: String,
    pub mode: String,
    #[serde(rename = "type")]
    pub kind: String,
    #[serde(deserialize_with = "deserialize_oid")]
    pub sha: Oid,
    #[serde(default)]
    pub size: Option<u64>,
}

fn deserialize_oid<'de, D: serde::Deserializer<'de>>(deserializer: D) -> Result<Oid, D::Error> {
    let hex = <&str>::deserialize(deserializer)?;
    Oid::from_hex(hex).ok_or_else(|| serde::de::Error::custom("invalid tree object ID"))
}

#[derive(Deserialize)]
struct TreeJson {
    #[serde(default)]
    truncated: bool,
    tree: Vec<TreeEntry>,
}

#[derive(Deserialize)]
struct GraphqlBlobJson {
    #[serde(rename = "isBinary")]
    is_binary: Option<bool>,
    #[serde(rename = "isTruncated")]
    is_truncated: Option<bool>,
    text: Option<String>,
}

/// One alias of a GraphQL batch.
pub(crate) enum GraphqlBlob {
    /// Verified text.
    Text(Vec<u8>),
    /// Binary or truncated: never batch this blob again.
    Ineligible,
    /// Missing or failed verification.
    Missing,
}

/// Byte range, end exclusive.
#[derive(Debug, Clone, Copy)]
pub(crate) struct Range {
    pub start: u64,
    pub end: u64,
}

impl Range {
    fn matches(self, header: &str, len: u64) -> bool {
        let Some((unit, span)) = header.trim().split_once(' ') else {
            return false;
        };
        let Some((bounds, total)) = span.split_once('/') else {
            return false;
        };
        let Some((start, end)) = bounds.split_once('-') else {
            return false;
        };
        unit.eq_ignore_ascii_case("bytes")
            && start.parse() == Ok(self.start)
            && end.parse() == Ok(self.end - 1)
            && (total == "*" || total.parse() == Ok(len))
    }
}

pub(crate) struct Client {
    config: Arc<Config>,
}

impl Client {
    pub fn new(config: Arc<Config>) -> Self {
        Self { config }
    }

    fn repo_url(&self) -> String {
        format!(
            "{}/repos/{}/{}",
            self.config.api_base_url,
            encode_segment(&self.config.owner),
            encode_segment(&self.config.repo)
        )
    }

    /// Resolves `git_ref` to a commit SHA.
    pub async fn resolve(&self, git_ref: &str) -> GithubResult<String> {
        let url = format!("{}/commits/{}", self.repo_url(), encode_path(git_ref));
        let response = self
            .send(Kind::Resolve, get(url, "application/vnd.github.sha"))
            .await?;
        match response.status {
            200 => {
                let sha = String::from_utf8_lossy(&response.body).trim().to_owned();
                if crate::oid::is_full_sha(&sha) {
                    Ok(sha)
                } else {
                    Err(self.fail(GithubError::new(
                        ErrorKind::InvalidResponse,
                        format!("ref {git_ref:?} resolved to {sha:?}, which is not a commit SHA"),
                    )))
                }
            }
            404 => Err(self.fail(
                GithubError::new(
                    ErrorKind::NotFound,
                    format!(
                        "repository {}/{} not found (private repositories need a token)",
                        self.config.owner, self.config.repo
                    ),
                )
                .with_status(404),
            )),
            422 => Err(self.fail(
                GithubError::new(ErrorKind::NotFound, format!("ref {git_ref:?} not found")).with_status(422),
            )),
            _ => Err(self.fail(status_error(&response, "resolve ref"))),
        }
    }

    /// Lists a tree-ish, optionally recursively.
    pub async fn tree(&self, treeish: &str, recursive: bool) -> GithubResult<TreeListing> {
        let mut url = format!("{}/git/trees/{treeish}", self.repo_url());
        if recursive {
            url.push_str("?recursive=1");
        }
        let response = self
            .send(Kind::Tree, get(url, "application/vnd.github+json"))
            .await?;
        match response.status {
            200 => {
                let json: TreeJson = serde_json::from_slice(&response.body).map_err(|err| {
                    self.fail(GithubError::new(
                        ErrorKind::InvalidResponse,
                        format!("tree {treeish}: malformed listing: {err}"),
                    ))
                })?;
                if (!recursive && json.truncated)
                    || json.tree.iter().any(|e| {
                        e.kind == "blob"
                            && match e.size {
                                None => true,
                                Some(0) => e.sha != Oid::for_blob(b""),
                                Some(_) => false,
                            }
                    })
                {
                    return Err(self.fail(GithubError::new(
                        ErrorKind::InvalidResponse,
                        format!("tree {treeish}: incomplete listing"),
                    )));
                }
                Ok(TreeListing {
                    truncated: json.truncated,
                    entries: json.tree,
                })
            }
            404 => Err(self.fail(
                GithubError::new(ErrorKind::NotFound, format!("tree {treeish} not found")).with_status(404),
            )),
            422 => Err(self.fail(
                GithubError::new(ErrorKind::NotADirectory, format!("{treeish} is not a tree"))
                    .with_status(422),
            )),
            _ => Err(self.fail(status_error(&response, "list tree"))),
        }
    }

    /// Tree-ish for the mount root at `commit`.
    pub fn root_treeish(&self, commit: &str) -> String {
        match &self.config.subdir {
            Some(subdir) => format!("{commit}:{}", encode_path(subdir)),
            None => commit.to_owned(),
        }
    }

    /// Verify complete bodies even if a server ignored Range.
    pub async fn content(
        &self,
        commit: &str,
        file: &FileInfo,
        range: Option<Range>,
    ) -> GithubResult<Vec<u8>> {
        let config = &self.config;
        let (kind, mut request) =
            if let Some(base) = config.raw_base_url.as_ref().filter(|_| config.uses_raw()) {
                let path = match &config.subdir {
                    Some(dir) => format!("{dir}/{}", file.path),
                    None => file.path.to_string(),
                };
                let url = format!(
                    "{base}/{}/{}/{commit}/{}",
                    encode_segment(&config.owner),
                    encode_segment(&config.repo),
                    encode_path(&path)
                );
                (
                    Kind::Raw,
                    HttpRequest {
                        method: Method::Get,
                        url,
                        headers: vec![],
                        body: None,
                    },
                )
            } else {
                let url = format!("{}/git/blobs/{}", self.repo_url(), file.oid);
                (Kind::Blob, get(url, "application/vnd.github.raw"))
            };
        add_range(&mut request, range);
        let response = self.send(kind, request).await?;
        let invalid = |reason: &str| {
            self.fail(
                GithubError::new(ErrorKind::InvalidResponse, format!("/{}: {reason}", file.path))
                    .with_status(response.status),
            )
        };
        match (response.status, range) {
            (200, _) => {}
            (206, Some(span)) => {
                if response.body.len() as u64 != span.end - span.start
                    || !response
                        .header("content-range")
                        .is_some_and(|h| span.matches(h, file.len))
                {
                    return Err(invalid("inconsistent partial response"));
                }
                if span.start != 0 || span.end != file.len {
                    return Ok(response.body);
                }
            }
            (401 | 403, _) => return Err(self.fail(status_error(&response, &file.path))),
            _ => return Err(invalid("unexpected HTTP response")),
        }
        let body = response.body;
        if body.len() as u64 != file.len || Oid::for_blob(&body) != file.oid {
            return Err(self.fail(GithubError::new(
                ErrorKind::Integrity,
                format!("/{} does not match blob {}", file.path, file.oid),
            )));
        }
        if let Some(span) = range
            && (span.start != 0 || span.end != file.len)
        {
            return Ok(body[span.start as usize..span.end as usize].to_vec());
        }
        Ok(body)
    }

    /// Fetches the text of each blob in one GraphQL query. The result aligns
    /// with `oids`.
    pub async fn graphql_blobs(&self, oids: &[Oid]) -> GithubResult<Vec<GraphqlBlob>> {
        let mut query = String::from(
            "query($owner: String!, $name: String!) { repository(owner: $owner, name: $name) {",
        );
        for (index, oid) in oids.iter().enumerate() {
            query.push_str(&format!(
                " b{index}: object(oid: \"{oid}\") {{ ... on Blob {{ oid byteSize isBinary isTruncated text }} }}"
            ));
        }
        query.push_str(" } }");
        let body = serde_json::json!({
            "query": query,
            "variables": { "owner": self.config.owner, "name": self.config.repo },
        });
        let request = HttpRequest {
            method: Method::Post,
            url: self.config.graphql_url.clone(),
            headers: vec![("Content-Type".to_owned(), "application/json".to_owned())],
            body: Some(serde_json::to_vec(&body).expect("query serializes")),
        };
        let response = self.send(Kind::Graphql, request).await?;
        if response.status != 200 {
            return Err(self.fail(status_error(&response, "GraphQL batch")));
        }
        let json: serde_json::Value = serde_json::from_slice(&response.body).map_err(|err| {
            self.fail(GithubError::new(
                ErrorKind::InvalidResponse,
                format!("GraphQL batch: malformed response: {err}"),
            ))
        })?;
        let Some(repository) = json.pointer("/data/repository").filter(|value| value.is_object()) else {
            let detail = json
                .get("errors")
                .map(|errors| errors.to_string())
                .unwrap_or_else(|| "no repository in response".to_owned());
            return Err(self.fail(GithubError::new(
                ErrorKind::InvalidResponse,
                format!("GraphQL batch: {detail}"),
            )));
        };
        Ok(oids
            .iter()
            .enumerate()
            .map(|(index, oid)| {
                let Some(value) = repository.get(format!("b{index}")).filter(|v| !v.is_null()) else {
                    return GraphqlBlob::Missing;
                };
                let Ok(blob) = serde_json::from_value::<GraphqlBlobJson>(value.clone()) else {
                    return GraphqlBlob::Missing;
                };
                if blob.is_binary != Some(false) || blob.is_truncated != Some(false) {
                    return GraphqlBlob::Ineligible;
                }
                match blob.text {
                    Some(text) if Oid::for_blob(text.as_bytes()) == *oid => {
                        GraphqlBlob::Text(text.into_bytes())
                    }
                    Some(_) => GraphqlBlob::Ineligible,
                    None => GraphqlBlob::Ineligible,
                }
            })
            .collect())
    }

    async fn send(&self, kind: Kind, mut request: HttpRequest) -> GithubResult<HttpResponse> {
        request
            .headers
            .push(("User-Agent".to_owned(), self.config.user_agent.clone()));
        if kind.uses_api_headers() {
            request.headers.push((
                "X-GitHub-Api-Version".to_owned(),
                self.config.api_version.clone(),
            ));
        }
        if kind != Kind::Raw
            && let Some(provider) = &self.config.token {
                let token = provider.token().await.inspect_err(|err| self.config.report(err))?;
                request
                    .headers
                    .push(("Authorization".to_owned(), format!("Bearer {token}")));
            }

        let mut retry = 0u32;
        loop {
            let (error, delay) = match self.config.transport.send(request.clone()).await {
                Ok(response) => match retry_delay(&response, retry, self.config.retry_base_delay) {
                    None => return Ok(response),
                    Some(delay) => {
                        let rate_limited = matches!(response.status, 403 | 429);
                        let kind = if rate_limited {
                            ErrorKind::RateLimited
                        } else {
                            ErrorKind::InvalidResponse
                        };
                        let error = GithubError::new(
                            kind,
                            format!("{} {}: {}", method_name(request.method), request.url, snippet(&response.body)),
                        )
                        .with_status(response.status);
                        (error, delay)
                    }
                },
                Err(err) => (
                    GithubError::new(
                        ErrorKind::Transport,
                        format!("{} {}: {err}", method_name(request.method), request.url),
                    ),
                    self.config.retry_base_delay.saturating_mul(1 << retry.min(20)),
                ),
            };
            if retry >= self.config.max_retries || delay > self.config.max_retry_delay {
                return Err(self.fail(error));
            }
            if !delay.is_zero() {
                tokio::time::sleep(delay).await;
            }
            retry += 1;
        }
    }

    fn fail(&self, error: GithubError) -> GithubError {
        self.config.report(&error);
        error
    }
}

fn get(url: String, accept: &str) -> HttpRequest {
    HttpRequest {
        method: Method::Get,
        url,
        headers: vec![("Accept".to_owned(), accept.to_owned())],
        body: None,
    }
}

fn add_range(request: &mut HttpRequest, range: Option<Range>) {
    if let Some(range) = range {
        request.headers.push((
            "Range".to_owned(),
            format!("bytes={}-{}", range.start, range.end - 1),
        ));
    }
}

/// Returns the wait before retrying, or `None` when the response is final.
fn retry_delay(response: &HttpResponse, retry: u32, base: Duration) -> Option<Duration> {
    match response.status {
        429 | 500 | 502 | 503 | 504 => {}
        403 if is_rate_limit(response) => {}
        _ => return None,
    };
    if let Some(seconds) = response
        .header("retry-after")
        .and_then(|value| value.trim().parse::<u64>().ok())
    {
        return Some(Duration::from_secs(seconds));
    }
    if response.header("x-ratelimit-remaining").map(str::trim) == Some("0")
        && let Some(reset) = response
            .header("x-ratelimit-reset")
            .and_then(|value| value.trim().parse::<u64>().ok())
    {
        let now = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_secs();
        return Some(Duration::from_secs(reset.saturating_sub(now)));
    }
    Some(base.saturating_mul(1 << retry.min(20)))
}

fn is_rate_limit(response: &HttpResponse) -> bool {
    response.header("x-ratelimit-remaining").map(str::trim) == Some("0")
        || response.header("retry-after").is_some()
        || String::from_utf8_lossy(&response.body)
            .to_ascii_lowercase()
            .contains("rate limit")
}

fn status_error(response: &HttpResponse, what: &str) -> GithubError {
    let kind = match response.status {
        401 | 403 => ErrorKind::PermissionDenied,
        404 => ErrorKind::NotFound,
        _ => ErrorKind::InvalidResponse,
    };
    GithubError::new(kind, format!("{what}: {}", snippet(&response.body))).with_status(response.status)
}

fn snippet(body: &[u8]) -> String {
    let text = String::from_utf8_lossy(body);
    let mut snippet: String = text.chars().take(200).collect();
    if snippet.len() < text.len() {
        snippet.push('…');
    }
    snippet
}

fn method_name(method: Method) -> &'static str {
    match method {
        Method::Get => "GET",
        Method::Post => "POST",
    }
}

fn encode_segment(segment: &str) -> String {
    utf8_percent_encode(segment, SEGMENT).to_string()
}

/// Encodes each `/`-separated segment, keeping the separators.
pub(crate) fn encode_path(path: &str) -> String {
    path.split('/').map(encode_segment).collect::<Vec<_>>().join("/")
}
