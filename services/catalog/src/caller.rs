//! The product that sent a request, as Edge names it.

use axum::http::HeaderMap;
use ratatoskr_github_catalog::MutationSource;

use crate::repository_api::ApiFault;

/// The kind of the authenticated session. Edge removes every copy that a client sends and writes
/// its own.
const SESSION_KIND_HEADER: &str = "x-ratatoskr-session-kind";

/// Reads the calling product of a write. A request without a known kind did not come through Edge
/// or has a session that may not write here, so it is refused and no product is guessed.
pub(crate) fn mutation_source(headers: &HeaderMap) -> Result<MutationSource, ApiFault> {
    match headers
        .get(SESSION_KIND_HEADER)
        .and_then(|value| value.to_str().ok())
    {
        // Platform opens this kind for the assertion of the Telegram bot too.
        Some("telegram_mini_app") => Ok(MutationSource::Telegram),
        Some("browser") => Ok(MutationSource::Web),
        Some("device") => Ok(MutationSource::Device),
        Some("api_token") => Ok(MutationSource::ApiToken),
        Some("service") => Ok(MutationSource::Service),
        _ => Err(ApiFault::Unauthenticated),
    }
}
