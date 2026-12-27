//! Explicit network + write shallow checkout client; only `checkout_manifest.rs`
//! knows Git argv (soldr#5512, soldr#5524).

use std::path::Path;

use super::checkout_manifest::{CheckoutManifest, CheckoutRequest};
use super::{GitError, Revision};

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
}

impl<'a> ShallowCheckout<'a> {
    pub fn new(checkout_dir: &'a Path) -> Self {
        Self {
            manifest: CheckoutManifest::new(checkout_dir),
        }
    }

    fn run_step(&self, request: CheckoutRequest<'_>) -> Result<(), GitError> {
        let out = crate::core::tools::execute(&self.manifest, request).map_err(GitError::Run)?;
        if !out.status.success() {
            return Err(GitError::Exit(out.status));
        }
        Ok(())
    }

    /// Initialize `checkout_dir`, fetch `rev` at depth 1 from `remote_url`,
    /// and check out `FETCH_HEAD` detached.
    pub fn fetch_and_detach(
        &self,
        remote_url: RemoteUrl<'_>,
        rev: Revision<'_>,
    ) -> Result<(), GitError> {
        self.run_step(CheckoutRequest::Init)?;
        self.run_step(CheckoutRequest::FetchShallow {
            remote_url: remote_url.as_str(),
            rev,
        })?;
        self.run_step(CheckoutRequest::CheckoutFetchHead)?;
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
}
