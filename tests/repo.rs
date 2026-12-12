//! Standalone API tests, including builds without the tinysandbox feature.
mod support;

use std::sync::Arc;
use std::task::Poll;
use std::time::Duration;
use support::{API, FakeGithub, FakeOptions, GRAPHQL, Gate, RAW};
use tinysandbox_github::transport::{HttpRequest, Transport, TransportError, TransportFuture};
use tinysandbox_github::{BlobCache, Builder, ErrorKind, GithubRepo, PrefetchOptions};

fn builder(transport: Arc<dyn Transport>) -> Builder {
    GithubRepo::builder("fixture", "basic")
        .transport(transport)
        .api_base_url(API)
        .graphql_url(GRAPHQL)
        .raw_base_url(Some(RAW.to_owned()))
        .retry_base_delay(Duration::ZERO)
}

#[tokio::test]
async fn interrupted_transfer_retries_once_without_reporting_failure() {
    struct Disconnect(Arc<FakeGithub>);
    impl Transport for Disconnect {
        fn send(&self, request: HttpRequest) -> TransportFuture {
            let raw = request.url.starts_with(RAW);
            let response = self.0.send(request);
            if raw && self.0.count("raw") == 1 {
                return Box::pin(async { Err(TransportError("stream closed".into())) });
            }
            response
        }
    }
    let fake = FakeGithub::new("basic", FakeOptions::default());
    let repo = builder(Arc::new(Disconnect(fake.clone())))
        .on_error(|err| panic!("unexpected error {err}"))
        .build_repo()
        .unwrap();
    assert_eq!(&*repo.read("/README.md").await.unwrap(), b"# basic\n\nhello\n");
    assert_eq!(fake.count("raw"), 2);
}

#[tokio::test]
async fn large_standalone_reads_and_cache_seeding_require_matching_bytes() {
    let fake = FakeGithub::new(
        "basic",
        FakeOptions {
            faults: vec![support::Fault {
                kind: "raw".into(),
                status: 200,
                times: 1,
                headers: vec![],
                body: vec![b'x'; 5000],
            }],
            ..Default::default()
        },
    );
    let repo = builder(fake.clone()).large_file_bytes(100).build_repo().unwrap();
    let sha = tinysandbox_github::Oid::for_blob(b"# basic\n\nhello\n");
    assert_eq!(
        repo.cache()
            .insert(sha, Arc::from(&b"wrong"[..]))
            .unwrap_err()
            .errno_name(),
        "EIO"
    );
    assert!(repo.cache().is_empty());
    assert_eq!(
        repo.read("/data/large.txt").await.unwrap_err().errno_name(),
        "EIO"
    );
    assert_eq!(repo.read("/data/large.txt").await.unwrap().len(), 5000);
    assert_eq!(fake.count("raw"), 2);
    assert!(repo.cache().is_empty());
}

#[test]
fn the_standalone_repo_api_reads_without_tinysandbox_types() {
    let runtime = tokio::runtime::Runtime::new().unwrap();
    let fake = FakeGithub::new("basic", FakeOptions::default());
    let repo = builder(fake).token("t").graphql(false).build_repo().unwrap();
    runtime.block_on(async {
        let entries = repo.readdir("/src").await.unwrap();
        let names: Vec<_> = entries.iter().map(|entry| entry.name.as_str()).collect();
        assert_eq!(names, ["lib", "main.rs"]);
        assert_eq!(&*repo.read("/src/lib/mod.rs").await.unwrap(), b"pub fn f() {}\n");
        assert_eq!(
            repo.read("/src").await.unwrap_err().kind(),
            ErrorKind::IsADirectory
        );
        let report = repo.prefetch(PrefetchOptions::default()).await.unwrap();
        assert_eq!((report.files, report.failed), (11, 0));
    });
}

/// Poll exactly once, establishing a waiter without relying on timing.
async fn poll_once<F: Future>(mut future: std::pin::Pin<&mut F>) -> Poll<F::Output> {
    std::future::poll_fn(|cx| Poll::Ready(future.as_mut().poll(cx))).await
}

#[tokio::test]
async fn shared_read_survives_either_caller_cancelling() {
    for cancel_first in [true, false] {
        let gate = Gate::new(Default::default());
        let cache = Arc::new(BlobCache::new(100));
        let first = builder(gate.clone())
            .cache(cache.clone())
            .connect_repo()
            .await
            .unwrap();
        let second = builder(gate.clone()).cache(cache).connect_repo().await.unwrap();
        let mut a = Box::pin(first.read("/README.md"));
        let mut b = Box::pin(second.read("/README.md"));
        assert!(poll_once(a.as_mut()).await.is_pending());
        gate.started.notified().await;
        assert!(poll_once(b.as_mut()).await.is_pending());
        let survivor = if cancel_first {
            drop(a);
            b
        } else {
            drop(b);
            a
        };
        gate.resume.add_permits(2);
        assert_eq!(&*survivor.await.unwrap(), b"# basic\n\nhello\n");
        assert_eq!(gate.fake.count("raw"), 1);
    }
}

#[tokio::test]
async fn last_cancelled_reader_stops_the_transport_and_releases_the_claim() {
    let gate = Gate::new(Default::default());
    let repo = builder(gate.clone()).connect_repo().await.unwrap();
    let mut read = Box::pin(repo.read("/README.md"));
    assert!(poll_once(read.as_mut()).await.is_pending());
    gate.started.notified().await;
    drop(read);
    tokio::time::timeout(Duration::from_secs(2), gate.stopped.notified())
        .await
        .unwrap();
    assert!(repo.cache().is_empty());
    gate.resume.add_permits(1);
    assert_eq!(repo.read("/README.md").await.unwrap().len(), 15);
    assert_eq!(gate.fake.count("raw"), 2);
}

#[tokio::test]
async fn failed_foreign_load_retries_through_own_mount() {
    let gate = Gate::new(FakeOptions {
        faults: vec![support::Fault {
            kind: "raw".into(),
            status: 403,
            times: 1,
            headers: vec![],
            body: vec![],
        }],
        ..Default::default()
    });
    let first = builder(gate.clone()).connect_repo().await.unwrap();
    let fake = FakeGithub::new("basic", Default::default());
    let second = builder(fake.clone())
        .cache(first.cache().clone())
        .connect_repo()
        .await
        .unwrap();
    let mut a = Box::pin(first.read("/README.md"));
    let mut b = Box::pin(second.read("/README.md"));
    assert!(poll_once(a.as_mut()).await.is_pending());
    gate.started.notified().await;
    assert!(poll_once(b.as_mut()).await.is_pending());
    gate.resume.add_permits(1);
    assert_eq!(a.await.unwrap_err().errno_name(), "EACCES");
    assert_eq!(b.await.unwrap().len(), 15);
    assert_eq!(fake.count("raw"), 1);
}

#[tokio::test]
async fn demand_joins_prefetch_rest_fallback() {
    let gate = Gate::new(FakeOptions {
        faults: vec![support::Fault {
            kind: "graphql".into(),
            status: 400,
            times: 1,
            headers: vec![],
            body: vec![],
        }],
        ..Default::default()
    });
    let repo = builder(gate.clone()).token("test").connect_repo().await.unwrap();
    let mut prefetch = Box::pin(repo.prefetch(PrefetchOptions {
        path: "/README.md".into(),
        max_file_bytes: None,
    }));
    assert!(poll_once(prefetch.as_mut()).await.is_pending());
    gate.started.notified().await;
    let mut read = Box::pin(repo.read("/README.md"));
    assert!(poll_once(read.as_mut()).await.is_pending());
    gate.resume.add_permits(2);
    assert_eq!(prefetch.await.unwrap().remaining, 0);
    assert_eq!(read.await.unwrap().len(), 15);
    assert_eq!(gate.fake.count("blob"), 1);
    assert_eq!(gate.fake.count("graphql"), 1);
}

#[test]
fn warm_repo_operations_complete_in_the_first_poll_across_runtimes() {
    let fake = FakeGithub::new("basic", Default::default());
    let repo = builder(fake.clone()).build_repo().unwrap();
    let run = || {
        tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap()
    };
    run().block_on(repo.read("/README.md")).unwrap();
    run().block_on(async {
        assert!(matches!(
            poll_once(std::pin::pin!(repo.stat("/README.md"))).await,
            Poll::Ready(Ok(_))
        ));
        assert!(matches!(
            poll_once(std::pin::pin!(repo.readdir("/"))).await,
            Poll::Ready(Ok(_))
        ));
        assert!(matches!(
            poll_once(std::pin::pin!(repo.read("/README.md"))).await,
            Poll::Ready(Ok(_))
        ));
        assert_eq!(repo.read("/src/main.rs").await.unwrap().len(), 13);
    });
    assert_eq!(fake.count("raw"), 2);
}
