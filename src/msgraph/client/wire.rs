//! # Graph connections
//!
//! What a [`GraphClient`] reads of its HTTP host's exchange record
//! ([`Exchange`]) to tell whether a failed request may have reached Graph.
//!
//! [`GraphClient`]: crate::msgraph::client::GraphClient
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

use std::time::{Duration, Instant};

use io_http::coroutine::HttpSendError;
use io_msgraph::v1::send::MsgraphSendError;
use io_net::NetError;

use crate::app::net::Exchange;

/// How long a connection may idle before it is closed rather than reused:
/// well below the two minutes after which Graph closes one.
pub(super) const IDLE: Duration = Duration::from_secs(60);

/// Whether connections last used at `used` idled past [`IDLE`] by `now`:
/// closed rather than reused.
pub(super) fn idle(used: Option<Instant>, now: Instant) -> bool {
    used.is_some_and(|used| now.saturating_duration_since(used) > IDLE)
}

/// Whether a request that failed with `err` goes again on a new connection.
///
/// Only one that `reads` (a `$batch` of gets: the layer sends a `GET` again
/// itself), on a reused connection found dead ([`died`]); never a write.
pub(super) fn resend(reads: bool, err: &MsgraphSendError, exchange: &Exchange) -> bool {
    reads && died(err, exchange)
}

/// Whether a send that failed with `err` may have been taken: written whole
/// with no answer read whole.
///
/// A status or a redirect is an answer; one that did not parse may be a
/// 2xx, so it counts as none.
pub(super) fn unanswered(err: &MsgraphSendError, exchange: &Exchange) -> bool {
    let verdict = matches!(
        err,
        MsgraphSendError::Api(_) | MsgraphSendError::UnexpectedRedirect(_)
    );
    !verdict && exchange.written
}

/// Whether `err` is a reused connection found dead before any octet of an
/// answer.
///
/// Reset, aborted, a broken pipe or the end of the stream; never a timed-out
/// read, the server maybe still at work, nor an interruption.
pub(super) fn died(err: &MsgraphSendError, exchange: &Exchange) -> bool {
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
pub(super) fn timed_out(err: &MsgraphSendError) -> bool {
    matches!(
        err.http_send_error(),
        Some(HttpSendError::Net(NetError::TimedOut))
    )
}

#[cfg(test)]
mod tests {
    use std::{
        error::Error,
        fmt,
        time::{Duration, Instant},
    };

    use io_http::{coroutine::HttpSendError, rfc9112::send::Http11SendError};
    use io_msgraph::v1::send::{MsgraphApiError, MsgraphSendError};
    use io_net::NetError;
    use url::Url;

    use crate::{
        app::net::Exchange,
        msgraph::client::wire::{IDLE, died, idle, resend, timed_out, unanswered},
    };

    #[derive(Debug)]
    struct Reset;

    impl fmt::Display for Reset {
        fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
            f.write_str("connection reset")
        }
    }

    impl Error for Reset {}

    fn net(err: NetError) -> MsgraphSendError {
        MsgraphSendError::Send(HttpSendError::Net(err))
    }

    fn reset() -> MsgraphSendError {
        net(NetError::failed(Reset))
    }

    fn api(status: u16) -> MsgraphSendError {
        MsgraphSendError::Api(Box::new(MsgraphApiError {
            status,
            ..Default::default()
        }))
    }

    /// The exchange of a request sent over a reused connection.
    fn reused() -> Exchange {
        Exchange {
            written: true,
            ..Default::default()
        }
    }

    #[test]
    fn a_reused_connection_ending_or_reset_unanswered_died() {
        for err in [net(NetError::Eof), reset()] {
            assert!(died(&err, &reused()), "{err:?}");
        }

        let ended = Exchange {
            ended: true,
            ..reused()
        };
        let eof = MsgraphSendError::Send(HttpSendError::Send(Http11SendError::Eof));
        assert!(died(&eof, &ended));
        assert!(!died(&eof, &reused()), "an end the host did not read");
    }

    /// A batch of gets lost on the connection it opened is not sent again:
    /// only a reused connection may have died before it.
    #[test]
    fn a_batch_of_gets_lost_on_a_fresh_connection_is_not_sent_again() {
        let fresh = Exchange {
            connected: true,
            ..reused()
        };
        assert!(!died(&reset(), &fresh));
        assert!(!resend(true, &reset(), &fresh));
    }

    /// A batch of gets cut off once its answer began is not sent again: the
    /// server read it, and may still be at work on it.
    #[test]
    fn a_batch_of_gets_cut_mid_answer_is_not_sent_again() {
        let heard = Exchange {
            heard: true,
            ..reused()
        };
        assert!(!died(&reset(), &heard));
        assert!(!resend(true, &reset(), &heard));
    }

    /// A JSON batch of gets reads only, so it goes again on a reused
    /// connection found dead, like a `GET`.
    #[test]
    fn a_batch_of_gets_on_a_dead_connection_is_sent_again() {
        assert!(resend(true, &reset(), &reused()));
        assert!(resend(true, &net(NetError::Eof), &reused()));
    }

    /// A request that writes (a move is a `POST`) is never sent again, even
    /// on a connection that died before answering: it may have landed.
    #[test]
    fn a_post_on_a_dead_connection_is_not_sent_again() {
        assert!(!resend(false, &reset(), &reused()));
        assert!(!resend(false, &net(NetError::Eof), &reused()));
    }

    /// A read that timed out may be a server still at work: never sent
    /// again, nor an interruption nor an answer.
    #[test]
    fn a_timed_out_read_is_never_sent_again() {
        let timeout = net(NetError::TimedOut);
        assert!(timed_out(&timeout));
        assert!(!died(&timeout, &reused()));
        assert!(!resend(true, &timeout, &reused()));

        assert!(!timed_out(&reset()));
        assert!(!died(&net(NetError::Interrupted), &reused()));
        assert!(!died(&api(503), &reused()));
    }

    /// A connection idle past a minute is dropped before the next request,
    /// below the two minutes after which Graph closes it.
    #[test]
    fn an_idle_connection_is_not_reused() {
        let now = Instant::now();
        let long_ago = now.checked_sub(IDLE + Duration::from_secs(1));
        let lately = now.checked_sub(Duration::from_secs(1));

        assert!(idle(long_ago, now));
        assert!(!idle(lately, now));
        assert!(!idle(None, now), "nothing used, nothing to close");
    }

    /// A send answered, whatever the status, carries its verdict: a status
    /// or a redirect answers the request.
    #[test]
    fn a_send_answered_is_settled_whatever_the_status() {
        assert!(!unanswered(&api(503), &reused()));
        assert!(!unanswered(&api(202), &reused()));

        let moved = Url::parse("https://graph.microsoft.com/elsewhere").unwrap();
        let redirect = MsgraphSendError::UnexpectedRedirect(moved);
        assert!(!unanswered(&redirect, &reused()));
    }

    /// A send written whole, then cut off unanswered, may have been taken:
    /// an end, a reset, a timeout or an answer cut short.
    #[test]
    fn a_send_written_whole_and_not_answered_whole_is_unanswered() {
        let cut = MsgraphSendError::Send(HttpSendError::Send(Http11SendError::Eof));
        for err in [net(NetError::Eof), reset(), net(NetError::TimedOut), cut] {
            assert!(unanswered(&err, &reused()), "{err:?}");
        }
    }

    /// A send refused before any request, or not written whole, went
    /// nowhere.
    #[test]
    fn a_send_not_written_whole_is_answered_as_never_sent() {
        let refused = MsgraphSendError::InvalidRequest(String::from("bad user"));
        assert!(!unanswered(&refused, &Exchange::default()));
        assert!(!unanswered(&reset(), &Exchange::default()));
    }
}
