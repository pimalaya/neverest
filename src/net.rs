//! # Network deadlines
//!
//! The deadlines every network host gives pimalaya-stream's [`NetHost`],
//! and the host they build.

use std::time::Duration;

use pimalaya_stream::{net::NetHost, proxy::Proxy, tls::Tls};

/// How long a connect, a TLS handshake, a read or a write waits for the
/// server: one minute, each socket operation its own budget.
pub const NET_TIMEOUT: Duration = Duration::from_secs(60);

/// A host connecting with `tls` and `proxy` as its profile 0, every
/// connect, handshake, read and write waiting `timeout` at most.
pub fn net_host(tls: Tls, proxy: Proxy, timeout: Option<Duration>) -> NetHost {
    let mut net = NetHost::new(tls, proxy);
    net.set_connect_timeout(timeout);
    net.set_read_timeout(timeout);
    net.set_write_timeout(timeout);
    net
}
