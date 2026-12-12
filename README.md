# tinysandbox-github-mount

Read-only GitHub repository mounts for
[tinysandbox](https://github.com/danthegoodman1/tinysandbox). Mount a
repository, or one directory of it, at a commit, branch, or tag. Mounting
costs one or two requests; each file loads on first read and is cached by blob
SHA.

| Package | Path | Use with |
| --- | --- | --- |
| [`tinysandbox-github`](https://crates.io/crates/tinysandbox-github) | `.` | tinysandbox in Rust |
| [`@tinysandbox/github`](https://www.npmjs.com/package/@tinysandbox/github) | [`js/`](js/README.md) | `@tinysandbox/tinysandbox` and `@tinysandbox/js-runtime` |

## Rust

```bash
cargo add tinysandbox tinysandbox-github tokio
```

```rust no_run
use tinysandbox::sandbox::Sandbox;
use tinysandbox_github::{GithubVfs, PrefetchOptions};

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    let vfs = GithubVfs::builder("danthegoodman1", "tinysandbox")
        .git_ref("main") // commit SHA, branch, or tag; default: the default branch
        .subdir("src") // optional
        .token(std::env::var("GITHUB_TOKEN").unwrap_or_default())
        .connect() // resolves the ref and lists the tree
        .await?;

    // Optional: load small files ahead of time.
    let report = vfs.repo().prefetch(PrefetchOptions::default()).await?;
    println!("{} eligible blobs still absent from memory", report.remaining);

    let sandbox = Sandbox::builder().mount("repo", vfs).cwd("/repo").build();
    let result = sandbox.exec("grep -rn MountedVfs . | head").await;
    println!("{}", result.stdout);
    Ok(())
}
```

The example uses `mount` for a prefetched workload. This synchronous
adapter supports snapshots and keeps warm operations inline. For lazy
network reads, use `mount_async` with tinysandbox 0.9.1 or later. It honors
execution deadlines and leaves the sandbox's blocking workers available.

```rust no_run
let sandbox = Sandbox::builder().mount_async("repo", vfs).cwd("/repo").build();
```

`build()` performs no I/O. The first filesystem
operation mounts. `GithubRepo` offers the same mount through an async API,
and building with `default-features = false` drops the tinysandbox dependency.

Builder options cover GitHub Enterprise Server URLs, token providers for
expiring App tokens, a shared `BlobCache`, a persistent `cache_dir`, an error
hook, a custom HTTP `Transport`, and the readahead, range, and retry limits.
[spec/README.md](spec/README.md) lists every option and default.

`PrefetchReport` counts unique eligible SHAs. `files` and `bytes` now count
newly resident blobs at completion. `failed` counts load errors. Check the
new `remaining` field for all missing blobs, including evictions. Later
reads can evict entries. Mounts sharing a cache also share in-flight loads.

When seeding a cache directly, handle the result of `cache.insert(oid, bytes)?`.
It now verifies the Git SHA and returns an integrity error on mismatch.

## TypeScript

```ts
import { GithubMount } from "@tinysandbox/github";
import { Sandbox } from "@tinysandbox/tinysandbox";

const mount = await GithubMount.open({ owner: "danthegoodman1", repo: "tinysandbox", token: process.env.GITHUB_TOKEN });
const sandbox = new Sandbox({ mounts: { repo: { type: "custom", vfs: mount.sandboxVfs() } } });
await sandbox.exec("grep -rn MountedVfs /repo/src");
```

See [js/README.md](js/README.md) for `@tinysandbox/js-runtime`, `prefetch`,
and caching.

## Behavior

- **Contents:** symlinks read as files containing their target path, as Git
  does with `core.symlinks=false`. Submodules appear as empty directories.
- **Writes** fail with `EACCES`.
- **Errors:** a missing repository, ref, or subdirectory fails the mount with
  `ENOENT`; a rejected token with `EACCES`; network failures with `EIO`.
- **Requests:** with a token, a read miss loads the file and up to 16 following
  files in one GraphQL query. Without one, files come from
  `raw.githubusercontent.com`, off the 60-per-hour anonymous API limit.
- **Large files** (over 4 MiB) read through growing `Range` windows.

[DESIGN.md](DESIGN.md) explains the API choices.

## Development

```bash
cargo test                                   # Rust unit tests, shared scenarios, sandbox integration
(cd js && npm install && npm test)           # TypeScript build, scenarios, js-runtime and Node host tests
TINYSANDBOX_GITHUB_LIVE=1 GITHUB_TOKEN=$(gh auth token) cargo test --test live
node spec/generate-fixtures.mjs              # rebuild spec/fixtures with real git
```

Both implementations replay every scenario in `spec/scenarios` against a fake
GitHub that follows [spec/README.md](spec/README.md). A behavior change starts
with a scenario there.

## License

Licensed under either of [MIT](LICENSE-MIT) or [Apache-2.0](LICENSE-APACHE), at
your option.
