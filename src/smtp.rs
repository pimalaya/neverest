//! # SMTP host
//!
//! The connection neverest runs io-smtp's commands on for the send channel
//! and `check`: an [`App`] over the channel's view and the [`SmtpSession`]
//! the open gave.
//!
//! SMTP has no tags: once a command failed mid-reply, a late reply would
//! answer the next one, so the session refuses every command after such a
//! failure.

use std::{borrow::Cow, fmt, sync::Arc};

use io_free::buffer::ReadBuffers;
use io_net_std::view::NetView;
use io_sasl::mechanism::Sasl;
use io_smtp::{
    client::{SmtpRun, SmtpSession, error::SmtpClientError},
    rfc5321::ehlo_domain::SmtpEhloDomain,
    send::SMTP_MAX_REPLY_LEN,
    session::{SmtpSessionOpenOptions, transport::SmtpSessionTransport},
};
use url::Url;

use crate::app::{App, net::NetConfig};

/// The size the read buffer starts at, in octets.
const READ_BUFFER_SIZE: usize = 16 * 1024;

/// The size the read buffer may grow to, in octets: a reply may reach
/// io-smtp's bound with bytes of the next one behind it.
const READ_BUFFER_LIMIT: usize = 2 * SMTP_MAX_REPLY_LEN;

/// One SMTP session over its own catalogue.
pub struct SmtpHost {
    /// The catalogue the commands run on.
    pub app: App<'static>,
    /// The session the commands run on.
    pub session: SmtpSession,
}

impl SmtpHost {
    /// Connects to `server` as `view` says, greets it as `domain` and opens
    /// the session, beside the capability lines of the last EHLO.
    ///
    /// The session offers the ALPN protocols of `opts`.
    pub fn connect(
        server: &Url,
        view: Arc<NetView>,
        domain: SmtpEhloDomain<'_>,
        sasl: Option<Sasl>,
        opts: SmtpSessionOpenOptions,
    ) -> Result<(Self, Vec<Cow<'static, str>>), SmtpClientError> {
        let transport = SmtpSessionTransport::from_url(server)?;

        let mut app = App::new(&NetConfig(view));
        app.buffers = ReadBuffers::new(READ_BUFFER_SIZE, READ_BUFFER_LIMIT);

        let (session, data) = app.smtp_session_open(&transport, domain, sasl, &opts)?;
        Ok((Self { app, session }, data.capabilities))
    }
}

impl fmt::Debug for SmtpHost {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("SmtpHost")
            .field("session", &self.session)
            .finish_non_exhaustive()
    }
}

#[cfg(test)]
mod tests {
    use crate::smtp::SmtpHost;

    /// A host moves to the worker thread its connection runs on.
    #[test]
    fn a_host_is_send() {
        fn send<T: Send>() {}

        send::<SmtpHost>();
    }
}
