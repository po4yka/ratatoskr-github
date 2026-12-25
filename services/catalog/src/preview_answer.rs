//! The wire form of a preview, which has every member.

use ratatoskr_github_contracts::{
    GitHubAccountRef, RepositoryActionCapability, RepositoryDescription, RepositoryLanguage,
    RepositoryPreviewResponse, RepositoryPreviewTarget,
};

/// A [`RepositoryPreviewResponse`] that writes `null` for a missing value.
///
/// The contract type leaves such a member out when it writes and reads `null` and a missing
/// member alike.
#[derive(serde::Serialize)]
pub(crate) struct PreviewAnswer {
    target: RepositoryPreviewTarget,
    description: Option<RepositoryDescription>,
    stargazer_count: u64,
    primary_language: Option<RepositoryLanguage>,
    account_ref: Option<GitHubAccountRef>,
    available_actions: Vec<RepositoryActionCapability>,
}

impl From<RepositoryPreviewResponse> for PreviewAnswer {
    fn from(preview: RepositoryPreviewResponse) -> Self {
        // No `..`, so a new member of the contract does not compile until it is written here.
        let RepositoryPreviewResponse {
            target,
            description,
            stargazer_count,
            primary_language,
            account_ref,
            available_actions,
        } = preview;
        Self {
            target,
            description,
            stargazer_count,
            primary_language,
            account_ref,
            available_actions,
        }
    }
}
