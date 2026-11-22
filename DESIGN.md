# Design: GitHub mounts for tinysandbox

Mount a GitHub repository, or one directory of it, as a read-only tinysandbox
filesystem at a commit, branch, or tag. With no ref, the mount uses the HEAD of
the repository's default branch. Mounting costs one or two API requests. Each
file's contents load on first read and are cached by blob SHA.

## Packages

| Package | Language | Runs in | Plugs into |
| --- | --- | --- | --- |
| `tinysandbox-github` (crate) | Rust | Any tinysandbox host | `Sandbox::builder().mount(...)` |
| `@tinysandbox/github` (npm) | TypeScript, zero dependencies, global `fetch` | Node ≥ 20, browsers, Workers, Convex, Deno | `@tinysandbox/js-runtime` `vfs`, `@tinysandbox/tinysandbox` `{ type: 'custom' }` |
| `{ type: 'github' }` mount | Rust crate compiled into `@tinysandbox/tinysandbox` | Node (native) | `new Sandbox({ mounts })` |

```rust
let vfs = GithubVfs::builder("danthegoodman1", "tinysandbox")
    .git_ref("v0.8.7")          // commit SHA, branch, or tag; default: default branch HEAD
    .subdir("src/vfs")          // optional
    .token(std::env::var("GITHUB_TOKEN").ok())
    .build()?;                  // no I/O; resolves on first use
let sandbox = Sandbox::builder().mount("repo", vfs).build();
```

```ts
// Native Node sandbox
new Sandbox({ mounts: { repo: { type: 'github', owner, repo, ref: 'main', token } } })

// Portable runtime
const mount = await GithubMount.open({ owner, repo, ref, token })   // resolves ref, loads tree
await mount.prefetch({ maxFileBytes: 256 * 1024 })                  // optional, enables sync reads
await engine.runFile('/index.js', { vfs: mount.runtimeVfs() })
```

## GitHub APIs

REST handles everything and works without a token. GraphQL requires a token
and serves as an optimization: it batches many file bodies into one request
for one rate-limit point.

### 1. Resolve the ref to a commit SHA

- A 40-hex SHA needs no request.
- Anything else: `GET /repos/{owner}/{repo}/commits/{ref}` with
  `Accept: application/vnd.github.sha`. The body is the bare SHA. `ref=HEAD`
  resolves the default branch, so one request covers the default case.
- Later refreshes send `If-None-Match`; a `304` costs no rate limit (verified).

The mount pins every later request to that commit SHA, so a moving branch
never mixes revisions.

### 2. List the tree

- `GET /repos/{owner}/{repo}/git/trees/{commit_sha}?recursive=1` returns
  every path with `mode`, `type`, `sha`, and blob `size` in one request.
  Sizes make `stat`, `ls -l`, and `wc -c` exact without fetching contents.
  Measured: tinysandbox (184 entries) in 0.3 s.
- The response sets `truncated: true` past 100,000 entries or 7 MB. Linux
  truncates at 71,474 entries (2 s). On truncation, fetch the root
  non-recursively, then each child tree with `recursive=1` in parallel,
  splitting again wherever a child truncates.
- A subdirectory mount resolves the subtree SHA first, then lists only that
  subtree.

### 3. Read file contents

| Path | Endpoint | When |
| --- | --- | --- |
| Single blob | `GET /repos/{o}/{r}/git/blobs/{sha}` with `Accept: application/vnd.github.raw` | Default. Raw bytes, up to 100 MB, honors `Range` (206), sends `Access-Control-Allow-Origin: *`. |
| Batched text | GraphQL `b0: object(oid: "…") { ... on Blob { text isTruncated isBinary } }`, one alias per blob | Token present; prefetch and readahead of small text files. |
| Anonymous blob | `https://raw.githubusercontent.com/{o}/{r}/{commit_sha}/{path}` | No token. CDN-served, honors `Range`, CORS `*`, and stays off the 60/hour API budget. |

GraphQL measurements: one query returning three tree levels of tinysandbox
plus 744 KB of file text cost **1 point**; the REST equivalent is about 150
requests. GraphQL returns `text: null` for binary blobs and truncates text near
512 KB (`isTruncated: true`), so those files go through the REST blob
endpoint.

Blob bodies are content-addressed: cache them forever and verify each one
against its Git SHA-1 (`blob <len>\0<bytes>`).

### 4. Hydrate a whole repository (optional, server-side)

`GET /repos/{o}/{r}/tarball/{commit_sha}` redirects to `codeload.github.com`
and streams the full tree for one API request. Use it when an agent will read
most of the repository (`grep -r` over everything). Codeload allows CORS only
for `render.githubusercontent.com`, so browsers cannot use this path.

### Alternatives considered

- **Contents API** (`/contents/{path}`) lists one directory per request, caps
  listings at 1,000 entries, and inlines only files under 1 MB. Trees plus
  blobs cover the same ground with fewer requests.
- **Git smart HTTP** (`git-upload-pack` with `filter=blob:none`) avoids REST
  limits but requires packfile and delta parsing, and github.com sends no CORS
  headers for it. It suits a later transport for very large repositories.

### Rate limits

| Credential | REST (core) | GraphQL |
| --- | --- | --- |
| None | 60/hour per IP | Unavailable |
| User token (PAT, OAuth) | 5,000/hour | 5,000 points/hour |
| GitHub App installation | 5,000–12,500/hour | Scales the same way |

Secondary limits: 900 points/minute for REST, 2,000 points/minute for
GraphQL, answered with `403` or `429`. Honor `retry-after` and
`x-ratelimit-reset`, retry with backoff up to a bound, then fail with `EIO`.

Budget for mounting by branch name and running `grep -r` over 500 small files:

| Strategy | Cost |
| --- | --- |
| REST blobs only | 502 REST requests |
| GraphQL batches of 100 | 2 REST requests + 5 GraphQL points |
| Tarball hydrate | 3 REST requests |

Send `X-GitHub-Api-Version` on every REST call and make the API, GraphQL, and
raw base URLs configurable for GitHub Enterprise Server.

## Filesystem semantics

| Git object | Mode | Presented as |
| --- | --- | --- |
| Blob | `100644`, `100755` | File with the tree's `size`; tinysandbox metadata has no mode bits, so the exec bit drops |
| Tree | `040000` | Directory |
| Submodule | `160000` | Empty directory, as after a non-recursive clone |
| Symlink | `120000` | File containing the link target, as Git does with `core.symlinks=false` |
| LFS pointer | `100644` | The pointer file; resolving through `media.githubusercontent.com` comes later |

- Writes and path mutations fail with `EACCES`, matching `S3Vfs` read-only mode.
- `404` and network failures map to `EIO`; `401` and `403` (non-rate-limit)
  map to `EACCES`. An error hook gives the host the HTTP detail an errno drops.
- Entries with non-UTF-8 names, or deeper than tinysandbox's 256-component
  limit, are skipped and reported through the same hook.
- The mount is immutable, so `VfsSnapshot` is trivial: a snapshot is the
  commit SHA and a branch shares the blob cache.

## Caching

- **Tree index:** in memory after the listing; a Linux-sized tree costs tens
  of MB in JS and less in Rust.
- **Blob cache:** byte-bounded LRU keyed by blob SHA, shareable across mounts
  and sandboxes, with single-flight fetches per SHA.
- **Persistent cache:** an optional directory in Rust; a pluggable
  `{ get(sha), put(sha, bytes) }` store in JS for Cache API, KV, or IndexedDB.
- **Readahead:** a read miss can batch the next N small sibling files into the
  same GraphQL query, because sequential tools such as `grep -r` touch
  neighbors next.
- **Large files:** above a threshold (4 MiB default), read through `Range`
  requests with a growing window, so `head -n 1 big.log` stays cheap.

## Rust implementation

- The `Vfs` trait is synchronous, and the sandbox runs slow operations on
  `spawn_blocking` threads. The client is async (`reqwest` with `rustls`) on a
  private runtime, bridged the same way as `S3Vfs::run_sdk`.
- `is_fast_path` returns true once the tree is loaded, because `stat`,
  `readdir`, and `open` then answer from memory. `is_fast_handle` returns true
  when the handle's blob is cached.
- `build()` performs no I/O; the first operation resolves the ref and loads
  the tree. `connect().await` does both eagerly for callers who want mount
  errors up front.
- A `TokenProvider` trait refreshes expiring GitHub App installation tokens.
- A default-on `tinysandbox` feature gates the `Vfs` impl, so the client, tree
  index, and cache work as a standalone GitHub reader.

## TypeScript implementation

- Plain `fetch`, no dependencies. `VfsContext.signal` becomes the fetch
  signal, so a cancelled run cancels its requests.
- One core class with two adapters, because tinysandbox exposes two JS `Vfs`
  shapes: `runtimeVfs()` for `@tinysandbox/js-runtime` (positional arguments,
  `readAt` fills a buffer) and `sandboxVfs()` for the Node binding's
  `{ type: 'custom' }` mount (request objects, `readAt` returns a `Buffer`).
- Methods return a value when memory holds the answer and a promise only on a
  cache miss. They are plain functions, not `async` functions: js-runtime fails
  synchronous guest calls (`readFileSync`, `require`) with `EAGAIN` whenever a
  method returns a promise. `prefetch()` loads files ahead of a run so those
  calls succeed.
- Browser use exposes the token to the page; document fine-grained,
  read-only tokens for that case.

## Rust and JS split

**Implement twice, share one behavior spec, and compile the Rust crate into
the Node binding as a native mount type.**

A standalone napi-rs package is the weakest option:

1. A separate `.node` addon cannot pass a Rust `Vfs` to
   `@tinysandbox/tinysandbox`'s addon. The two cdylibs share no stable ABI and
   each links its own copy of `tinysandbox` and `tokio`. The binding would
   connect through the JS custom-VFS bridge, adding two boundary crossings to
   every operation.
2. Native addons do not load in browsers, Workers, or Convex, which are
   `@tinysandbox/js-runtime`'s targets.
3. It adds a per-platform prebuild matrix for code that is HTTP, JSON, and an
   LRU.

A wasm build of the Rust crate runs everywhere but routes async `fetch`
through JS glue, adds a few hundred KB, and makes the synchronous-answer
requirement above awkward.

Each implementation is small: low thousands of lines. A shared `spec/`
directory keeps them aligned:

- Scenario files (JSON): a mount configuration, a sequence of filesystem
  operations, expected results, and expected request counts.
- Recorded HTTP fixtures that both test suites replay offline.
- A live smoke test against a pinned public commit, gated on `GITHUB_TOKEN`.

For the native mount, `tinysandbox-node` depends on `tinysandbox-github` and
adds `{ type: 'github' }`. The tinysandbox workspace needs
`[patch.crates-io] tinysandbox = { path = "." }` so both crates resolve to one
copy of `tinysandbox`.

## Proposed tinysandbox changes

1. A read-only conformance suite; the current suite exercises writes.
2. A small `tinysandbox-vfs` crate holding the trait, errno, and conformance
   suite, so backend crates build without Wasmtime.
3. One JS `Vfs` shape shared by the Node binding and js-runtime.
4. Later: a symlink file type, and a copy-on-write overlay VFS so agents can
   edit a mounted checkout.

## Milestones

1. **Rust core:** ref resolution, recursive tree with split fallback, REST
   blobs, LRU cache, `Vfs` impl, fixture tests.
2. **TypeScript package:** the same spec, both adapters, `prefetch`.
3. **Efficiency:** GraphQL batching and readahead, anonymous raw reads,
   persistent caches, token providers.
4. **Native Node mount** in `tinysandbox-node`.
5. **Extensions:** tarball hydrate, LFS, symlink following, write overlay.

## Open questions

- Symlinks: keep Git's `core.symlinks=false` presentation, or follow in-repo
  targets by default?
- Should the Rust crate stay in this repository, or move into tinysandbox
  behind a `github` feature as `s3` does?
