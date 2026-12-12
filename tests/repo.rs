//! Standalone API tests, including builds without the tinysandbox feature.
mod support;

use std::sync::Arc;
use std::time::Duration;
use support::{API, FakeGithub, FakeOptions, GRAPHQL, RAW};
use tinysandbox_github::transport::{HttpRequest, Transport, TransportError, TransportFuture};
use tinysandbox_github::{Builder, GithubRepo};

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
    let fake = FakeGithub::new("basic", FakeOptions {
        faults: vec![support::Fault {
            kind: "raw".into(), status: 200, times: 1, headers: vec![], body: vec![b'x'; 5000],
        }],
        ..Default::default()
    });
    let repo = builder(fake.clone()).large_file_bytes(100).build_repo().unwrap();
    let sha = tinysandbox_github::Oid::for_blob(b"# basic\n\nhello\n");
    assert_eq!(repo.cache().insert(sha, Arc::from(&b"wrong"[..])).unwrap_err().errno_name(), "EIO");
    assert!(repo.cache().is_empty());
    assert_eq!(repo.read("/data/large.txt").await.unwrap_err().errno_name(), "EIO");
    assert_eq!(repo.read("/data/large.txt").await.unwrap().len(), 5000);
    assert_eq!(fake.count("raw"), 2);
    assert!(repo.cache().is_empty());
}
