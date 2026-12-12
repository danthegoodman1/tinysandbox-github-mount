//! Rust-specific behavior beyond the shared scenarios.
#![cfg(feature = "tinysandbox")]

mod support;

use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use support::{API, FakeGithub, FakeOptions, Fault, GRAPHQL, RAW};
use tinysandbox::sandbox::{Limits, PoolCapacity, Pools, Sandbox};
use tinysandbox::vfs::{Errno, FileHandle, OpenMode, Vfs, VfsSnapshot};
use tinysandbox_github::{BlobCache, Builder, ErrorKind, GithubError, GithubVfs, TokenFuture, TokenProvider};

fn builder(fake: &Arc<FakeGithub>, repo: &str) -> Builder {
    GithubVfs::builder("fixture", repo)
        .transport(Arc::clone(fake) as _)
        .api_base_url(API)
        .graphql_url(GRAPHQL)
        .raw_base_url(Some(RAW.to_owned()))
        .retry_base_delay(Duration::ZERO)
}

fn read_all(vfs: &GithubVfs, path: &str) -> Vec<u8> {
    let handle = vfs.open(path, OpenMode::read_only()).expect("open");
    let mut out = Vec::new();
    let mut buf = [0u8; 4096];
    loop {
        let count = vfs.read_at(handle, out.len() as u64, &mut buf).expect("read");
        if count == 0 {
            break;
        }
        out.extend_from_slice(&buf[..count]);
    }
    vfs.close(handle).expect("close");
    out
}

#[test]
fn build_is_lazy_and_the_first_operation_mounts() {
    let fake = FakeGithub::new("basic", FakeOptions::default());
    let vfs = builder(&fake, "basic").token("t").build().expect("build");
    assert_eq!(fake.count("resolve") + fake.count("tree"), 0);
    assert!(!vfs.is_fast_path("/README.md"));
    assert!(vfs.repo().commit().is_none());

    assert_eq!(vfs.stat("/README.md").expect("stat").len, 15);
    assert_eq!((fake.count("resolve"), fake.count("tree")), (1, 1));
    assert!(vfs.is_fast_path("/README.md"));
    assert_eq!(
        vfs.repo().commit(),
        Some("df0c96712a82f809ea6a70a6af30aa30a1f06bdc")
    );
}

#[test]
fn permanent_mount_failures_are_remembered() {
    let fake = FakeGithub::new("basic", FakeOptions::default());
    let vfs = builder(&fake, "basic").git_ref("nope").build().expect("build");
    for _ in 0..3 {
        assert_eq!(vfs.stat("/").unwrap_err().errno(), Errno::ENOENT);
    }
    assert_eq!(fake.count("resolve"), 1);
}

#[test]
fn transient_mount_failures_retry_on_the_next_operation() {
    let fake = FakeGithub::new(
        "basic",
        FakeOptions {
            faults: vec![Fault {
                kind: "tree".into(),
                status: 503,
                times: 1,
                headers: vec![],
                body: vec![],
            }],
            ..FakeOptions::default()
        },
    );
    let vfs = builder(&fake, "basic").max_retries(0).build().expect("build");
    assert_eq!(vfs.stat("/").unwrap_err().errno(), Errno::EIO);
    assert!(vfs.stat("/").expect("second attempt mounts").is_dir());
    assert_eq!(fake.count("tree"), 2);
}

#[test]
fn concurrent_reads_of_one_blob_share_one_request() {
    let fake = FakeGithub::new(
        "basic",
        FakeOptions {
            delay: Some(Duration::from_millis(50)),
            ..FakeOptions::default()
        },
    );
    let vfs = Arc::new(
        builder(&fake, "basic")
            .token("t")
            .graphql(false)
            .build()
            .expect("build"),
    );
    vfs.stat("/").expect("mount");
    let threads: Vec<_> = (0..8)
        .map(|_| {
            let vfs = Arc::clone(&vfs);
            std::thread::spawn(move || read_all(&vfs, "/README.md"))
        })
        .collect();
    for thread in threads {
        assert_eq!(thread.join().unwrap(), b"# basic\n\nhello\n");
    }
    assert_eq!(fake.count("blob"), 1);
}

#[test]
fn handles_report_ebadf_for_writes_and_unknown_handles() {
    let fake = FakeGithub::new("basic", FakeOptions::default());
    let vfs = builder(&fake, "basic")
        .token("t")
        .graphql(false)
        .build()
        .expect("build");
    let handle = vfs.open("/README.md", OpenMode::read_only()).expect("open");
    assert_eq!(vfs.write_at(handle, 0, b"x").unwrap_err().errno(), Errno::EBADF);
    assert_eq!(vfs.truncate(handle, 0).unwrap_err().errno(), Errno::EBADF);
    vfs.close(handle).expect("close");
    assert_eq!(vfs.close(handle).unwrap_err().errno(), Errno::EBADF);
    let mut buf = [0u8; 4];
    assert_eq!(
        vfs.read_at(handle, 0, &mut buf).unwrap_err().errno(),
        Errno::EBADF
    );
    assert_eq!(
        vfs.read_at(FileHandle::new(999), 0, &mut buf)
            .unwrap_err()
            .errno(),
        Errno::EBADF
    );
}

#[test]
fn a_cached_blob_makes_its_handle_fast() {
    let fake = FakeGithub::new("basic", FakeOptions::default());
    let vfs = builder(&fake, "basic")
        .token("t")
        .graphql(false)
        .build()
        .expect("build");
    let handle = vfs.open("/README.md", OpenMode::read_only()).expect("open");
    assert!(!vfs.is_fast_handle(handle));
    let mut buf = [0u8; 64];
    vfs.read_at(handle, 0, &mut buf).expect("read");
    assert!(vfs.is_fast_handle(handle));
    let second = vfs.open("/README.md", OpenMode::read_only()).expect("open");
    assert!(vfs.is_fast_handle(second));
}

#[test]
fn mounts_sharing_a_cache_reuse_blobs() {
    let cache = Arc::new(BlobCache::new(1 << 20));
    let first = FakeGithub::new("basic", FakeOptions::default());
    let second = FakeGithub::new("basic", FakeOptions::default());
    let a = builder(&first, "basic")
        .token("t")
        .graphql(false)
        .cache(Arc::clone(&cache))
        .build()
        .unwrap();
    let b = builder(&second, "basic")
        .token("t")
        .graphql(false)
        .cache(Arc::clone(&cache))
        .build()
        .unwrap();
    assert_eq!(read_all(&a, "/src/main.rs"), b"fn main() {}\n");
    assert_eq!(read_all(&b, "/src/main.rs"), b"fn main() {}\n");
    assert_eq!((first.count("blob"), second.count("blob")), (1, 0));
    assert_eq!(cache.len(), 1);
}

#[test]
fn a_cache_dir_persists_verified_blobs() {
    let dir = std::env::temp_dir().join(format!("tinysandbox-github-test-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    let first = FakeGithub::new("basic", FakeOptions::default());
    let a = builder(&first, "basic")
        .token("t")
        .graphql(false)
        .cache_dir(&dir)
        .build()
        .unwrap();
    assert_eq!(read_all(&a, "/README.md"), b"# basic\n\nhello\n");

    let second = FakeGithub::new("basic", FakeOptions::default());
    let b = builder(&second, "basic")
        .token("t")
        .graphql(false)
        .cache_dir(&dir)
        .build()
        .unwrap();
    assert_eq!(read_all(&b, "/README.md"), b"# basic\n\nhello\n");
    assert_eq!(second.count("blob"), 0);

    // A corrupted entry fails its hash and is fetched again.
    let stored = dir.join("63").join("ae2bacac182057dc92e2f8fed0db51c380773b");
    std::fs::write(&stored, b"corrupt").unwrap();
    let third = FakeGithub::new("basic", FakeOptions::default());
    let c = builder(&third, "basic")
        .token("t")
        .graphql(false)
        .cache_dir(&dir)
        .build()
        .unwrap();
    assert_eq!(read_all(&c, "/README.md"), b"# basic\n\nhello\n");
    assert_eq!(third.count("blob"), 1);
    std::fs::remove_dir_all(&dir).unwrap();
}

struct CountingToken(AtomicUsize);

impl TokenProvider for CountingToken {
    fn token(&self) -> TokenFuture {
        self.0.fetch_add(1, Ordering::SeqCst);
        Box::pin(async { Ok("rotating".to_owned()) })
    }
}

#[test]
fn a_token_provider_supplies_every_request() {
    let fake = FakeGithub::new(
        "basic",
        FakeOptions {
            private: true,
            token: Some("rotating".into()),
            ..FakeOptions::default()
        },
    );
    let provider = Arc::new(CountingToken(AtomicUsize::new(0)));
    let vfs = builder(&fake, "basic")
        .token_provider(Arc::clone(&provider) as _)
        .graphql(false)
        .build()
        .unwrap();
    assert_eq!(read_all(&vfs, "/README.md"), b"# basic\n\nhello\n");
    assert_eq!(provider.0.load(Ordering::SeqCst), 3);
}

#[test]
fn the_error_hook_receives_failures_with_http_detail() {
    let errors: Arc<Mutex<Vec<GithubError>>> = Arc::default();
    let sink = Arc::clone(&errors);
    let fake = FakeGithub::new("basic", FakeOptions::default());
    let vfs = builder(&fake, "basic")
        .git_ref("nope")
        .on_error(move |error| sink.lock().unwrap().push(error.clone()))
        .build()
        .unwrap();
    assert_eq!(vfs.stat("/").unwrap_err().errno(), Errno::ENOENT);
    let errors = errors.lock().unwrap();
    assert_eq!(errors.len(), 1);
    assert_eq!(errors[0].kind(), ErrorKind::NotFound);
    assert_eq!(errors[0].status(), Some(422));
    assert!(errors[0].message().contains("nope"), "{}", errors[0]);
}

#[test]
fn snapshots_branch_the_same_commit() {
    let fake = FakeGithub::new("basic", FakeOptions::default());
    let vfs = builder(&fake, "basic").token("t").graphql(false).build().unwrap();
    let handle = vfs.open("/README.md", OpenMode::read_only()).unwrap();
    vfs.snapshot().unwrap();
    let branch = vfs.branch(&()).unwrap();
    assert_eq!(read_all(&branch, "/README.md"), b"# basic\n\nhello\n");
    vfs.restore(&()).unwrap();
    assert_eq!(vfs.close(handle).unwrap_err().errno(), Errno::EBADF);
    assert_eq!(read_all(&vfs, "/README.md"), b"# basic\n\nhello\n");
    assert_eq!(fake.count("blob"), 1);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_sandbox_runs_shell_commands_against_both_adapters() {
    for mount_async in [true, false] {
        check_shell(mount_async).await;
    }
}

async fn check_shell(mount_async: bool) {
    let fake = FakeGithub::new("basic", FakeOptions::default());
    let vfs = builder(&fake, "basic").token("t").connect().await.expect("mount");
    let sandbox = Sandbox::builder().cwd("/repo");
    let sandbox = if mount_async {
        sandbox.mount_async("repo", vfs)
    } else {
        sandbox.mount("repo", vfs)
    }
    .build();

    let result = sandbox.exec("cat README.md").await;
    assert_eq!(
        (result.exit_code, result.stdout.as_str()),
        (0, "# basic\n\nhello\n")
    );

    let result = sandbox.exec("ls /repo/src").await;
    assert_eq!(result.stdout, "lib\nmain.rs\n");

    let result = sandbox.exec("grep -rn 'fn ' src | sort").await;
    assert_eq!(
        result.stdout,
        "src/lib/mod.rs:1:pub fn f() {}\nsrc/main.rs:1:fn main() {}\n"
    );

    let result = sandbox.exec("wc -c < data/large.txt").await;
    assert_eq!(result.stdout.trim(), "5000");

    let result = sandbox.exec("cat link; echo; grep -r unicode .").await;
    assert_eq!(result.stdout, "README.md\n./ünï cødé.txt:unicode\n");

    let result = sandbox.exec("echo hi > /repo/new.txt").await;
    assert_ne!(result.exit_code, 0);
    assert!(result.stderr.contains("Permission denied"), "{}", result.stderr);

    let result = sandbox.exec("rm README.md").await;
    assert_ne!(result.exit_code, 0);

    // grep -r over everything batches reads through GraphQL readahead.
    assert!(
        fake.count("graphql") <= 3,
        "graphql requests: {}",
        fake.count("graphql")
    );
    assert!(fake.count("blob") <= 1, "blob requests: {}", fake.count("blob"));
}

#[test]
fn invalid_window_does_not_poison_the_handle() {
    let fake = FakeGithub::new(
        "basic",
        FakeOptions {
            faults: vec![Fault {
                kind: "raw".into(),
                status: 206,
                times: 1,
                headers: vec![("Content-Range".into(), "bytes 0-4/15".into())],
                body: b"# bas".to_vec(),
            }],
            ..Default::default()
        },
    );
    let vfs = builder(&fake, "basic")
        .large_file_bytes(10)
        .range_chunk_bytes(5)
        .build()
        .unwrap();
    let handle = vfs.open("/README.md", OpenMode::read_only()).unwrap();
    let mut buf = [0; 5];
    assert_eq!(vfs.read_at(handle, 9, &mut buf).unwrap_err().errno(), Errno::EIO);
    assert_eq!(vfs.read_at(handle, 9, &mut buf).unwrap(), 5);
    assert_eq!(&buf, b"hello");
    assert_eq!(fake.count("raw"), 2);
}

#[tokio::test]
async fn async_and_sync_reads_share_windows_and_handle_lifetimes() {
    use tinysandbox::vfs::{AsyncVfs, VfsContext};

    let ctx = VfsContext::unscoped();
    let fake = FakeGithub::new("basic", FakeOptions::default());
    let vfs = builder(&fake, "basic")
        .large_file_bytes(100)
        .range_chunk_bytes(10)
        .build()
        .unwrap();
    let path = "/data/large.txt";
    assert_eq!(AsyncVfs::stat(&vfs, path, &ctx).await.unwrap().len, 5000);
    assert_eq!(
        AsyncVfs::open(&vfs, path, OpenMode::write_only(), &ctx)
            .await
            .unwrap_err()
            .errno(),
        Errno::EACCES
    );
    let handle = AsyncVfs::open(&vfs, path, OpenMode::read_only(), &ctx)
        .await
        .unwrap();
    let (mut buf, n) = AsyncVfs::read_at(&vfs, handle, 0, vec![0; 32], &ctx)
        .await
        .unwrap();
    assert_eq!(&buf[..n], b"line 0000\n");
    assert_eq!(Vfs::read_at(&vfs, handle, 5, &mut buf).unwrap(), 5);
    assert_eq!(Vfs::read_at(&vfs, handle, 10, &mut buf).unwrap(), 20);
    let (buf, n) = AsyncVfs::read_at(&vfs, handle, 20, buf, &ctx).await.unwrap();
    assert_eq!(&buf[..n], b"line 0002\n");
    let (_, n) = AsyncVfs::read_at(&vfs, handle, 5000, buf, &ctx).await.unwrap();
    assert_eq!(n, 0);
    assert_eq!(fake.count("raw"), 2);
    assert_eq!(
        AsyncVfs::write_at(&vfs, handle, 0, vec![], &ctx)
            .await
            .unwrap_err()
            .errno(),
        Errno::EBADF
    );
    AsyncVfs::abort(&vfs, handle, &ctx).await.unwrap();
    assert_eq!(Vfs::close(&vfs, handle).unwrap_err().errno(), Errno::EBADF);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_slow_async_read_leaves_the_shared_blocking_worker_free() {
    use tokio::time::timeout;

    let pools = Pools::new(PoolCapacity::default().with_blocking_vfs_workers(1));
    let gate = support::Gate::new(Default::default());
    let slow = builder(&gate.fake, "basic")
        .transport(gate.clone())
        .connect()
        .await
        .unwrap();
    let repo = slow.repo().clone();
    let slow = Sandbox::builder()
        .mount_async("repo", slow)
        .pools(pools.clone())
        .limits(Limits::default().with_wall_time(Duration::from_millis(500)))
        .build();
    let fake = FakeGithub::new("basic", FakeOptions::default());
    let fast = builder(&fake, "basic").connect().await.unwrap();
    let fast = Sandbox::builder().mount("repo", fast).pools(pools).build();

    let cat = "cat /repo/README.md";
    let blocked = tokio::spawn(async move { slow.exec(cat).await });
    let limit = Duration::from_secs(3);
    timeout(limit, gate.started.notified()).await.unwrap();
    // Only the synchronous mount needs a blocking worker. It must complete
    // while the first transfer is still held, before the first deadline.
    let result = timeout(limit, fast.exec(cat)).await.unwrap();
    assert_eq!(
        (result.exit_code, result.stdout.as_str()),
        (0, "# basic\n\nhello\n")
    );
    assert_eq!(fake.count("raw"), 1);
    assert!(!blocked.is_finished());
    let result = timeout(limit, blocked).await.unwrap().unwrap();
    assert_eq!(result.exit_code, 124, "{}", result.stderr);
    timeout(limit, gate.stopped.notified()).await.unwrap();
    assert!(repo.cache().is_empty());
}
