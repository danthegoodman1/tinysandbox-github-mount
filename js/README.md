# `@tinysandbox/github`

Read-only GitHub repository mounts for
[tinysandbox](https://github.com/danthegoodman1/tinysandbox). Mount a
repository, or one directory of it, at a commit, branch, or tag. Mounting
costs one or two requests; each file loads on first read and is cached by blob
SHA.

The package has no dependencies and uses only `fetch` and WebCrypto, so it
runs in Node 20+, browsers, Cloudflare Workers, Convex, and Deno.

```sh
npm i @tinysandbox/github
```

## Mount a repository

```ts
import { GithubMount } from "@tinysandbox/github";

const mount = await GithubMount.open({
  owner: "danthegoodman1",
  repo: "tinysandbox",
  ref: "main",          // commit SHA, branch, or tag; default: the default branch
  subdir: "src",        // optional
  token: process.env.GITHUB_TOKEN,
});

mount.commit;           // the commit every read is pinned to
```

`open` resolves the ref and lists the whole tree, so `stat` and `readdir`
answer from memory afterwards. It rejects with a `GithubVfsError` whose
`code` is an errno (`ENOENT` for a missing repository, ref, or subdirectory;
`EACCES` for a rejected token; `EIO` for network failures) and whose `status`
and `message` carry the HTTP detail.

## Use it in a sandbox

`@tinysandbox/tinysandbox` (native Node):

```ts
import { Sandbox } from "@tinysandbox/tinysandbox";

const sandbox = new Sandbox({ mounts: { repo: { type: "custom", vfs: mount.sandboxVfs() } } });
await sandbox.exec("grep -rn TODO /repo");
```

`@tinysandbox/js-runtime` (portable QuickJS):

```ts
const { remaining } = await mount.prefetch({ path: "/lib" });
if (remaining) throw new Error("Some dependencies are missing from memory");
const result = await engine.runFile("/index.js", { vfs: mount.runtimeVfs() });
```

Writes fail with `EACCES`. Symlinks read as files containing their target
path, as Git does with `core.symlinks=false`. Submodules appear as empty
directories.

## Synchronous reads and `prefetch`

Every method answers synchronously when memory holds the answer: `stat`,
`readdir`, `open`, and `close` always, and `readAt` once the file is cached.
A `readAt` on an uncached file returns a promise.

js-runtime's synchronous guest calls, `readFileSync` and `require()`, fail
with `EAGAIN` when a method returns a promise; `fs.promises` waits for it.
Call `prefetch` before a run to cache the files those calls will touch:

```ts
const { files, bytes, failed, remaining } = await mount.prefetch({ path: "/src", maxFileBytes: 256 * 1024 });
if (remaining) throw new Error(`${remaining} blobs missing from memory (${failed} failed to load)`);
```

Use `remaining === 0` to check readiness for synchronous reads. The report
counts unique eligible SHAs. `files` and `bytes` now count newly resident
blobs at completion. `failed` counts load errors. `remaining` counts all
missing blobs, including those evicted or too large for the cache. The
report is a snapshot. Later reads can evict entries. Files above the size
limit are excluded, and empty files are always ready.

A prefetch joins in-progress reads, including loads through other mounts
sharing the cache. Aborting a caller detaches it from shared work. The
transfer stops when its last caller leaves.

## Requests

With a token, a read miss fetches the file plus up to 16 following files in
one GraphQL query, so reading a directory in order costs a few queries rather
than one request per file. Binary files, files over 256 KiB, and requests
GraphQL cannot answer use the REST blob endpoint. Files over 4 MiB read in
ranges that grow as a handle reads forward.

Without a token, files come from `raw.githubusercontent.com`, which keeps
reads off the 60-per-hour anonymous API limit. Rate limits and transient
failures retry with backoff; a wait longer than 10 seconds fails with `EIO`.

Every option and default, and the exact request each read sends, are listed in
[spec/README.md](https://github.com/danthegoodman1/tinysandbox-github-mount/blob/main/spec/README.md).
Point `apiBaseUrl` at `https://HOST/api/v3` for GitHub Enterprise Server; the
GraphQL URL follows, and anonymous reads use the API.

## Caching

Each mount caches blob bodies in a byte-bounded LRU (`cacheBytes`, default
256 MiB). Blobs are content-addressed, so mounts can share one cache:

```ts
import { BlobCache, GithubMount } from "@tinysandbox/github";

const cache = new BlobCache({ maxBytes: 512 * 1024 * 1024 });
const a = await GithubMount.open({ owner, repo, ref: "main", cache });
const b = await GithubMount.open({ owner, repo, ref: "v2", cache });
```

To seed the cache, use `await cache.set(sha, bytes)`. This operation now
verifies the Git blob SHA asynchronously and rejects mismatches with `EIO`.
Public reads return a copy. Store callbacks receive their own copies, too.

A `blobStore` adds a persistent layer, such as the Cache API, KV, or
IndexedDB. The mount reads it on a memory miss, before the network, and writes
every verified fetch to it:

```ts
const blobStore = {
  get: (sha) => kv.get(sha, "arrayBuffer").then((b) => b && new Uint8Array(b)),
  put: (sha, bytes) => kv.put(sha, bytes),
};
```

Every body is checked against its Git blob SHA, so a corrupt store entry is
ignored and fetched again.

## Tokens

`token` accepts a string or a function that returns one, called for each
request, which suits expiring GitHub App installation tokens. A token used in
a browser is visible to the page; use a fine-grained token with read-only
`Contents` access to the repositories you mount.

`onError` receives every failed request and operation, and any tree entry the
mount skipped, for logging.
