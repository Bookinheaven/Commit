//! Strict loopback-only endpoint validation for local-first provider access.
//!
//! Remote endpoints, cloud fallbacks, credentials in URLs, and non-HTTP(S)
//! schemes are explicitly rejected in M5.1.

use crate::provider::model::{ProviderError, ProviderErrorKind};
use url::{Host, Url};

/// Validate that `raw_url` parses cleanly as an HTTP(S) URL targeting loopback only.
///
/// Allowed hosts:
/// - `127.0.0.0/8` (IPv4 loopback)
/// - `::1` (IPv6 loopback)
/// - `localhost` (exact case-insensitive match)
///
/// Rejects remote domains, private/LAN IPs, `0.0.0.0`, `[::]`, embedded userinfo,
/// query strings, fragments, and non-HTTP(S) schemes.
pub fn validate_loopback_endpoint(raw_url: &str) -> Result<Url, ProviderError> {
    let trimmed = raw_url.trim();
    if trimmed.is_empty() {
        return Err(ProviderError::simple(
            ProviderErrorKind::InvalidEndpoint,
            "provider endpoint URL must not be empty",
        ));
    }

    let url = Url::parse(trimmed).map_err(|err| {
        ProviderError::simple(
            ProviderErrorKind::InvalidEndpoint,
            format!("invalid provider endpoint URL: {err}"),
        )
    })?;

    match url.scheme() {
        "http" | "https" => {}
        other => {
            return Err(ProviderError::simple(
                ProviderErrorKind::InvalidEndpoint,
                format!("unsupported endpoint scheme '{other}'; expected http or https"),
            ));
        }
    }

    if !url.username().is_empty() || url.password().is_some() {
        return Err(ProviderError::simple(
            ProviderErrorKind::InvalidEndpoint,
            "endpoint URL must not contain embedded credentials",
        ));
    }

    if url.query().is_some() || url.fragment().is_some() {
        return Err(ProviderError::simple(
            ProviderErrorKind::InvalidEndpoint,
            "endpoint URL must not contain query parameters or fragments",
        ));
    }

    let is_loopback = match url.host() {
        Some(Host::Ipv4(ip)) => ip.is_loopback(),
        Some(Host::Ipv6(ip)) => ip.is_loopback(),
        Some(Host::Domain(domain)) => domain.eq_ignore_ascii_case("localhost"),
        None => false,
    };

    if !is_loopback {
        return Err(ProviderError::simple(
            ProviderErrorKind::InvalidEndpoint,
            "remote endpoints are disallowed in local-only mode; only loopback addresses (127.0.0.1, ::1, localhost) are permitted",
        ));
    }

    Ok(url)
}

/// Join an API path (e.g. `"/api/chat"`) onto a validated base endpoint URL.
pub fn join_api_path(base: &Url, path: &str) -> Result<Url, ProviderError> {
    let mut joined = base.clone();
    let base_path = joined.path().trim_end_matches('/');
    let rel = path.trim_start_matches('/');
    joined.set_path(&format!("{base_path}/{rel}"));
    Ok(joined)
}
