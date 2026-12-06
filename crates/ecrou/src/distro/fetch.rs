//! HTTP text fetching and checksum indexes
//!
//! Part of distro reference handling; see [`crate::distro`] for the whole.

use anyhow::anyhow;
use anyhow::Context;
use std::time::Duration;

/// GET a small text artifact: a release index or a checksum file.
pub(super) fn fetch_text(url: &str) -> anyhow::Result<String> {
    let client = crate::download::http_client(Some(Duration::from_secs(30)))?;
    let response = client
        .get(url)
        .send()
        .with_context(|| format!("failed to fetch {url}"))?;
    if !response.status().is_success() {
        return Err(anyhow!("{url} answered HTTP {}", response.status()));
    }
    response
        .text()
        .with_context(|| format!("failed to read {url}"))
}

/// Split a sha256sum-style body into `(file name, digest)` pairs: lines
/// of `<hex>  <name>` or `<hex> *<name>` (the binary-mode marker).
pub(super) fn parse_sums(text: &str) -> Vec<(String, String)> {
    text.lines()
        .filter_map(|line| {
            let mut fields = line.split_whitespace();
            let (digest, name) = (fields.next()?, fields.next()?);
            Some((
                name.trim_start_matches('*').to_string(),
                digest.to_lowercase(),
            ))
        })
        .collect()
}

/// The digest an index names for `filename`.
pub(super) fn expected_digest(text: &str, filename: &str) -> Option<String> {
    parse_sums(text)
        .into_iter()
        .find(|(name, _)| name == filename)
        .map(|(_, digest)| digest)
}
