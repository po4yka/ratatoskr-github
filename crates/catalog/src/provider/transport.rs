//! The bounded HTTP client behind the provider gateway (XR-021 CONTRACTS.md R2-08 d).

use std::{sync::Arc, time::Duration};

use super::{ProviderError, ReqwestGithubApi};

/// Longest wait to establish a provider connection; fixed, not configurable.
const CONNECT_TIMEOUT: Duration = Duration::from_secs(5);

/// The client name on every request. GitHub rejects a request without a `User-Agent`.
const USER_AGENT: &str = concat!("ratatoskr-github-catalog/", env!("CARGO_PKG_VERSION"));

/// Default longest wait for one whole provider exchange.
const DEFAULT_TOTAL_TIMEOUT: Duration = Duration::from_secs(30);

/// The TLS configuration of the provider client: the aws-lc-rs provider and the compiled-in Mozilla
/// trust anchors from `webpki-roots`, so the trust decision does not depend on the host store.
/// reqwest passes a preconfigured configuration through unchanged, so the `http/1.1` ALPN offer
/// that reqwest sets on a configuration it builds itself is set here.
fn tls_config() -> Result<rustls::ClientConfig, rustls::Error> {
    let roots = rustls::RootCertStore {
        roots: webpki_roots::TLS_SERVER_ROOTS.to_vec(),
    };
    let mut config = rustls::ClientConfig::builder_with_provider(Arc::new(
        rustls::crypto::aws_lc_rs::default_provider(),
    ))
    .with_safe_default_protocol_versions()?
    .with_root_certificates(roots)
    .with_no_client_auth();
    config.alpn_protocols = vec![b"http/1.1".to_vec()];
    Ok(config)
}

fn client(total: Duration) -> Result<reqwest::Client, ProviderError> {
    let builder = reqwest::Client::builder();
    // reqwest has no public constructor for its error type. A TLS configuration that cannot be
    // built becomes an unrecognized preconfigured backend, and `build` then fails with a
    // reqwest builder error, which keeps the failure a `ProviderError::Transport`.
    let builder = match tls_config() {
        Ok(tls) => builder.tls_backend_preconfigured(tls),
        Err(_) => builder.tls_backend_preconfigured(()),
    };
    builder
        .user_agent(USER_AGENT)
        .redirect(reqwest::redirect::Policy::none())
        .connect_timeout(CONNECT_TIMEOUT)
        .timeout(total)
        .build()
        .map_err(ProviderError::Transport)
}

impl ReqwestGithubApi {
    /// Builds a gateway against an injectable API base URL. Every request is bounded by a
    /// connect timeout of [`CONNECT_TIMEOUT`] and a total timeout of [`DEFAULT_TOTAL_TIMEOUT`];
    /// a request that exceeds its bound fails as [`ProviderError::Transport`].
    ///
    /// # Errors
    ///
    /// Returns [`ProviderError::Transport`] when the HTTP client cannot be
    /// built.
    pub fn for_base_url(base_url: &str) -> Result<Self, ProviderError> {
        Ok(Self {
            http: client(DEFAULT_TOTAL_TIMEOUT)?,
            base_url: base_url.trim_end_matches('/').to_owned(),
        })
    }

    /// Rebuilds the gateway with another total timeout for every request.
    ///
    /// # Errors
    ///
    /// Returns [`ProviderError::Transport`] when the HTTP client cannot be built.
    pub fn with_timeout(mut self, total: Duration) -> Result<Self, ProviderError> {
        self.http = client(total)?;
        Ok(self)
    }
}
