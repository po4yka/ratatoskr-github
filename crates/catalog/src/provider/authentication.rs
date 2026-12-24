//! Replacement-PAT identity verification.

use serde::Deserialize;

use super::{ProviderError, ReqwestGithubApi};

/// Identity and scopes verified from a replacement GitHub credential.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AuthenticatedUser {
    /// Stable numeric GitHub user identity.
    pub provider_user_id: i64,
    /// Current GitHub login.
    pub login: String,
    /// Scopes GitHub reported for the credential.
    pub granted_scopes: Vec<String>,
    /// Whether GitHub reported scopes at all; it does so for a classic token and never for a
    /// fine-grained one.
    pub classic: bool,
}

#[derive(Debug, Deserialize)]
struct AuthenticatedUserWire {
    id: i64,
    login: String,
}

impl ReqwestGithubApi {
    /// Verifies a replacement PAT and reads the provider identity and scopes.
    ///
    /// # Errors
    ///
    /// Returns [`ProviderError::TokenRefused`] when GitHub rejects the PAT.
    pub async fn authenticate_pat(&self, token: &str) -> Result<AuthenticatedUser, ProviderError> {
        let response = self
            .http
            .get(format!("{}/user", self.base_url))
            .bearer_auth(token)
            .send()
            .await
            .map_err(ProviderError::Transport)?;
        match response.status() {
            reqwest::StatusCode::OK => {
                let scope_header = response.headers().get("x-oauth-scopes");
                let classic = scope_header.is_some();
                let scopes = scope_header
                    .and_then(|value| value.to_str().ok())
                    .map_or_default(|value| {
                        value
                            .split(',')
                            .map(str::trim)
                            .filter(|scope| !scope.is_empty())
                            .map(str::to_owned)
                            .collect()
                    });
                let body: AuthenticatedUserWire =
                    response.json().await.map_err(ProviderError::Transport)?;
                if body.id <= 0 || body.login.is_empty() {
                    return Err(ProviderError::UnexpectedStatus {
                        status: reqwest::StatusCode::OK.as_u16(),
                    });
                }
                Ok(AuthenticatedUser {
                    provider_user_id: body.id,
                    login: body.login,
                    granted_scopes: scopes,
                    classic,
                })
            }
            reqwest::StatusCode::UNAUTHORIZED => Err(ProviderError::TokenRefused),
            reqwest::StatusCode::FORBIDDEN => Err(ProviderError::Unauthorized),
            status => Err(ProviderError::UnexpectedStatus {
                status: status.as_u16(),
            }),
        }
    }
}
