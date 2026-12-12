# GitHub mount improvement plan

## Overarching goal

Make a read from a pinned commit return the right bytes or a predictable error, even under cancellation, eviction and partial responses. Keep the Rust and TypeScript implementations independent. Their shared [behavior spec](spec/README.md) and fixtures are the right place to define observable behavior.

Start with **Phase 1** for incorrect reads. The TypeScript fix in **Phase 2** and retry fixes in **Phase 6** can ship independently. **Phases 3 and 4** define how loads are shared and scheduled before **Phase 5** adopts the Rust host's async API. The warm-read optimization in Phase 5 can ship on its own.

## Implementation principles

- Preserve read-only errno semantics, commit pinning, lazy contents, UTF-8 directory order, symlinks as files and submodules as empty directories. Keep the normal one- or two-request mount and the existing GraphQL and range request budgets.
- Keep response validation in the HTTP client and verified bytes and pending loads in the cache. Give each handle its own window. Host adapters should translate arguments, cancellation and results.
- Preserve synchronous JS memory hits, zero JS runtime dependencies, Rust snapshots and standalone `GithubRepo`. Document the proposed changes to cache writes and prefetch reports before shipping them.

## Testing strategy

Add each shared behavior change to [the scenarios](spec/scenarios/) first. Use the existing fake responses for wire errors and controlled promises or barriers for races. Keep Rust and JS host tests for behavior the sequential scenarios cannot express.

Run the [CI matrix](.github/workflows/ci.yml) after each phase. Compare bytes, errno, hook events and request counts. Use task counts and runtime dispatch counts as stable performance checks. Each phase describes the original behavior at [`ce997d0`](https://github.com/danthegoodman1/tinysandbox-github-mount/tree/ce997d0) with updated locks. The ledgers record implementation results. Timing and memory probes ran locally outside the source tree.

## Phase 1 · Verify the bytes returned to readers

**Goal** — Return bytes from the requested offset and verify every whole blob.

With a 100-byte large-file threshold and a 10-byte chunk, both implementations returned `line 0000\n` for bytes 10–19 of `basic/data/large.txt` when the fake sent ten bytes labeled 0–9. JS also accepted a ten-byte HTTP 200 at that offset. Rust's standalone `read` accepted 5,000 replacement bytes for the whole file.

**Scope**

- Pass the expected span and file metadata to one response validator per language. For 206, require the requested length and validate start, inclusive end and any known total. Accept [unknown totals](https://www.rfc-editor.org/rfc/rfc9110.html#section-14.4) such as `bytes 0-99/*`, seen on the live blob endpoint. Allow length-only checks when [browser CORS](https://developer.mozilla.org/en-US/docs/Glossary/CORS-safelisted_response_header) hides the header.
- For a 200 that ignores Range, verify the full size and Git SHA before slicing. Verify complete standalone reads at any size. Keep partial windows bounded and outside the whole-blob LRU.
- Protect cached bodies. Rust's public `insert` accepts unrelated bytes under a SHA. Mutating JS `cache.get(sha)[0]` changed the next handle's first byte. Keep unchecked insertion internal, verify public writes, and copy at public JS cache and store boundaries. Keep internal hits copy-free.

**Completion gate** — Both packages reject contradictory responses with `EIO` and leave no bad window or cached bytes. Complete reads match the tree's size and SHA.

**Testing plan** — Exercise raw and REST with shifted, short, valid, unknown-total and full responses. Repeat on the same handle after failure. Test public cache seeding, retained JS arrays and a corrupt large standalone read.

### Status ledger

| Status | Type | Item | Evidence / Gap |
| --- | --- | --- | --- |
| Complete | Work | 1A Validate ranges and whole reads | `Client::content`, `HttpClient.content` and `GithubRepo::read` validate spans, size and complete bodies. |
| Complete | Work | 1B Protect verified cache entries | `BlobCache::insert`, async `BlobCache.set`, internal borrowing and store copies. Both READMEs describe migration. |
| Complete | Test | 1T Cover wire faults and aliases | `reads.json`, `tests/repo.rs`, `tests/vfs.rs` and `js/test/mount.test.mjs` cover corruption, contradictory cached sizes, CORS, aliasing and retrying a handle. |
| Complete | Gate | 1G Correct bytes or EIO | Both runners passed 64 scenarios, preserved valid range counts and rejected malformed responses. The same-handle tests passed in Rust and JS. |

## Phase 2 · Make the published adapters type-check

**Goal** — Both README integrations compile as written in a consumer project.

A strict consumer of the packed JS library failed with `TS2322` at `vfs: mount.sandboxVfs()`. The [declaration](https://github.com/danthegoodman1/tinysandbox-github-mount/blob/ce997d0/js/src/mount.ts#L84) promises `Uint8Array`. The Node host expects `Buffer` or a response object. The [implementation](https://github.com/danthegoodman1/tinysandbox-github-mount/blob/ce997d0/js/src/mount.ts#L399) already returns a Buffer in Node. The current type check includes only `src/`, and the host tests use JavaScript.

**Scope** — Derive the Node read result type from the available global Buffer type with a portable Uint8Array fallback. Keep both sync and promise forms. A declaration-only trial compiled with Node types and with DOM types alone.

**Completion gate** — Consumers need no casts or Node types for portable use. Existing Node and QuickJS behavior stays intact.

**Testing plan** — Type-check the emitted package against real `JsVfs` and `Vfs` declarations, including the Sandbox constructor. Include `@types/node` in the Node test. Compile a second DOM-only consumer with no ambient Node types. Run both in the JS test script.

### Status ledger

| Status | Type | Item | Evidence / Gap |
| --- | --- | --- | --- |
| Complete | Scope | 2A Refresh host baseline | [Cargo.lock](Cargo.lock) and [npm lock](js/package-lock.json) resolve Rust and Node 0.9.1 and js-runtime 0.4.1. The baseline used the original ranges. Phase 5 raises the Rust minimum. |
| Complete | Test | 2B Verify updated hosts | Rust tests and Clippy passed in both feature modes. Node 20 and 24 each passed 70 offline tests. Both languages replayed 49 scenarios and passed the separate anonymous live smoke tests. |
| Complete | Work | 2C Align the Node result type | `SandboxBytes` in `js/src/mount.ts` resolves the consumer’s Buffer type with a Uint8Array fallback. |
| Complete | Test | 2T Compile consumer examples | `js/test/node/consumer.ts` and `js/test/dom/consumer.ts` compile the emitted package via `npm run typecheck` from a clean install. |
| Complete | Gate | 2G Ship compatible declarations | `npm test` passed both consumer projects and `js/test/hosts.test.mjs` on Node 20 and 24. |

## Phase 3 · Coordinate reads, readahead and prefetch by SHA

**Goal** — Share one fetch per missing SHA and make prefetch a reliable way to prepare synchronous reads.

| Reproduction | Observed result |
| --- | --- |
| Three paths share the 15-byte README blob, batch size and concurrency both 1 | Rust sent 3 queries and reported 45 bytes. JS sent 1 and reported 15. |
| Start a read, hold its response, then prefetch that file | Both returned immediately with zero failures and no resident bytes. |
| Prefetch the README with a zero-byte cache | Both reported 1 file and 15 bytes cached. The next JS read required a promise. |
| Prefetch `/src` while reading its second file, one file per batch, concurrency 1, readahead off | JS sent 3 GraphQL requests for 2 distinct blobs. |
| Overlap reads of the same SHA on two mounts sharing a cache | Rust fetched twice on success. In JS a 403 on the first mount failed the second without trying its source. |

**Scope**

- Replace separate cache checks and unconditional claims with one cache operation that returns a hit, a waiter or ownership. Deduplicate before batching and recheck at dispatch. Share verified successes across mounts. A failure from one mount must let another mount try its own source.
- Keep ownership through required REST fallback. Join existing loads for prefetch, release unused speculative claims, and detach cancelled waiters promptly. Stop unneeded work when the last interested caller leaves. An aborted JS waiter currently receives bytes, and an aborted empty prefetch resolves successfully.
- Define counts by unique eligible SHA. Count newly resident files and bytes at return, preserve `failed` for load errors, and add `remaining` for all eligible SHAs absent at return, including eviction. This gives synchronous callers an explicit readiness check. Later eviction remains possible.
- Reserve cache space for the requested blob so neighbors cannot immediately evict it. Check the persistent store for readahead candidates within the batch budget. JS currently includes a stored `/src/main.rs` in the query for `/src/lib/mod.rs`.

**Completion gate** — With sufficient capacity, successful prefetch leaves every target synchronously readable. A cancelled waiter cannot disrupt another reader. No duplicate body request occurs for a successful shared load.

**Testing plan** — Repeat the table cases, race two mounts sharing a cache, cancel the owner and waiter separately, and test failed batches and persistent hits. With `wide`, a three-byte cache and two neighbors, reopening `/a/f0.txt` currently costs two queries in Rust and one in JS. Require one in both.

### Status ledger

| Status | Type | Item | Evidence / Gap |
| --- | --- | --- | --- |
| Complete | Work | 3A Unify SHA ownership | `BlobCache::claim` and `CacheState.claim` select a hit, waiter or owner under the shared cache. Prefetch deduplicates before dispatch. |
| Complete | Work | 3B Isolate cancellation and fallback | Rust `Owner` and JS `LoadGroup` retain active readers through shared requests. Waiters retry foreign failures and owners preserve fallback claims. |
| Complete | Work | 3C Report residency | Both `PrefetchReport` definitions, the READMEs and the shared spec now define `remaining` and counts by unique resident SHA. |
| Complete | Work | 3D Prioritize demand | `load_owned` and `#owned` check persistent storage for neighbors and admit the requested blob last. The JS alias test inspects the outgoing query. |
| Complete | Test | 3T Exercise overlaps and eviction | `duplicates.json`, `graphql.json`, `tests/repo.rs`, `js/test/loading.test.mjs` and the QuickJS `require()` test pass. |
| Complete | Gate | 3G One load and truthful readiness | Both runners fetch the three aliases once and count 15 bytes. Capacity misses leave `remaining` positive. Both cancellation orders finish with one request. |

## Phase 4 · Bound listing and prefetch work on large repositories

**Goal** — Publish a complete tree or fail the mount. Limit the number of scheduled jobs as well as active requests.

Both packages mounted an empty root after two `truncated: true` listings. A file with no size disappeared in Rust and failed the JS mount. On `wide` with `truncateRecursiveAbove` set to 6 and concurrency 1, JS made five tree calls when call three failed with 401. It returned `EACCES` where the spec requires child failures to be `EIO`.

Rust creates a task per file before taking a permit. In a Linux release build with 50,000 unique five-byte files, anonymous prefetch and concurrency 1, resident memory grew by **38 MiB** between mount completion and the first response held open. Limiting the task set to one in a temporary build reduced the measured increase to 4 KiB. Allocator reuse affects this number.

**Scope**

- Validate each listing before scheduling children. Reject a truncated flat listing, malformed object IDs and missing blob sizes with `EIO`. Preserve skip-and-report for unsupported names and depth. Keep root errno rules and map child failures consistently.
- Use a queue of child descriptors and a bounded set of workers. Feed validated entries directly into the index, discard responses promptly and stop taking jobs on terminal failure. Sort children as specified and finalize only after all work succeeds.
- Apply the same scheduling bound to Rust prefetch batches and singles. Keep at most two active GraphQL batches within the configured limit. Give Rust directories file intervals like [JS directories](https://github.com/danthegoodman1/tinysandbox-github-mount/blob/ce997d0/js/src/tree.ts#L91) so targeted prefetch visits only the selected subtree.

**Completion gate** — No partial mount escapes. Live tasks scale with concurrency. A single-file prefetch visits one candidate regardless of repository size.

**Testing plan** — Extend `trees.json` and the two fakes to target a child failure. Check deep and wide splits, exact order and counts. Repeat the 50,000-file probe at concurrency 1 and 8, recording peak jobs, requests, resident memory and selected files visited.

### Status ledger

| Status | Type | Item | Evidence / Gap |
| --- | --- | --- | --- |
| Complete | Work | 4A Reject incomplete listings | Both tree clients validate flat truncation, object IDs and sizes. Child failures map to `EIO` in both mount algorithms. |
| Complete | Work | 4B Bound tree work | Rust `list` folds results from a bounded `JoinSet`. JS `loadTree` bounds workers per listing wave and stops scheduling after failure. |
| Complete | Work | 4C Bound Rust prefetch | `Tree::file_range` bounds the selection. `run_limited` caps pending Rust jobs for batches and singles. |
| Complete | Test | 4T Verify completeness and scaling | `trees.json` covers truncation and child errors. The dispatch test counts 1 and 8 scheduled jobs before a completion across 50,000 inputs. |
| Complete | Gate | 4G Complete tree with bounded jobs | Both runners pass deep and wide listings. The subtree test selects one file. In the 50,000-file release probe, 1 and 8 held requests added 88 and 100 KiB RSS respectively. |

## Phase 5 · Use the Rust host's async filesystem path

**Goal** — Serve memory hits locally and release host capacity promptly when a remote read times out.

The [sync adapter](https://github.com/danthegoodman1/tinysandbox-github-mount/blob/ce997d0/src/vfs.rs#L71) blocks a host worker on a channel to a [second runtime](https://github.com/danthegoodman1/tinysandbox-github-mount/blob/ce997d0/src/runtime.rs#L34). With two preconnected sandboxes sharing one blocking worker and a 35 ms deadline, a 200 ms read timed out. The next sandbox also exited 124 before sending its immediate request. The first read populated its cache after timeout.

Even [standalone memory hits](https://github.com/danthegoodman1/tinysandbox-github-mount/blob/ce997d0/src/repo.rs#L143) spawn a task. In a release build without default features, 10,000 sequential warm operations on `basic/README.md` took a median of 57.6 ms for stat and 61.4 ms for read across three runs. A temporary inline-hit path took 0.52 ms and 1.08 ms respectively.

**Scope**

- First, answer mounted metadata and cached reads on the calling thread. Move the standalone test out of [feature-gated tests](https://github.com/danthegoodman1/tinysandbox-github-mount/blob/ce997d0/tests/vfs.rs#L2). Today the no-default-features run executes zero integration tests.
- Add `AsyncVfs` support for `Sandbox::builder().mount_async(...)` using tinysandbox 0.9.1. Raise the Rust dependency minimum when that API is used. Share one implementation of open modes, handle state, windows and close across both adapters. Keep `Vfs` and `VfsSnapshot` for existing users.
- Observe `VfsContext` deadlines and cancellation during mounting, waiting, retries and reads. Preserve pooled connections across caller runtimes by isolating the private runtime to work that needs it. Cancel abandoned tasks explicitly. Move synchronous [disk cache I/O](https://github.com/danthegoodman1/tinysandbox-github-mount/blob/ce997d0/src/cache.rs#L127) off the two network workers with bounded blocking jobs.

**Completion gate** — The async mount leaves the shared blocking pool available during network waits. Warm repository calls dispatch no tasks. Both adapters preserve handle and request behavior. Sync snapshots still invalidate handles on restore and share the pinned commit on branch.

**Testing plan** — Reproduce the two-sandbox case with a gated transport. Assert the second read finishes while the first response is held. Check cancellation with a surviving waiter, delayed disk I/O, cross-runtime reuse and both feature modes. Compare warm shell workloads before making async mounting the documented default.

### Status ledger

| Status | Type | Item | Evidence / Gap |
| --- | --- | --- | --- |
| Complete | Work | 5A Inline memory hits | `GithubRepo::ready` and the cache hit path in `load_one` complete on the caller. The release median for 10,000 warm operations was 0.71 ms for stat and 1.21 ms for read. |
| Complete | Work | 5B Share sync and async handle logic | `src/vfs.rs` implements `AsyncVfs` and `Vfs` with shared handle preparation, windows, mode checks and close. `Cargo.toml` requires tinysandbox 0.9.1. The README covers both adapters. |
| Complete | Work | 5C Respect cancellation and isolate disk work | `cancellable`, `AbortOnDrop`, cache load interests and bounded `disk_job` isolate waits and cancel abandoned requests. |
| Complete | Test | 5T Verify scheduling and compatibility | `tests/vfs.rs` exercises both adapters, shared windows, snapshots and a one-worker pool. `tests/repo.rs` runs eight standalone tests in both feature modes. `slow_disk_jobs_leave_the_network_runtime_responsive` holds two disk jobs. |
| Complete | Gate | 5G Keep host capacity available | The second sandbox read completed before the first timed out with an empty cache. Warm calls passed first-poll checks across runtimes. For 300 cached shell commands, release medians across seven runs were 2.02 ms sync and 4.58 ms async, with zero additional requests. Keep sync for warm workloads. |

## Phase 6 · Align retries after transport failures

**Goal** — Equivalent failures consume the same retry budget in both packages.

JS reads the response body [outside the retry handler](https://github.com/danthegoodman1/tinysandbox-github-mount/blob/ce997d0/js/src/http.ts#L98). A first response whose stream disconnected failed after one attempt. Two header cases also diverged with `x-ratelimit-remaining` set to zero.

| Response | Rust | JS |
| --- | --- | --- |
| 403, no reset time, 10 ms base delay and 1 ms ceiling | Stopped with `EIO` | Retried immediately because [the absent header becomes zero](https://github.com/danthegoodman1/tinysandbox-github-mount/blob/ce997d0/js/src/http.ts#L38) |
| 503, reset time `4102444800`, default ceiling | [Ignored the reset](https://github.com/danthegoodman1/tinysandbox-github-mount/blob/ce997d0/src/client.rs#L396) and retried | Stopped with `EIO` |

**Scope** — Treat a dropped body stream as a transport failure. For every retryable status, prefer Retry-After, then a valid reset time when quota is exhausted, then exponential backoff. Keep cancellation, invalid content and hash mismatches out of the retry loop.

**Completion gate** — Both clients honor the delay ceiling and recover from a single interrupted transfer within budget.

**Testing plan** — Inject a failing stream in JS and a transport error in Rust. Add both header cases to `failures.json`. Check attempts, final errno and hook events, including abort during backoff.

### Status ledger

| Status | Type | Item | Evidence / Gap |
| --- | --- | --- | --- |
| Complete | Work | 6A Include the body in a transport attempt | `HttpClient.#send` reads the body in the transport attempt and checks abort before fetch. |
| Complete | Work | 6B Align delay selection | `requestedDelay` validates the reset header and `retry_delay` honors it on every retryable status. |
| Complete | Test | 6T Match failure behavior | `spec/scenarios/failures.json`, `interrupted_transfer_retries_once_without_reporting_failure` and the disconnected-body test in `js/test/mount.test.mjs`. |
| Complete | Gate | 6G Enforce the same budget | Both scenario runners passed the single-request delay limits. The transport tests confirmed recovery in two attempts and no retried abort. |
