//! Read-only GitHub repository mounts for
//! [tinysandbox](https://github.com/danthegoodman1/tinysandbox).
//!
//! Mount a repository, or one directory of it, at a commit, branch, or tag.
//! Mounting resolves the ref and lists the tree in one or two requests;
//! file contents load on first read and are cached by blob SHA.
//!
//! ```no_run
//! # #[cfg(feature = "tinysandbox")]
//! # async fn example() -> Result<(), Box<dyn std::error::Error>> {
//! use tinysandbox::sandbox::Sandbox;
//! use tinysandbox_github::GithubVfs;
//!
//! let vfs = GithubVfs::builder("danthegoodman1", "tinysandbox")
//!     .git_ref("main")
//!     .token(std::env::var("GITHUB_TOKEN").unwrap_or_default())
//!     .connect()
//!     .await?;
//! let sandbox = Sandbox::builder().mount_async("repo", vfs).build();
//! let result = sandbox.exec("grep -rn MountedVfs /repo/src | head").await;
//! println!("{}", result.stdout);
//! # Ok(())
//! # }
//! ```
//!
//! Without the default `tinysandbox` feature, [`GithubRepo`] reads the same
//! mount through an async API.

mod cache;
mod client;
mod config;
mod error;
mod oid;
mod repo;
mod runtime;
pub mod transport;
mod tree;
#[cfg(feature = "tinysandbox")]
mod vfs;

pub use cache::BlobCache;
pub use config::{Builder, ErrorHook, TokenFuture, TokenProvider};
pub use error::{ErrorKind, GithubError, GithubResult};
pub use oid::Oid;
pub use repo::{Entry, EntryKind, GithubRepo, Metadata, PrefetchOptions, PrefetchReport};
#[cfg(feature = "tinysandbox")]
pub use vfs::GithubVfs;
