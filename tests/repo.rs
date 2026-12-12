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
