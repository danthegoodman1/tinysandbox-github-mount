# Shared behavior spec

The Rust crate and the TypeScript package implement the same mount. This
directory holds the contract both test suites run:

- `fixtures/*.json`: repositories built with real git by
  `generate-fixtures.mjs` (fixed dates, so SHAs are stable).
- `scenarios/*.json`: mount options, filesystem operations, expected results,
  and expected request counts.
- This file: the requests a mount sends, the fake GitHub each test suite
  implements, and the algorithms that make request counts deterministic.

## Options

| JSON / TypeScript | Rust builder | Default |
| --- | --- | --- |
| `owner`, `repo` | `GithubVfs::builder(owner, repo)` | required |
| `ref` | `git_ref` | `HEAD` (the default branch) |
| `subdir` | `subdir` | repository root |
| `token` | `token` | none |
| `apiBaseUrl` | `api_base_url` | `https://api.github.com` |
| `graphqlUrl` | `graphql_url` | `{apiBaseUrl}/graphql`; an `apiBaseUrl` ending in `/api/v3` maps to `/api/graphql` |
| `rawBaseUrl` | `raw_base_url` | `https://raw.githubusercontent.com` with the default `apiBaseUrl`, otherwise `null`; `null` disables raw reads |
| `graphql` | `graphql` | `true` (used only with a token) |
| `readaheadFiles` | `readahead_files` | 16 |
| `readaheadBytes` | `readahead_bytes` | 1 MiB |
| `batchMaxFileBytes` | `batch_max_file_bytes` | 256 KiB |
| `graphqlBatchFiles` | `graphql_batch_files` | 100 |
| `graphqlBatchBytes` | `graphql_batch_bytes` | 4 MiB |
| `largeFileBytes` | `large_file_bytes` | 4 MiB |
| `rangeChunkBytes` | `range_chunk_bytes` | 1 MiB |
| `cacheBytes` | `cache_bytes` | 256 MiB |
| `maxRetries` | `max_retries` | 3 |
| `retryBaseDelayMs` | `retry_base_delay` | 250 ms |
| `maxRetryDelayMs` | `max_retry_delay` | 10 s |
| `concurrency` | `concurrency` | 8 |
| `apiVersion` | `api_version` | `2026-03-10` |

## Requests

Every request belongs to one kind; scenarios count requests by kind.

| Kind | Request | Headers |
| --- | --- | --- |
| `resolve` | `GET {apiBaseUrl}/repos/{owner}/{repo}/commits/{ref}` | `Accept: application/vnd.github.sha` |
| `tree` | `GET {apiBaseUrl}/repos/{owner}/{repo}/git/trees/{treeish}` with optional `?recursive=1` | `Accept: application/vnd.github+json` |
| `blob` | `GET {apiBaseUrl}/repos/{owner}/{repo}/git/blobs/{sha}` | `Accept: application/vnd.github.raw`, optional `Range` |
| `raw` | `GET {rawBaseUrl}/{owner}/{repo}/{commit}/{path}` | optional `Range` |
| `graphql` | `POST {graphqlUrl}` with JSON `{ query, variables: { owner, name } }` | `Content-Type: application/json` |

- `resolve`, `tree`, and `blob` send `X-GitHub-Api-Version: {apiVersion}`.
- With a token, `resolve`, `tree`, `blob`, and `graphql` send
  `Authorization: Bearer {token}`. `raw` never sends it.
- Path segments (`ref`, `subdir`, file paths) are percent-encoded one segment
  at a time; `/` separators stay literal. Owner and repo are encoded whole.
- `treeish` is the commit SHA, `{commit}:{subdir}` for a subdirectory mount
  (the colon stays literal), or a tree SHA.
- `Range` is `bytes={start}-{endInclusive}`.

### GraphQL batch query

Aliases are `b0`, `b1`, … in batch order:

```graphql
query($owner: String!, $name: String!) { repository(owner: $owner, name: $name) { b0: object(oid: "<sha>") { ... on Blob { oid byteSize isBinary isTruncated text } } b1: object(oid: "<sha>") { ... on Blob { oid byteSize isBinary isTruncated text } } } }
```

A blob counts as fetched only when `text` is non-null, `isBinary` and
`isTruncated` are false, and the UTF-8 bytes of `text` hash to the blob SHA.

## Mount algorithm

1. **Resolve.** A `ref` of 40 lowercase hex characters is the commit; no
   request. Otherwise one `resolve` request; the body is the commit SHA.
2. **List.** `tree` with `{treeish}?recursive=1`. When the response has
   `truncated: true`, discard it, list the same tree without `recursive`, then
   list each child tree by SHA with `?recursive=1`, applying this step again
   to any child that truncates. Children are listed in readdir order, at most
   `concurrency` at a time; counts do not depend on concurrency.
   A truncated non-recursive listing, invalid object ID or missing blob size
   fails the mount with `EIO`. Stop scheduling siblings on failure.
3. **Index.** Map entries by mode:

   | Mode | Entry |
   | --- | --- |
   | `100644`, `100755`, `120000` | file of the blob's `size` (a symlink's content is its target path) |
   | `040000` | directory |
   | `160000` | empty directory |

   Skip names that are empty, `.`, `..`, or contain `/` or NUL, and paths
   deeper than 255 components (a tinysandbox path holds 256, and the mount
   name takes one). The error hook receives each skipped entry.

Mount failures map to errno:

| Response | Errno |
| --- | --- |
| `404` from `resolve` or the root `tree`; `422` from `resolve` or a whole-repository root `tree` | `ENOENT` |
| `422` from a subdirectory root `tree` | `ENOTDIR` |
| Any failure listing a child tree by SHA | `EIO` |
| `401`, or `403` that is not a rate limit | `EACCES` |
| Exhausted retries, transport failure, malformed response | `EIO` |

## Filesystem operations

- Paths are absolute. Normalize by dropping empty and `.` components and
  popping on `..`, contained at the root. A relative path is `EINVAL`.
- `readdir` returns entries sorted by name in UTF-8 byte order. Directory
  `len` is 0.
- A path that passes through a file is `ENOTDIR`; a missing path is `ENOENT`.
- `open` checks the mode first: neither read nor write, or truncate or append
  without write, is `EINVAL`. For an existing path: `createNew` is `EEXIST`, a
  directory is `EISDIR`, and write, truncate, or append is `EACCES`; anything
  else opens a read-only handle. For a missing path: `create` is `EACCES`,
  otherwise `ENOENT`.
- `mkdir`, `rmdir`, `unlink`, and `rename` are `EACCES`.
- `writeAt` and `truncate` on an open handle are `EBADF`; any operation on an
  unknown handle is `EBADF`.
- `readAt` past the end returns 0. Read failures are `EIO`, or `EACCES` for
  `401`/`403`.

## Reading

**Mount order** is a depth-first pre-order walk that visits each directory's
children in readdir order. Readahead and prefetch use it.

- A file of `len` 0 must have the empty Git blob SHA and never issues a request.
  A conflicting size for the same SHA in a cache hit or prefetch selection is
  invalid metadata and fails the operation with `EIO`.
- **Small file** (`len <= largeFileBytes`): the first read loads the whole blob
  into the shared cache, keyed by SHA. Concurrent loads of one SHA share one
  request across mounts using the same cache. A failed load on another
  mount lets the waiter try its own source. Cancellation detaches a caller,
  and the last caller leaving cancels the transfer. Check each complete
  body against the tree size and Git SHA. A mismatch is `EIO`.
  - **With a token and `graphql`,** a blob is *batchable* when its `len` is
    at most `batchMaxFileBytes` and no earlier batch returned it as binary,
    truncated, or with text that fails its hash. Loading a batchable blob sends one GraphQL batch: the requested
    blob, then later files in mount order. A later file is skipped when it is
    cached, loading, of `len` 0, larger than `largeFileBytes`, or not
    batchable. The scan stops after `readaheadFiles` files join or at the
    first file that would push the batch's total `len` past `readaheadBytes`.
    A requested blob the batch did not fetch, or a failed GraphQL request,
    falls back to a single `blob` request. Check the persistent cache for
    neighbors before sending aliases. Admit the requested blob last so
    speculative reads cannot evict it immediately.
  - **Otherwise,** one `blob` request with a token or when `rawBaseUrl` is
    `null`; one `raw` request when anonymous.
- **Large file** (`len > largeFileBytes`): each handle keeps one window of
  bytes. A read outside the window fetches a range starting at the read
  offset. Its size is `rangeChunkBytes`, or double the previous window's size
  (capped at 8 × `rangeChunkBytes`) when the read starts exactly where the
  previous window ended. Ranges are clipped to the file. They use the same
  endpoint choice as whole blobs (never GraphQL). A 206 must match the requested length,
  offset and inclusive end in `Content-Range`. The total must match the tree
  size or be `*`. Only a CORS-filtered response can omit that header.
  Partial spans cannot be hash-checked. A 200 must be the complete file and
  pass size and Git SHA checks before slicing. A mismatch is `EIO`.
- **Prefetch** (`path` default `/`, `maxFileBytes` default
  `batchMaxFileBytes`, capped at `largeFileBytes`) loads every uncached file
  under `path`, in mount order, of non-zero `len` up to `maxFileBytes`. With
  GraphQL, batchable files go in consecutive batches of at most
  `graphqlBatchFiles` and `graphqlBatchBytes` total `len` (a batch always
  holds at least one file); other files, and blobs a batch did not fetch, fall
  back to single requests after the batches. Deduplicate by SHA before
  batching and join pending work. Keep ownership through REST fallback.
  At most `min(2, concurrency)` GraphQL batches or `concurrency` singles
  run at once per prefetch. Without GraphQL each missing SHA costs one
  request.
  - Count each eligible SHA once. `files` and `bytes` include only blobs
    absent at the start and resident in memory at completion.
  - `failed` counts load failures. A failed load reaches the error hook
    without rejecting the prefetch. `remaining` counts every eligible SHA
    absent at completion, including evictions and capacity misses.
  - `remaining === 0` means synchronous reads of the selected files are
    ready until eviction. Aborting a prefetch rejects even for an empty
    selection.

## Retries

A transport failure, including an interrupted response body, is retryable.
Retryable HTTP responses include `500`, `502`, `503`,
`504`, `429`, or a `403` that is a rate limit (`x-ratelimit-remaining: 0`, a
`retry-after` header, or a body mentioning `rate limit`).

The delay before retry `n` (starting at 0) is `retry-after` seconds when
present; else the time until `x-ratelimit-reset` when
`x-ratelimit-remaining` is `0`; else `retryBaseDelayMs × 2^n`. A delay longer
than `maxRetryDelayMs` fails at once. After `maxRetries` retries the request
fails. Failures are not cached; the next operation tries again.

## Fake GitHub

Each test suite serves the fixtures through an in-process fake transport.

- Owner `fixture`; the repository name is the fixture's file name. Any other
  owner or repository returns `404`.
- `resolve`: `HEAD` maps to `defaultBranch`; a name matches `branches`, then
  `tags`; `refs/heads/{name}` and `refs/tags/{name}` match their table; a hex
  prefix of at least 7 characters matches a unique commit. The body is the
  SHA as text. Unknown refs return `422`. A wrong `Accept` returns `415`.
- `tree`: resolves a commit SHA, a tree SHA, or `{commit}:{path}`. A path to
  a blob returns `422`; a missing path returns `404`. The response is
  `{ sha, truncated, tree: [{ path, mode, type, sha, size? }] }`, with `size`
  on blobs. Recursive listings are pre-order in stored tree order with paths
  relative to the listed tree. A recursive listing longer than
  `fake.truncateRecursiveAbove` returns only that many entries and
  `truncated: true`.
- `blob` and `raw`: return the bytes, honoring `Range` with `206` and
  `Content-Range: bytes {start}-{end}/{size}`. `raw` resolves `{commit}/{path}`
  against the commit's tree. Unknown objects return `404`. A `blob` request
  without `Accept: application/vnd.github.raw` returns `415`.
- `graphql`: requires a token (`401` otherwise). Each alias returns `null` for
  an unknown SHA, otherwise `oid`, `byteSize`, `isBinary` (contains NUL or is
  invalid UTF-8; then `text` is `null`), and `isTruncated` with `text` cut to
  `fake.graphqlTextLimit` bytes (default 512,000) at a character boundary.
- `fake.private: true`: requests without `Authorization` return `404`.
  `fake.token`: an `Authorization` header with any other token returns `401`.
- `fake.childTreeStatus` returns that status for child listings by SHA.
- `fake.faults`: a list of `{ kind, status, times, headers?, body? }`. A
  request takes the first fault of its kind with `times` left, decrements it,
  and receives that response instead. Every request, faulted or not, counts
  toward its kind.

## Scenario format

```json
{
  "name": "reads a file",
  "fixture": "basic",
  "fake": { "private": false, "faults": [] },
  "mount": { "ref": "main", "token": "test-token", "graphql": false },
  "open": { "error": "ENOENT" },
  "steps": []
}
```

- `mount.owner` defaults to `fixture` and `mount.repo` to the fixture name.
  Runners set `apiBaseUrl: "https://api.github.test"`,
  `graphqlUrl: "https://api.github.test/graphql"`, and
  `rawBaseUrl: "https://raw.github.test"` unless the scenario sets them
  (`"rawBaseUrl": null` disables raw reads), and `retryBaseDelayMs: 0` unless
  set.
- The runner opens the mount eagerly (`GithubVfs::connect`,
  `GithubMount.open`). `open.error` expects that to fail; steps run only when
  it succeeds. `open.requests` can assert request counts on failure.

Steps (`error` expects that errno instead of `expect`):

| Step | Meaning |
| --- | --- |
| `{ "op": "stat", "path", "expect": { "fileType", "len" } }` | metadata |
| `{ "op": "readdir", "path", "expect": [{ "name", "fileType", "len" }] }` | exact listing in order |
| `{ "op": "read", "path", "chunk"?, "expect" }` | open read-only, `readAt` in `chunk`-byte steps (default 65,536) until 0, close |
| `{ "op": "readAt", "path", "offset", "length", "expect" }` | open, read from `offset` until `length` bytes or end of file, close |
| `{ "op": "open", "path", "mode" }` | open with the given flags (missing flags are false), then close |
| `{ "op": "mkdir" \| "rmdir" \| "unlink", "path" }`, `{ "op": "rename", "from", "to" }` | mutations |
| `{ "op": "prefetch", "options"?, "expect": { "files", "bytes", "failed", "remaining" } }` | prefetch report |
| `{ "op": "requests", "expect": { "<kind>": n } }` | cumulative request counts for the listed kinds |

Read expectations hold one of `utf8`, `base64`, or `gitBlob` (the Git blob
SHA-1 of the bytes read), plus an optional `len`.
