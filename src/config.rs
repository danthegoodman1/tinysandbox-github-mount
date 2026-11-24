use std::future::Future;
use std::path::PathBuf;
use std::pin::Pin;
use std::sync::Arc;
use std::time::Duration;

use crate::cache::BlobCache;
use crate::error::{ErrorKind, GithubError, GithubResult};
use crate::repo::GithubRepo;
use crate::transport::{ReqwestTransport, Transport};

/// Future returned by [`TokenProvider::token`].
pub type TokenFuture = Pin<Box<dyn Future<Output = GithubResult<String>> + Send + 'static>>;

/// Supplies the bearer token for each request, so expiring credentials such
/// as GitHub App installation tokens can refresh.
pub trait TokenProvider: Send + Sync + 'static {
    /// Returns the current token.
    fn token(&self) -> TokenFuture;
}

struct StaticToken(String);

impl TokenProvider for StaticToken {
    fn token(&self) -> TokenFuture {
        let token = self.0.clone();
        Box::pin(async move { Ok(token) })
    }
}

/// Callback that receives every failed request and every skipped tree entry.
pub type ErrorHook = Arc<dyn Fn(&GithubError) + Send + Sync>;

const DEFAULT_API: &str = "https://api.github.com";
const DEFAULT_RAW: &str = "https://raw.githubusercontent.com";

enum RawBase {
    Default,
    Url(String),
    Disabled,
}

/// Configures a GitHub mount. Building performs no I/O.
///
/// ```no_run
/// # #[cfg(feature = "tinysandbox")]
/// # fn main() -> Result<(), tinysandbox_github::GithubError> {
/// use tinysandbox_github::GithubVfs;
///
/// let vfs = GithubVfs::builder("danthegoodman1", "tinysandbox")
///     .git_ref("main")
///     .subdir("src/vfs")
///     .token(std::env::var("GITHUB_TOKEN").unwrap_or_default())
///     .build()?;
/// # let _ = vfs;
/// # Ok(())
/// # }
/// # #[cfg(not(feature = "tinysandbox"))]
/// # fn main() {}
/// ```
pub struct Builder {
    owner: String,
    repo: String,
    git_ref: String,
    subdir: Option<String>,
    token: Option<Arc<dyn TokenProvider>>,
    api_base_url: String,
    graphql_url: Option<String>,
    raw_base_url: RawBase,
    graphql: bool,
    readahead_files: usize,
    readahead_bytes: u64,
    batch_max_file_bytes: u64,
    graphql_batch_files: usize,
    graphql_batch_bytes: u64,
    large_file_bytes: u64,
    range_chunk_bytes: u64,
    cache_bytes: u64,
    cache: Option<Arc<BlobCache>>,
    cache_dir: Option<PathBuf>,
    max_retries: u32,
    retry_base_delay: Duration,
    max_retry_delay: Duration,
    concurrency: usize,
    api_version: String,
    user_agent: String,
    request_timeout: Duration,
    transport: Option<Arc<dyn Transport>>,
    on_error: Option<ErrorHook>,
}

impl Builder {
    /// Starts a mount of `owner/repo` at the default branch's HEAD.
    pub fn new(owner: impl Into<String>, repo: impl Into<String>) -> Self {
        Self {
            owner: owner.into(),
            repo: repo.into(),
            git_ref: "HEAD".to_owned(),
            subdir: None,
            token: None,
            api_base_url: DEFAULT_API.to_owned(),
            graphql_url: None,
            raw_base_url: RawBase::Default,
            graphql: true,
            readahead_files: 16,
            readahead_bytes: 1 << 20,
            batch_max_file_bytes: 256 << 10,
            graphql_batch_files: 100,
            graphql_batch_bytes: 4 << 20,
            large_file_bytes: 4 << 20,
            range_chunk_bytes: 1 << 20,
            cache_bytes: 256 << 20,
            cache: None,
            cache_dir: None,
            max_retries: 3,
            retry_base_delay: Duration::from_millis(250),
            max_retry_delay: Duration::from_secs(10),
            concurrency: 8,
            api_version: "2026-03-10".to_owned(),
            user_agent: concat!("tinysandbox-github/", env!("CARGO_PKG_VERSION")).to_owned(),
            request_timeout: Duration::from_secs(60),
            transport: None,
            on_error: None,
        }
    }

    /// Commit SHA, abbreviated SHA, branch, tag, or `refs/...` name.
    /// Defaults to `HEAD`, the default branch.
    pub fn git_ref(mut self, git_ref: impl Into<String>) -> Self {
        self.git_ref = git_ref.into();
        self
    }

    /// Mounts only this directory of the repository.
    pub fn subdir(mut self, subdir: impl Into<String>) -> Self {
        self.subdir = Some(subdir.into());
        self
    }

    /// Authenticates with a fixed token. An empty token means anonymous.
    pub fn token(mut self, token: impl Into<String>) -> Self {
        let token = token.into();
        self.token = (!token.is_empty()).then(|| Arc::new(StaticToken(token)) as Arc<dyn TokenProvider>);
        self
    }

    /// Authenticates with a token fetched before each request.
    pub fn token_provider(mut self, provider: Arc<dyn TokenProvider>) -> Self {
        self.token = Some(provider);
        self
    }

    /// REST base URL; set it for GitHub Enterprise Server
    /// (`https://HOST/api/v3`).
    pub fn api_base_url(mut self, url: impl Into<String>) -> Self {
        self.api_base_url = url.into();
        self
    }

    /// GraphQL endpoint. Defaults to `{api_base_url}/graphql`, or
    /// `https://HOST/api/graphql` for an `/api/v3` base.
    pub fn graphql_url(mut self, url: impl Into<String>) -> Self {
        self.graphql_url = Some(url.into());
        self
    }

    /// Base URL for anonymous raw reads, or `None` to read anonymous blobs
    /// through the REST API. Defaults to `https://raw.githubusercontent.com`
    /// with the default API base, otherwise `None`.
    pub fn raw_base_url(mut self, url: Option<String>) -> Self {
        self.raw_base_url = match url {
            Some(url) => RawBase::Url(url),
            None => RawBase::Disabled,
        };
        self
    }

    /// Enables GraphQL batching when a token is present. Defaults to true.
    pub fn graphql(mut self, enabled: bool) -> Self {
        self.graphql = enabled;
        self
    }

    /// Most files a read miss loads beyond the requested one. Defaults to 16.
    pub fn readahead_files(mut self, files: usize) -> Self {
        self.readahead_files = files;
        self
    }

    /// Byte budget of one readahead batch. Defaults to 1 MiB.
    pub fn readahead_bytes(mut self, bytes: u64) -> Self {
        self.readahead_bytes = bytes;
        self
    }

    /// Largest file loaded through GraphQL. Defaults to 256 KiB.
    pub fn batch_max_file_bytes(mut self, bytes: u64) -> Self {
        self.batch_max_file_bytes = bytes;
        self
    }

    /// Most files in one prefetch batch. Defaults to 100.
    pub fn graphql_batch_files(mut self, files: usize) -> Self {
        self.graphql_batch_files = files;
        self
    }

    /// Byte budget of one prefetch batch. Defaults to 4 MiB.
    pub fn graphql_batch_bytes(mut self, bytes: u64) -> Self {
        self.graphql_batch_bytes = bytes;
        self
    }

    /// Files longer than this read through ranges instead of loading whole.
    /// Defaults to 4 MiB.
    pub fn large_file_bytes(mut self, bytes: u64) -> Self {
        self.large_file_bytes = bytes;
        self
    }

    /// First range size for large files; sequential reads double it up to
    /// 8×. Defaults to 1 MiB.
    pub fn range_chunk_bytes(mut self, bytes: u64) -> Self {
        self.range_chunk_bytes = bytes;
        self
    }

    /// Size of the mount's own blob cache. Ignored with [`Builder::cache`].
    /// Defaults to 256 MiB.
    pub fn cache_bytes(mut self, bytes: u64) -> Self {
        self.cache_bytes = bytes;
        self
    }

    /// Shares a blob cache with other mounts.
    pub fn cache(mut self, cache: Arc<BlobCache>) -> Self {
        self.cache = Some(cache);
        self
    }

    /// Persists verified blobs under `dir`, keyed by SHA.
    pub fn cache_dir(mut self, dir: impl Into<PathBuf>) -> Self {
        self.cache_dir = Some(dir.into());
        self
    }

    /// Retries after the first attempt. Defaults to 3.
    pub fn max_retries(mut self, retries: u32) -> Self {
        self.max_retries = retries;
        self
    }

    /// Base of the exponential backoff. Defaults to 250 ms.
    pub fn retry_base_delay(mut self, delay: Duration) -> Self {
        self.retry_base_delay = delay;
        self
    }

    /// Longest wait before a retry; a longer rate-limit wait fails at once.
    /// Defaults to 10 s.
    pub fn max_retry_delay(mut self, delay: Duration) -> Self {
        self.max_retry_delay = delay;
        self
    }

    /// Most requests in flight for listings and prefetch. Defaults to 8.
    pub fn concurrency(mut self, concurrency: usize) -> Self {
        self.concurrency = concurrency;
        self
    }

    /// `X-GitHub-Api-Version` header value. Defaults to `2026-03-10`.
    pub fn api_version(mut self, version: impl Into<String>) -> Self {
        self.api_version = version.into();
        self
    }

    /// `User-Agent` header value.
    pub fn user_agent(mut self, user_agent: impl Into<String>) -> Self {
        self.user_agent = user_agent.into();
        self
    }

    /// Timeout of each request with the default transport. Defaults to 60 s.
    pub fn request_timeout(mut self, timeout: Duration) -> Self {
        self.request_timeout = timeout;
        self
    }

    /// Replaces the HTTP transport.
    pub fn transport(mut self, transport: Arc<dyn Transport>) -> Self {
        self.transport = Some(transport);
        self
    }

    /// Receives every failed request and every skipped tree entry.
    pub fn on_error(mut self, hook: impl Fn(&GithubError) + Send + Sync + 'static) -> Self {
        self.on_error = Some(Arc::new(hook));
        self
    }

    /// Builds a [`GithubRepo`] without I/O; the first operation mounts it.
    pub fn build_repo(self) -> GithubResult<GithubRepo> {
        let (config, cache) = self.into_config()?;
        Ok(GithubRepo::new(config, cache))
    }

    /// Builds a [`GithubRepo`] and mounts it, surfacing mount errors here.
    pub async fn connect_repo(self) -> GithubResult<GithubRepo> {
        let repo = self.build_repo()?;
        repo.connect().await?;
        Ok(repo)
    }

    /// Builds a [`crate::GithubVfs`] without I/O; the first operation mounts it.
    #[cfg(feature = "tinysandbox")]
    pub fn build(self) -> GithubResult<crate::GithubVfs> {
        Ok(crate::GithubVfs::new(self.build_repo()?))
    }

    /// Builds a [`crate::GithubVfs`] and mounts it, surfacing mount errors here.
    #[cfg(feature = "tinysandbox")]
    pub async fn connect(self) -> GithubResult<crate::GithubVfs> {
        Ok(crate::GithubVfs::new(self.connect_repo().await?))
    }

    fn into_config(self) -> GithubResult<(Config, Arc<BlobCache>)> {
        let invalid = |message: &str| GithubError::new(ErrorKind::InvalidInput, message);
        for (name, value) in [("owner", &self.owner), ("repo", &self.repo)] {
            if value.is_empty() || value.contains('/') {
                return Err(invalid(&format!("{name} must be one non-empty path segment")));
            }
        }
        if self.git_ref.is_empty() {
            return Err(invalid("ref must be non-empty"));
        }
        if self.range_chunk_bytes == 0 {
            return Err(invalid("range_chunk_bytes must be positive"));
        }
        if self.concurrency == 0 || self.graphql_batch_files == 0 {
            return Err(invalid("concurrency and graphql_batch_files must be positive"));
        }
        let subdir = match self.subdir.as_deref().map(normalize_subdir) {
            Some(Some(subdir)) => Some(subdir),
            Some(None) => return Err(invalid("subdir must not contain '.' or '..' components")),
            None => None,
        };
        let subdir = subdir.filter(|subdir| !subdir.is_empty());

        let api_base_url = self.api_base_url.trim_end_matches('/').to_owned();
        let graphql_url = match self.graphql_url {
            Some(url) => url,
            None => match api_base_url.strip_suffix("/api/v3") {
                Some(host) => format!("{host}/api/graphql"),
                None => format!("{api_base_url}/graphql"),
            },
        };
        let raw_base_url = match self.raw_base_url {
            RawBase::Url(url) => Some(url.trim_end_matches('/').to_owned()),
            RawBase::Disabled => None,
            RawBase::Default => (api_base_url == DEFAULT_API).then(|| DEFAULT_RAW.to_owned()),
        };
        let transport = match self.transport {
            Some(transport) => transport,
            None => Arc::new(
                ReqwestTransport::new(self.request_timeout)
                    .map_err(|err| GithubError::new(ErrorKind::Transport, err.0))?,
            ),
        };
        let cache = self
            .cache
            .unwrap_or_else(|| Arc::new(BlobCache::new(self.cache_bytes)));

        Ok((
            Config {
                owner: self.owner,
                repo: self.repo,
                git_ref: self.git_ref,
                subdir,
                token: self.token,
                api_base_url,
                graphql_url,
                raw_base_url,
                graphql: self.graphql,
                readahead_files: self.readahead_files,
                readahead_bytes: self.readahead_bytes,
                batch_max_file_bytes: self.batch_max_file_bytes,
                graphql_batch_files: self.graphql_batch_files,
                graphql_batch_bytes: self.graphql_batch_bytes,
                large_file_bytes: self.large_file_bytes,
                range_chunk_bytes: self.range_chunk_bytes,
                cache_dir: self.cache_dir,
                max_retries: self.max_retries,
                retry_base_delay: self.retry_base_delay,
                max_retry_delay: self.max_retry_delay,
                concurrency: self.concurrency,
                api_version: self.api_version,
                user_agent: self.user_agent,
                transport,
                on_error: self.on_error,
            },
            cache,
        ))
    }
}

/// Strips surrounding and repeated slashes; `None` for `.` or `..`.
fn normalize_subdir(subdir: &str) -> Option<String> {
    let mut parts = Vec::new();
    for part in subdir.split('/') {
        match part {
            "" => {}
            "." | ".." => return None,
            part => parts.push(part),
        }
    }
    Some(parts.join("/"))
}

pub(crate) struct Config {
    pub owner: String,
    pub repo: String,
    pub git_ref: String,
    pub subdir: Option<String>,
    pub token: Option<Arc<dyn TokenProvider>>,
    pub api_base_url: String,
    pub graphql_url: String,
    pub raw_base_url: Option<String>,
    pub graphql: bool,
    pub readahead_files: usize,
    pub readahead_bytes: u64,
    pub batch_max_file_bytes: u64,
    pub graphql_batch_files: usize,
    pub graphql_batch_bytes: u64,
    pub large_file_bytes: u64,
    /// Read only by the tinysandbox adapter's range windows.
    #[cfg_attr(not(feature = "tinysandbox"), allow(dead_code))]
    pub range_chunk_bytes: u64,
    pub cache_dir: Option<PathBuf>,
    pub max_retries: u32,
    pub retry_base_delay: Duration,
    pub max_retry_delay: Duration,
    pub concurrency: usize,
    pub api_version: String,
    pub user_agent: String,
    pub transport: Arc<dyn Transport>,
    pub on_error: Option<ErrorHook>,
}

impl Config {
    pub fn has_token(&self) -> bool {
        self.token.is_some()
    }

    pub fn uses_graphql(&self) -> bool {
        self.graphql && self.has_token()
    }

    /// Anonymous reads go through raw URLs when a raw base is configured.
    pub fn uses_raw(&self) -> bool {
        !self.has_token() && self.raw_base_url.is_some()
    }

    pub fn report(&self, error: &GithubError) {
        if let Some(hook) = &self.on_error {
            hook(error);
        }
    }
}
