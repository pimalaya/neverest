//! # Graph connections
//!
//! What a [`GraphClient`](super::GraphClient) reads of its HTTP host's
//! exchange record ([`Exchange`]) to tell whether a failed request may have
//! reached Graph.
//!
//! The host's layer probes a connection before reusing it and sends a `GET`
//! lost with a reused connection again once (RFC 9112 section 9.3.1).
//!
//! The session closes the connections idle past [`IDLE`] (Graph closes one
//! after about two minutes). It sends a `$batch` of gets, a `POST` the
//! layer never sends again, once more when a reused connection was found
//! dead before any octet of its answer. A read that timed out never is.
//!
//! [`Exchange::written`] says whether a request went whole: a `sendMail`
//! failing past that point with no status may have been delivered.

use std::time::Duration;

use io_free::net::NetError;
use io_http::coroutine::HttpSendError;
use io_msgraph::v1::client::MsgraphClientError;

use crate::http::Exchange;

/// How long a connection may idle before it is closed rather than reused:
/// well below the two minutes after which Graph closes one.
pub(super) const IDLE: Duration = Duration::from_secs(60);

/// Whether `err` is a reused connection found dead before any octet of an
/// answer.
///
/// Reset, aborted, a broken pipe or the end of the stream; never a timed-out
/// read, the server maybe still at work, nor an interruption.
pub(super) fn died(err: &MsgraphClientError, exchange: &Exchange) -> bool {
    if exchange.connected || exchange.heard {
        return false;
    }
    match err.http_send_error() {
        Some(HttpSendError::Net(NetError::Failed(_) | NetError::Eof)) => true,
        Some(HttpSendError::Send(_)) => exchange.ended,
        _ => false,
    }
}

/// Whether `err` is a read that waited past
/// [`READ_TIMEOUT`](crate::http::READ_TIMEOUT).
pub(super) fn timed_out(err: &MsgraphClientError) -> bool {
    matches!(
        err.http_send_error(),
        Some(HttpSendError::Net(NetError::TimedOut))
    )
}
