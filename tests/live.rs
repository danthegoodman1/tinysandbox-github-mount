//! Smoke test against github.com. Runs only with `TINYSANDBOX_GITHUB_LIVE=1`;
//! uses `GITHUB_TOKEN` when set.
#![cfg(feature = "tinysandbox")]

use tinysandbox::sandbox::Sandbox;
use tinysandbox_github::{GithubVfs, PrefetchOptions};

const COMMIT: &str = "70e015b7f5792c50cbdf612970d8b06dfb2e420d";

#[tokio::test(flavor = "multi_thread")]
async fn mounts_tinysandbox_at_a_pinned_commit() {
    if std::env::var("TINYSANDBOX_GITHUB_LIVE").as_deref() != Ok("1") {
        eprintln!("skipped: set TINYSANDBOX_GITHUB_LIVE=1");
        return;
    }
    let vfs = GithubVfs::builder("danthegoodman1", "tinysandbox")
        .git_ref(COMMIT)
        .token(std::env::var("GITHUB_TOKEN").unwrap_or_default())
        .on_error(|error| eprintln!("github: {error}"))
        .connect()
        .await
        .expect("mount");
    assert_eq!(vfs.repo().commit(), Some(COMMIT));

    let report = vfs
        .repo()
        .prefetch(PrefetchOptions {
            path: "/src/vfs".to_owned(),
            max_file_bytes: None,
        })
        .await
        .expect("prefetch");
    assert_eq!(report.failed, 0);
    assert_eq!(report.remaining, 0);
    assert!(report.files >= 6, "{report:?}");

    let sandbox = Sandbox::builder().mount_async("repo", vfs).cwd("/repo").build();
    let result = sandbox.exec("ls src/vfs").await;
    assert!(result.stdout.contains("mount.rs\n"), "{}", result.stdout);
    let result = sandbox.exec("grep -c MAX_PATH_DEPTH src/vfs/path.rs").await;
    assert_eq!(result.stdout.trim(), "2", "{}", result.stderr);
    let result = sandbox.exec("head -n 1 README.md").await;
    assert_eq!(result.stdout, "# tinysandbox\n");
}
