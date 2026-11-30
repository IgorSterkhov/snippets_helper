pub mod client;
mod ack;
pub(crate) mod comparison;
pub(crate) mod live_comparison;
pub(crate) mod resolution;
mod holds;
pub(crate) mod publication;
mod note_receipts;
pub mod schema;
mod protection;
pub(crate) mod coordinator;
mod session;

use reqwest::{redirect::Policy, Client, Url};
use std::{path::Path, time::Duration};

/// Common transport for the configured desktop API and every consumer of its key.
pub(crate) fn https_client(api_url: &str, ca_path: Option<&str>, timeout: Duration) -> Result<Client, String> {
    let pem = read_ca(ca_path)?;
    https_client_with_pem(api_url, pem.as_deref(), timeout)
}

pub(super) fn read_ca(ca_path: Option<&str>) -> Result<Option<Vec<u8>>, String> {
    if let Some(path) = ca_path.map(str::trim).filter(|p| !p.is_empty()) {
        if !Path::new(path).is_file() {
            return Err("Sync CA file not found or not a regular file; check the path in Settings → Sync".into());
        }
        return std::fs::read(path).map(Some).map_err(|e| format!("Cannot read sync CA file: {e}"));
    }
    Ok(None)
}

pub(crate) fn https_client_with_pem(api_url: &str, pem: Option<&[u8]>, timeout: Duration) -> Result<Client, String> {
    let url = Url::parse(api_url).map_err(|_| "Invalid sync API URL; enter an HTTPS base URL")?;
    if url.scheme() != "https" || !url.has_host() || !url.username().is_empty()
        || url.password().is_some() || url.query().is_some() || url.fragment().is_some() {
        return Err("Sync requires an HTTPS base URL without credentials, query or fragment".into());
    }
    // Do not replay a POST (notes, provider tokens, etc.) at a redirect destination.
    let mut builder = Client::builder().timeout(timeout).https_only(true).redirect(Policy::none());
    if let Some(pem) = pem {
        let cert = reqwest::Certificate::from_pem(pem)
            .map_err(|e| format!("Invalid sync CA certificate (expected PEM): {e}"))?;
        builder = builder.add_root_certificate(cert);
    }
    builder.build().map_err(|e| format!("Cannot configure verified sync HTTPS: {e}"))
}
