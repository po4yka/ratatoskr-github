//! What one personal access token allows, established with read-only requests.
//!
//! A classic token names its scopes in `x-oauth-scopes`. A fine-grained token has no such header, so
//! each read permission is found by one small read. A write permission cannot be proven without a
//! write, and a write needs the user's confirmation, so it stays unverified.

use serde::Deserialize;

use super::{ProviderError, ReqwestGithubApi, rate_headers_from};
use crate::VerifiedGithubAccount;

/// Counts the viewer's native star lists: the smallest read that needs access to them.
const LISTS_PROBE_QUERY: &str = "query { viewer { lists(first: 1) { totalCount } } }";

/// How GitHub says that a token of either kind lacks a permission, in a GraphQL error message.
const NOT_ACCESSIBLE: &str = "not accessible by personal access token";

/// One permission that a catalog feature needs from a personal access token.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TokenPermission {
    /// Read the starred repositories.
    StarringRead,
    /// Star and unstar a repository.
    StarringWrite,
    /// Read the native star lists.
    ListsRead,
    /// File a repository into a native star list or remove it.
    ListsWrite,
    /// Read the metadata of private repositories.
    PrivateMetadataRead,
}

impl TokenPermission {
    /// The stable name used in storage and in operator output.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::StarringRead => "starring:read",
            Self::StarringWrite => "starring:write",
            Self::ListsRead => "lists:read",
            Self::ListsWrite => "lists:write",
            Self::PrivateMetadataRead => "private_metadata:read",
        }
    }
}

/// The permissions of one token, sorted by what the check established.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct TokenPermissions {
    /// GitHub answered a request that needs the permission, or a classic scope covers it.
    pub granted: Vec<TokenPermission>,
    /// GitHub refused the permission, or a token of this kind cannot have it.
    pub missing: Vec<TokenPermission>,
    /// No read can prove the permission.
    pub unverified: Vec<TokenPermission>,
}

/// What one check established about one permission.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Finding {
    Granted,
    Missing,
    Unverified,
}

impl TokenPermissions {
    fn record(&mut self, permission: TokenPermission, finding: Finding) {
        match finding {
            Finding::Granted => self.granted.push(permission),
            Finding::Missing => self.missing.push(permission),
            Finding::Unverified => self.unverified.push(permission),
        }
    }
}

/// Whether an account's recorded permissions let it try a star or an unstar: a classic scope or a
/// granted permission allows it, and an unverified one is left to GitHub's answer.
#[must_use]
pub fn allows_star_write(granted: &[String], unverified: &[String]) -> bool {
    let write = TokenPermission::StarringWrite.as_str();
    granted
        .iter()
        .any(|name| name == "repo" || name == "public_repo" || name == write)
        || unverified.iter().any(|name| name == write)
}

/// Whether a GraphQL error message says that the token lacks a permission.
pub(crate) fn is_permission_refusal(message: &str) -> bool {
    message.contains(NOT_ACCESSIBLE)
}

/// One GraphQL error; every other member is ignored.
#[derive(Debug, Deserialize)]
pub(crate) struct GraphqlError {
    #[serde(default)]
    pub(crate) message: String,
    #[serde(default, rename = "type")]
    kind: Option<String>,
}

impl ReqwestGithubApi {
    /// Verifies a personal access token: who it belongs to and what it allows. Every request is a
    /// read.
    ///
    /// # Errors
    ///
    /// Returns [`ProviderError`] when GitHub refuses the token, limits the rate or gives an answer
    /// that establishes nothing. A missing permission is not an error.
    pub async fn verify_pat(&self, token: &str) -> Result<VerifiedGithubAccount, ProviderError> {
        let user = self.authenticate_pat(token).await?;
        let scopes = user.classic.then_some(user.granted_scopes.as_slice());
        let mut permissions = TokenPermissions::default();

        let starring = self.probe_rest(token, "/user/starred", &[]).await?;
        let starring_read = starring.map_or(Finding::Missing, |_| Finding::Granted);
        permissions.record(TokenPermission::StarringRead, starring_read);
        // GitHub's write access includes read access, so a refused read also rules out the write.
        let starring_write = match scopes {
            Some(scopes) => scope_finding(scopes, &["repo", "public_repo"]),
            None if starring_read == Finding::Granted => Finding::Unverified,
            None => Finding::Missing,
        };
        permissions.record(TokenPermission::StarringWrite, starring_write);

        permissions.record(TokenPermission::ListsRead, self.probe_lists(token).await?);
        // No fine-grained permission covers the native lists.
        let lists_write =
            scopes.map_or(Finding::Missing, |scopes| scope_finding(scopes, &["user"]));
        permissions.record(TokenPermission::ListsWrite, lists_write);

        let private = self
            .probe_rest(token, "/user/repos", &[("visibility", "private")])
            .await?;
        // An empty page does not tell a user without private repositories from a token that was
        // given none.
        let private = match private {
            None => Finding::Missing,
            Some(0) => Finding::Unverified,
            Some(_) => Finding::Granted,
        };
        permissions.record(TokenPermission::PrivateMetadataRead, private);

        Ok(VerifiedGithubAccount {
            provider_user_id: user.provider_user_id,
            login: user.login,
            granted_scopes: user.granted_scopes,
            permissions,
        })
    }

    /// Reads one item of a listing: the number of items when GitHub allows it, `None` when the
    /// token lacks the permission.
    async fn probe_rest(
        &self,
        token: &str,
        route: &str,
        filter: &[(&str, &str)],
    ) -> Result<Option<usize>, ProviderError> {
        let response = self
            .http
            .get(format!("{}{route}", self.base_url))
            .query(&[("per_page", "1")])
            .query(filter)
            .bearer_auth(token)
            .send()
            .await
            .map_err(ProviderError::Transport)?;
        if response.status() == reqwest::StatusCode::OK {
            let items: Vec<serde::de::IgnoredAny> =
                response.json().await.map_err(ProviderError::Transport)?;
            return Ok(Some(items.len()));
        }
        refusal(&response).map(|()| None)
    }

    async fn probe_lists(&self, token: &str) -> Result<Finding, ProviderError> {
        let response = self
            .post_graphql_body(
                Some(token),
                &serde_json::json!({ "query": LISTS_PROBE_QUERY }),
            )
            .await?;
        if response.status() != reqwest::StatusCode::OK {
            return refusal(&response).map(|()| Finding::Missing);
        }
        let reply: ListsProbeReply = response.json().await.map_err(ProviderError::Transport)?;
        if reply
            .data
            .and_then(|data| data.viewer)
            .and_then(|viewer| viewer.lists)
            .is_some()
        {
            return Ok(Finding::Granted);
        }
        let refused = reply.errors.iter().any(|error| {
            is_permission_refusal(&error.message)
                || matches!(
                    error.kind.as_deref(),
                    Some("FORBIDDEN" | "INSUFFICIENT_SCOPES")
                )
        });
        // The lists are outside GitHub's documented API. Another failure there says nothing about
        // the token and must not block the connection.
        Ok(if refused {
            Finding::Missing
        } else {
            Finding::Unverified
        })
    }
}

/// `Ok` when an unsuccessful answer means that the token lacks the permission.
fn refusal(response: &reqwest::Response) -> Result<(), ProviderError> {
    let status = response.status();
    let rate = rate_headers_from(response.headers());
    let limited = rate.remaining == Some(0)
        || response
            .headers()
            .contains_key(reqwest::header::RETRY_AFTER);
    match status {
        reqwest::StatusCode::FORBIDDEN if !limited => Ok(()),
        reqwest::StatusCode::UNAUTHORIZED => Err(ProviderError::Unauthorized),
        _ => Err(ProviderError::UnexpectedStatus {
            status: status.as_u16(),
        }),
    }
}

fn scope_finding(scopes: &[String], accepted: &[&str]) -> Finding {
    if scopes
        .iter()
        .any(|scope| accepted.contains(&scope.as_str()))
    {
        Finding::Granted
    } else {
        Finding::Missing
    }
}

#[derive(Debug, Deserialize)]
struct ListsProbeReply {
    data: Option<ListsProbeData>,
    #[serde(default)]
    errors: Vec<GraphqlError>,
}

#[derive(Debug, Deserialize)]
struct ListsProbeData {
    viewer: Option<ListsProbeViewer>,
}

#[derive(Debug, Deserialize)]
struct ListsProbeViewer {
    lists: Option<serde::de::IgnoredAny>,
}
