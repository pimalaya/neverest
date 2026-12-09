//! # TLS configuration
//!
//! What neverest reads of the `tls` table every network backend and send
//! channel holds, pimalaya-config's [`TlsConfig`]: whether a connection is
//! secured at all, and the table as a check row reports it.

use pimalaya_cli::account::BackendCheckTls;
use pimalaya_config::net::{RustlsCryptoConfig, TlsConfig, TlsProviderConfig};

/// The table as a check row reports it, `null` where the build's default
/// answers.
pub fn checked(tls: &TlsConfig) -> BackendCheckTls {
    let provider = tls.provider.as_ref().map(|provider| match provider {
        TlsProviderConfig::Rustls => "rustls",
        TlsProviderConfig::NativeTls => "native-tls",
    });
    let crypto = tls.rustls.crypto.as_ref().map(|crypto| match crypto {
        RustlsCryptoConfig::Aws => "aws",
        RustlsCryptoConfig::Ring => "ring",
    });

    BackendCheckTls {
        provider: provider.map(String::from),
        crypto: crypto.map(String::from),
        cert: tls.cert.as_ref().map(|cert| cert.display().to_string()),
        client_cert: tls
            .client
            .as_ref()
            .map(|client| client.cert.display().to_string()),
    }
}

/// Whether a connection to `server`, `default` the scheme of a bare
/// authority, runs over TLS: its scheme is no cleartext one, or it upgrades.
pub fn secured(server: &str, default: &str, starttls: bool) -> bool {
    let scheme = match server.split_once("://") {
        Some((scheme, _)) => scheme.to_ascii_lowercase(),
        None => default.to_owned(),
    };

    starttls || !matches!(scheme.as_str(), "imap" | "smtp" | "http")
}
