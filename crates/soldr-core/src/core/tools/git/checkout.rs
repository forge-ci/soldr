//! Explicit network + write async shallow checkout client; only
//! `checkout_manifest.rs` knows Git argv (`soldr#5512`, `soldr#5524`, `soldr#5548`).

use std::path::Path;

use super::checkout_manifest::{CheckoutManifest, CheckoutRequest};
use super::{GitError, Revision};
use crate::core::tools::async_transport::{AsyncCommandPolicy, CancellationToken};
use crate::core::tools::ToolManifest;

/// Validated remote URL for Git network fetch operations.
#[derive(Clone, Copy, Debug)]
pub struct RemoteUrl<'a>(&'a str);

impl<'a> RemoteUrl<'a> {
    pub fn parse(raw: &'a str) -> Result<Self, GitError> {
        if raw.is_empty() || raw.starts_with('-') || raw.contains('\0') {
            return Err(GitError::InvalidRevision);
        }
        Ok(Self(raw))
    }

    pub(super) fn as_str(self) -> &'a str {
        self.0
    }
}

/// Network + write shallow checkout of a single revision into a fresh directory.
pub struct ShallowCheckout<'a> {
    manifest: CheckoutManifest<'a>,
    cancellation: Option<CancellationToken>,
}

impl<'a> ShallowCheckout<'a> {
    pub fn new(checkout_dir: &'a Path) -> Self {
        Self {
            manifest: CheckoutManifest::new(checkout_dir),
            cancellation: None,
        }
    }

    #[must_use]
    pub fn with_cancellation(mut self, token: CancellationToken) -> Self {
        self.cancellation = Some(token);
        self
    }

    fn policy(&self) -> AsyncCommandPolicy {
        let mut policy = AsyncCommandPolicy::new(self.manifest.deadline());
        if let Some(token) = &self.cancellation {
            policy = policy.with_cancellation(token.clone());
        }
        policy
    }

    async fn run_step(&self, request: CheckoutRequest<'_>) -> Result<(), GitError> {
        let policy = self.policy();
        let out = crate::core::tools::execute_async(&self.manifest, request, &policy)
            .await
            .map_err(GitError::Run)?;
        if !out.status.success() {
            return Err(GitError::from_exit(&out));
        }
        Ok(())
    }

    /// Initialize `checkout_dir`, fetch `rev` at depth 1 from `remote_url`,
    /// and check out `FETCH_HEAD` detached.
    pub async fn fetch_and_detach(
        &self,
        remote_url: RemoteUrl<'_>,
        rev: Revision<'_>,
    ) -> Result<(), GitError> {
        self.run_step(CheckoutRequest::Init).await?;
        self.run_step(CheckoutRequest::FetchShallow {
            remote_url: remote_url.as_str(),
            rev,
        })
        .await?;
        self.run_step(CheckoutRequest::CheckoutFetchHead).await?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn remote_url_rejects_empty_and_option_like_inputs() {
        assert!(RemoteUrl::parse("").is_err());
        assert!(RemoteUrl::parse("--upload-pack=evil").is_err());
        assert!(RemoteUrl::parse("https://example.com/\0repo").is_err());
        assert!(RemoteUrl::parse("https://git.example.com/o/r.git").is_ok());
    }

    #[test]
    fn shallow_checkout_failure_surfaces_git_stderr() {
        let rt = kernal_api::rt::tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .expect("single-thread tokio runtime");
        rt.block_on(async {
            let temp = kernal_api::fs::TemporaryDirectory::new().unwrap();
            let missing_remote = temp.path().join("does-not-exist.git");
            let checkout_dir = temp.path().join("checkout");
            let url = format!("file://{}", missing_remote.display());
            let remote = RemoteUrl::parse(&url).unwrap();
            let rev = Revision::parse("HEAD").unwrap();

            let err = ShallowCheckout::new(&checkout_dir)
                .fetch_and_detach(remote, rev)
                .await
                .unwrap_err();
            let GitError::Exit {
                detail: Some(detail),
                ..
            } = &err
            else {
                panic!("expected GitError::Exit with stderr detail, got: {err:?}");
            };
            let lower_detail = detail.to_ascii_lowercase();
            assert!(
                lower_detail.contains("fatal:")
                    || lower_detail.contains("does not exist")
                    || lower_detail.contains("not appear to be a git"),
                "expected Git stderr diagnostic, got: {detail:?}"
            );
            let rendered = err.to_string().to_ascii_lowercase();
            assert!(
                rendered.contains("fatal:")
                    || rendered.contains("does not exist")
                    || rendered.contains("not appear to be a git"),
                "Display of GitError must surface Git stderr, got: {err}"
            );
        });
    }
}
