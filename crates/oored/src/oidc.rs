use std::time::Duration;

use anyhow::{Context, anyhow};
use openidconnect::IssuerUrl;
use openidconnect::core::CoreProviderMetadata;

#[derive(Debug, Clone)]
pub struct DiscoveredProvider {
    pub issuer: String,
    pub authorization_endpoint: String,
    pub token_endpoint: String,
    pub userinfo_endpoint: Option<String>,
    pub jwks_uri: String,
    pub scopes_supported: Vec<String>,
}

/// Perform OIDC discovery for the given issuer URL.
///
/// Fetches `.well-known/openid-configuration` and validates the provider.
/// Returns discovered metadata or an error.
///
/// The HTTP client is configured with a 10-second timeout and does not
/// follow redirects (to prevent SSRF vulnerabilities, per openidconnect
/// crate recommendations).
pub async fn discover_provider(issuer_url: &str) -> anyhow::Result<DiscoveredProvider> {
    let issuer =
        IssuerUrl::new(issuer_url.to_string()).map_err(|e| anyhow!("Invalid issuer URL: {e}"))?;

    let http_client = reqwest::Client::builder()
        .timeout(Duration::from_secs(10))
        .redirect(reqwest::redirect::Policy::none())
        .build()
        .map_err(|e| anyhow!("OIDC discovery failed: failed to build HTTP client: {e}"))?;

    let provider_metadata = CoreProviderMetadata::discover_async(issuer, &http_client)
        .await
        .map_err(|e| anyhow!("OIDC discovery failed: {e}"))?;

    let authorization_endpoint = provider_metadata.authorization_endpoint().to_string();

    // Extract the token endpoint (required for code flow)
    let token_endpoint = provider_metadata
        .token_endpoint()
        .context("Missing required endpoints: token_endpoint is required but not present in provider metadata")?
        .to_string();

    let userinfo_endpoint = provider_metadata.userinfo_endpoint().map(|u| u.to_string());

    let jwks_uri = provider_metadata.jwks_uri().to_string();

    let scopes_supported = provider_metadata
        .scopes_supported()
        .map_or_default(|scopes| scopes.iter().map(|s| s.to_string()).collect());

    // Extract the validated issuer (as returned by the provider)
    let issuer = provider_metadata.issuer().to_string();

    Ok(DiscoveredProvider {
        issuer,
        authorization_endpoint,
        token_endpoint,
        userinfo_endpoint,
        jwks_uri,
        scopes_supported,
    })
}
