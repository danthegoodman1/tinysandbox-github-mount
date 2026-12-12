# Design: GitHub mounts for tinysandbox

Mount a GitHub repository, or one directory of it, as a read-only tinysandbox
filesystem at a commit, branch, or tag. With no ref, the mount uses the HEAD of
the repository's default branch. Mounting costs one or two API requests. Each
file's contents load on first read and are cached by blob SHA.

[spec/README.md](spec/README.md) is the precise contract: options, requests,
algorithms, and errno mapping. This document explains the choices behind it.

## Packages

| Package | Language | Runs in | Plugs into |
| --- | --- | --- | --- |
| `tinysandbox-github` (crate) | Rust | Any tinysandbox host | `mount_async(...)` or `mount(...)` |
| `@tinysandbox/github` (npm, `js/`) | TypeScript, zero dependencies, global `fetch` | Node ≥ 20, browsers, Workers, Convex, Deno | `@tinysandbox/js-runtime` `vfs`, `@tinysandbox/tinysandbox` `{ type: 'custom' }` |

Both implementations run the same scenarios in `spec/` against an in-process
fake GitHub, so they send the same requests and return the same results.

## GitHub APIs

REST handles everything and works without a token. GraphQL requires a token
and serves as an optimization: it batches many file bodies into one request
for one rate-limit point.

### 1. Resolve the ref to a commit SHA

- A 40-hex SHA needs no request.
- Anything else: `GET /repos/{owner}/{repo}/commits/{ref}` with
  `Accept: application/vnd.github.sha`. The body is the bare SHA. `ref=HEAD`
  resolves the default branch, so one request covers the default case. The
  endpoint also accepts abbreviated SHAs, tags, and `refs/heads/...` names.

The mount pins every later request to that commit SHA, so a moving branch
never mixes revisions.

### 2. List the tree

- `GET /repos/{owner}/{repo}/git/trees/{commit}?recursive=1` returns every
  path with `mode`, `type`, `sha`, and blob `size` in one request. Sizes make
  `stat`, `ls -l`, and `wc -c` exact without fetching contents. Measured:
  tinysandbox (184 entries) in 0.3 s.
- A subdirectory mount lists `{commit}:{subdir}` directly, also one request.
- The response sets `truncated: true` past 100,000 entries or 7 MB. Linux
  truncates at 71,474 entries (2 s). On truncation, the mount lists the tree
  non-recursively, then each child tree with `recursive=1` in parallel,
  splitting again wherever a child truncates.

### 3. Read file contents

| Path | Endpoint | When |
| --- | --- | --- |
| Batched text | GraphQL, one `object(oid: "…") { ... on Blob { text … } }` alias per blob | Token present and the file is at most 256 KiB |
| Single blob | `GET /repos/{o}/{r}/git/blobs/{sha}` with `Accept: application/vnd.github.raw` | Token present otherwise, or anonymous with raw reads disabled. Raw bytes, up to 100 MB, honors `Range` |
| Anonymous file | `https://raw.githubusercontent.com/{o}/{r}/{commit}/{path}` | No token. CDN-served, honors `Range`, stays off the 60/hour API budget |

GraphQL measurements: one query returning three tree levels of tinysandbox
plus 744 KB of file text cost **1 point**; the REST equivalent is about 150
requests. GraphQL returns `text: null` for binary blobs and truncates text near
512 KB, so those files fall back to the REST blob endpoint and leave later
batches.

A read miss batches the requested file with the next files in mount order
(readahead), because sequential tools such as `grep -r` touch neighbors next.
Running `grep -rc '' .` over the basic fixture costs 2 GraphQL queries and one
REST request for its binary file.

Blob bodies are content-addressed: they are cached without expiry and checked
against their Git SHA-1 (`blob <len>\0<bytes>`).

### Alternatives considered

- **Contents API** (`/contents/{path}`) lists one directory per request, caps
  listings at 1,000 entries, and inlines only files under 1 MB. Trees plus
  blobs cover the same ground with fewer requests.
- **Tarball** (`/tarball/{sha}`) streams a whole repository for one API
  request, but codeload allows CORS only for `render.githubusercontent.com`,
  so browsers cannot use it. It suits a later server-side hydrate mode.
- **Git smart HTTP** (`git-upload-pack` with `filter=blob:none`) avoids REST
  limits but requires packfile and delta parsing, and github.com sends no CORS
  headers for it.

### Rate limits

| Credential | REST (core) | GraphQL |
| --- | --- | --- |
| None | 60/hour per IP | Unavailable |
| User token (PAT, OAuth) | 5,000/hour | 5,000 points/hour |
| GitHub App installation | 5,000–12,500/hour | Scales the same way |

Secondary limits: 900 points/minute for REST, 2,000 points/minute for
GraphQL, answered with `403` or `429`. The mount honors `retry-after` and
`x-ratelimit-reset`, retries with exponential backoff up to `maxRetries`, and
fails with `EIO` at once when GitHub asks for a wait longer than
`maxRetryDelayMs` (10 s), so an agent never stalls for an hour.

Budget for mounting by branch name and running `grep -r` over 500 small files:

| Strategy | Cost |
| --- | --- |
| REST blobs only | 502 REST requests |
| GraphQL readahead, 17 files per batch | 2 REST requests + about 30 GraphQL points |
| `prefetch`, 100 files per batch | 2 REST requests + 5 GraphQL points |

Requests send `X-GitHub-Api-Version: 2026-03-10`. An `apiBaseUrl` of
`https://HOST/api/v3` targets GitHub Enterprise Server; the GraphQL URL
follows, and anonymous reads go through the API.

## Filesystem semantics

| Git object | Mode | Presented as |
| --- | --- | --- |
| Blob | `100644`, `100755` | File with the tree's `size`; tinysandbox metadata has no mode bits, so the exec bit drops |
| Tree | `040000` | Directory |
| Submodule | `160000` | Empty directory, as after a non-recursive clone |
| Symlink | `120000` | File containing the link target, as Git does with `core.symlinks=false` |
| LFS pointer | `100644` | The pointer file |

- Writes and path mutations fail with `EACCES`, matching `S3Vfs` read-only
  mode. Writes through an open handle fail with `EBADF`.
- A missing repository, ref, or subdirectory fails the mount with `ENOENT`; a
  rejected token with `EACCES`; network failures with `EIO`. A permanent
  failure is remembered, so later operations fail without new requests.
- An error hook receives every failed request with its HTTP status and body
  snippet, and every tree entry the mount skipped (names that cannot be
  sandbox path components, paths deeper than 255 components).
- The mount is immutable, so `VfsSnapshot` is trivial: restoring closes open
  handles, and a branch shares the mount and its caches.

## Caching

- Each listing feeds the in-memory index directly. Only a bounded set of
  listing jobs runs at a time. Sorting children assigns each directory a
  contiguous range of files for targeted prefetch.
- **Blob cache:** byte-bounded LRU keyed by blob SHA (256 MiB default),
  shareable across mounts and sandboxes. Concurrent loads of one blob share
  one request, including loads that join another read's readahead batch.
  The cache tracks each SHA through REST fallback. A reader can leave
  without cancelling another reader's transfer. After a failure a different
  mount can retry with its own source.
- Prefetch deduplicates eligible SHAs and reports actual memory residency
  at completion. `remaining` includes failed loads and evictions. No entries
  are pinned by prefetch.
- **Persistent layer:** `cache_dir` in Rust stores verified blobs as
  `{dir}/{aa}/{rest}`; `blobStore` in TypeScript takes any
  `{ get(sha), put(sha, bytes) }` store. Entries are re-verified on read.
- **Large files:** above `largeFileBytes` (4 MiB), each handle reads through
  one `Range` window that doubles on sequential reads, so `head -n 1 big.log`
  costs one small request.

## Rust implementation

- `GithubVfs` implements both `AsyncVfs` and `Vfs`. The adapters share mode
  checks, handle state, range windows and close behavior. `mount_async`
  observes `VfsContext` cancellation and deadlines during network waits.
  `mount` uses a blocking worker for cold reads and supports snapshots.
- Warm `GithubRepo` operations complete on the caller's first poll. Requests
  run on a private Tokio runtime to keep pooled connections valid across
  caller runtimes. Dropping the last caller aborts pending transfers.
  Up to eight disk jobs run on blocking threads, leaving the two network
  workers free. A filesystem call already in progress may finish.
- `is_fast_path` returns true once the tree is listed, because `stat`,
  `readdir`, and `open` then answer from memory. `is_fast_handle` returns true
  when the handle's blob is cached, and pins it so eviction cannot turn an
  inline read into a network wait.
- `build()` performs no I/O; the first operation mounts. `connect().await`
  mounts eagerly to surface errors up front.
- `GithubRepo` offers the same mount through an async API, and the default-on
  `tinysandbox` feature adds `GithubVfs`. Without the feature the crate reads
  GitHub on its own.
- A `TokenProvider` trait supplies tokens per request for expiring GitHub App
  installation tokens; a `Transport` trait replaces the HTTP client.

## TypeScript implementation

- Plain `fetch` and WebCrypto, no runtime dependencies. The final caller
  leaving a shared request aborts its fetch. Public cache and store APIs
  copy byte arrays so only the mount can borrow verified data.
- One `GithubMount` class with two adapters, because tinysandbox exposes two
  JS `Vfs` shapes: `runtimeVfs()` for `@tinysandbox/js-runtime` (positional
  arguments, `readAt` fills a buffer) and `sandboxVfs()` for the Node
  binding's `{ type: 'custom' }` mount (request objects, `readAt` returns a
  `Buffer`).
- Methods return a value when memory holds the answer and a promise only on a
  cache miss. js-runtime fails synchronous guest calls (`readFileSync`,
  `require`) with `EAGAIN` whenever a method returns a promise, so callers run
  `prefetch()` before a run that needs them.
- Browser use exposes the token to the page; the README recommends
  fine-grained, read-only tokens.

## Rust and JS split

The package is implemented twice and held together by one behavior spec. A
napi-rs binding would be the weakest option:

1. A separate `.node` addon cannot pass a Rust `Vfs` to
   `@tinysandbox/tinysandbox`'s addon. The two cdylibs share no stable ABI and
   each links its own copy of `tinysandbox` and `tokio`, so the binding would
   connect through the JS custom-VFS bridge with two boundary crossings per
   operation.
2. Native addons do not load in browsers, Workers, or Convex, which are
   `@tinysandbox/js-runtime`'s targets.
3. It adds a per-platform prebuild matrix for code that is HTTP, JSON, and an
   LRU.

A wasm build of the Rust crate runs everywhere but routes async `fetch`
through JS glue, adds a few hundred KB, and makes synchronous answers awkward.

The shared `spec/` holds fixture repositories built with Git, scenarios with
expected results and request counts, and the fake GitHub's behavior. Each
test suite implements the fake and replays every scenario.

## Next steps

1. **Native Node mount:** compile the crate into `tinysandbox-node` as
   `{ type: 'github' }`, as `s3` is today. The tinysandbox workspace needs
   `[patch.crates-io] tinysandbox = { path = "." }` so both crates resolve to
   one copy of `tinysandbox`.
2. **Server-side hydrate:** stream the tarball into the blob cache when an
   agent will read most of a repository.
3. **Ref refresh:** re-resolve with `If-None-Match`; a `304` costs no rate
   limit.
4. **LFS:** resolve pointer files through `media.githubusercontent.com`.

## Proposed tinysandbox changes

1. A read-only conformance suite; the current suite exercises writes.
2. A small `tinysandbox-vfs` crate holding the trait, errno, and conformance
   suite, so backend crates build without Wasmtime.
3. One JS `Vfs` shape shared by the Node binding and js-runtime.
4. A symlink file type, and a copy-on-write overlay VFS so agents can edit a
   mounted checkout.
