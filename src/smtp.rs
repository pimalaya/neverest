//! # SMTP host
//!
//! The io-free host neverest runs io-smtp's coroutines on for the send
//! channel and `check`: pimalaya-stream's [`NetHost`], the handle of the
//! session's stream and the buffer its replies are read in.
//!
//! It implements io-smtp's [`SmtpClient`]. SMTP has no tags: once a command
//! failed mid-reply, a late reply would answer the next one, so the host
//! refuses every command after such a failure.

use std::{borrow::Cow, fmt, pin::pin, time::Duration};

use io_free::{
    buffer::ReadBuffer,
    io::Io,
    net::Handle,
    pump::{Pump, PumpState},
};
use io_sasl::mechanism::Sasl;
use io_smtp::{
    client::{SmtpClient, SmtpClientError},
    coroutine::{Smtp, SmtpYield},
    rfc5321::SmtpEhloDomain,
    send::SMTP_MAX_REPLY_LEN,
    session::{SmtpSessionOpenOptions, SmtpSessionTransport, smtp_session_open},
};
use pimalaya_stream::{net::NetHost, proxy::Proxy, tls::Tls};
use url::Url;

use crate::{
    net::{NET_TIMEOUT, net_host},
    sasl::with_client_nonce,
};

/// The size the read buffer starts at, in octets.
const READ_BUFFER_SIZE: usize = 16 * 1024;

/// The size the read buffer may grow to, in octets: a reply may reach
/// io-smtp's bound with bytes of the next one behind it.
const READ_BUFFER_LIMIT: usize = 2 * SMTP_MAX_REPLY_LEN;

/// One SMTP session over neverest's own host.
pub struct SmtpHost {
    net: NetHost,
    buffer: ReadBuffer,
    handle: Handle,
    /// Whether a command lost the connection, refusing every later one.
    lost: bool,
}

impl SmtpHost {
    /// Connects to `server`, greets it as `domain` and opens the session,
    /// returning the host beside the capability lines of the last EHLO.
    ///
    /// The session offers the ALPN protocols of `tls`. The connect, the TLS
    /// handshake, each read and each write wait [`NET_TIMEOUT`] at most.
    pub fn connect(
        server: &Url,
        domain: SmtpEhloDomain<'_>,
        tls: Tls,
        proxy: Proxy,
        sasl: Option<Sasl>,
        session: SmtpSessionOpenOptions,
    ) -> Result<(Self, Vec<Cow<'static, str>>), SmtpClientError> {
        let timeout = Some(NET_TIMEOUT);
        Self::connect_with(server, domain, tls, proxy, sasl, session, timeout)
    }

    /// Connects as [`SmtpHost::connect`] does, every connect, handshake,
    /// read and write waiting `timeout` at most.
    pub(crate) fn connect_with(
        server: &Url,
        domain: SmtpEhloDomain<'_>,
        tls: Tls,
        proxy: Proxy,
        sasl: Option<Sasl>,
        mut session: SmtpSessionOpenOptions,
        timeout: Option<Duration>,
    ) -> Result<(Self, Vec<Cow<'static, str>>), SmtpClientError> {
        session.alpn = tls.rustls.alpn.clone();

        let transport = SmtpSessionTransport::from_url(server)?;

        let mut host = Self {
            net: net_host(tls, proxy, timeout),
            buffer: ReadBuffer::new(READ_BUFFER_SIZE, READ_BUFFER_LIMIT),
            handle: Handle(0),
            lost: false,
        };

        let sasl = sasl.map(with_client_nonce);
        let open = smtp_session_open(Io::<Smtp>::new(), &transport, &domain, sasl, &session);
        let (handle, data) = host.run(open)?;
        host.handle = handle;

        Ok((host, data.capabilities))
    }
}

impl fmt::Debug for SmtpHost {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("SmtpHost")
            .field("handle", &self.handle)
            .field("lost", &self.lost)
            .finish_non_exhaustive()
    }
}

impl SmtpClient for SmtpHost {
    fn run<F, T, E>(&mut self, coroutine: F) -> Result<T, SmtpClientError>
    where
        F: Future<Output = Result<T, E>>,
        SmtpClientError: From<E>,
    {
        if self.lost {
            return Err(SmtpClientError::ConnectionLost);
        }

        let coroutine = pin!(coroutine);
        let mut pump = Pump::<Smtp, _, _>::new(coroutine, &mut self.buffer);

        let output = loop {
            match pump.resume() {
                PumpState::Yielded { request, answer } => match request {
                    SmtpYield::Net(ask) => self.net.answer(ask, answer),
                },
                PumpState::Complete(output) => break output,
            }
        };

        let output = output.map_err(SmtpClientError::from);
        self.lost = output
            .as_ref()
            .is_err_and(SmtpClientError::is_connection_lost);
        output
    }

    fn handle(&self) -> Handle {
        self.handle
    }
}

#[cfg(test)]
mod tests {
    use std::{
        io::{BufRead, BufReader, Read, Write},
        net::{Ipv4Addr, TcpListener, TcpStream},
        sync::mpsc,
        thread,
        time::Duration,
    };

    use io_sasl::{mechanism::Sasl, rfc5801::SaslGs2ChannelBinding, rfc5802::SaslScramCreds};
    use io_smtp::{
        client::{SmtpClient, SmtpClientError},
        message::SmtpMessageSendOptions,
        rfc5321::{SmtpForwardPath, SmtpMailbox, SmtpReversePath},
        session::SmtpSessionOpenOptions,
    };
    use pimalaya_stream::{proxy::Proxy, tls::Tls};
    use secrecy::SecretString;
    use url::Url;

    use crate::smtp::SmtpHost;

    /// The deadline the tests give the host.
    const DEADLINE: Duration = Duration::from_millis(200);

    /// Connects to `server` without authenticating, every connect,
    /// handshake, read and write waiting [`DEADLINE`] at most.
    fn connect(server: &str) -> Result<SmtpHost, SmtpClientError> {
        let server = Url::parse(server).unwrap();
        let session = SmtpSessionOpenOptions::default();
        let domain = Ipv4Addr::LOCALHOST.into();
        let deadline = Some(DEADLINE);
        let opened = SmtpHost::connect_with(
            &server,
            domain,
            Tls::default(),
            Proxy::None,
            None,
            session,
            deadline,
        );
        opened.map(|(host, _)| host)
    }

    /// Accepts one connection, greets it and answers its EHLO, then hands
    /// the stream to `then`.
    fn serve(then: impl FnOnce(TcpStream) + Send + 'static) -> u16 {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();

        thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            stream.write_all(b"220 sink\r\n").unwrap();
            let mut line = String::new();
            BufReader::new(&mut stream).read_line(&mut line).unwrap();
            stream.write_all(b"250 sink\r\n").unwrap();
            then(stream);
        });

        port
    }

    /// Runs `call` off the test's thread, `None` when it is still blocked
    /// 10 s later.
    fn within<T: Send + 'static>(call: impl FnOnce() -> T + Send + 'static) -> Option<T> {
        let (tx, rx) = mpsc::channel();
        thread::spawn(move || {
            let _ = tx.send(call());
        });
        rx.recv_timeout(Duration::from_secs(10)).ok()
    }

    /// A server accepting the connection and never answering the
    /// ClientHello fails the connect at the deadline.
    #[test]
    fn a_silent_tls_peer_fails_the_connect_at_the_deadline() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();

        thread::spawn(move || {
            let (_stream, _) = listener.accept().unwrap();
            thread::sleep(Duration::from_secs(30));
        });

        let res = within(move || connect(&format!("smtps://127.0.0.1:{port}")).map(|_| ()));
        let err = res.expect("connect still blocked 10 s after a 200 ms deadline");
        assert!(err.unwrap_err().is_connection_lost());
    }

    /// A server accepting the connection and never greeting fails the
    /// greeting's read at the deadline.
    #[test]
    fn a_silent_peer_fails_the_read_at_the_deadline() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();

        thread::spawn(move || {
            let (_stream, _) = listener.accept().unwrap();
            thread::sleep(Duration::from_secs(30));
        });

        let res = within(move || connect(&format!("smtp://127.0.0.1:{port}")).map(|_| ()));
        let err = res.expect("greeting still read 10 s after a 200 ms deadline");
        assert!(err.unwrap_err().is_connection_lost());
    }

    /// A server that stops reading fails a large message at the deadline,
    /// and the next command is refused unwritten.
    #[test]
    fn a_peer_not_reading_fails_a_write_at_the_deadline() {
        let port = serve(|mut stream| {
            let mut reader = BufReader::new(stream.try_clone().unwrap());
            for reply in ["250 ok\r\n", "250 ok\r\n", "354 go\r\n"] {
                let mut line = String::new();
                reader.read_line(&mut line).unwrap();
                stream.write_all(reply.as_bytes()).unwrap();
            }
            thread::sleep(Duration::from_secs(30));
        });

        let mut host = connect(&format!("smtp://127.0.0.1:{port}")).unwrap();
        let res = within(move || {
            let from = SmtpMailbox::try_from("a@x.org").unwrap();
            let to = SmtpMailbox::try_from("b@y.org").unwrap();
            let message = vec![b'x'; 64 << 20];
            let sent = host.message_send(
                SmtpReversePath::SmtpMailbox(from),
                vec![SmtpForwardPath(to)],
                &message,
                SmtpMessageSendOptions::default(),
            );
            (sent.map(|_| ()), host.noop())
        });
        let (sent, next) = res.expect("data still written 10 s after a 200 ms deadline");

        assert!(sent.unwrap_err().is_connection_lost());
        assert!(
            matches!(next, Err(SmtpClientError::ConnectionLost)),
            "{next:?}"
        );
    }

    /// A command failing mid-reply loses the connection: the next one is
    /// refused unwritten, so the late reply cannot answer it.
    #[test]
    fn a_command_after_a_lost_connection_is_refused_unwritten() {
        let (late, send_late) = mpsc::channel::<()>();
        let (done, rest) = mpsc::channel();

        let port = serve(move |mut stream| {
            let mut reader = BufReader::new(stream.try_clone().unwrap());
            let mut line = String::new();
            reader.read_line(&mut line).unwrap();
            let _ = send_late.recv();
            stream.write_all(b"250 late\r\n").unwrap();

            let mut bytes = Vec::new();
            let _ = reader.read_to_end(&mut bytes);
            let _ = done.send(bytes);
        });

        let mut host = connect(&format!("smtp://127.0.0.1:{port}")).unwrap();
        let res = within(move || (host.noop(), host));
        let (noop, mut host) = res.expect("NOOP still read 10 s after a 200 ms deadline");
        assert!(noop.unwrap_err().is_connection_lost());

        late.send(()).unwrap();
        thread::sleep(Duration::from_millis(100));

        let again = host.noop();
        assert!(
            matches!(again, Err(SmtpClientError::ConnectionLost)),
            "{again:?}"
        );

        drop(host);
        let rest = rest.recv_timeout(Duration::from_secs(10)).unwrap();
        assert!(rest.is_empty(), "{}", String::from_utf8_lossy(&rest));
    }

    /// SCRAM-SHA-256 credentials carrying no nonce, as an account resolves
    /// them.
    fn scram() -> Sasl {
        Sasl::ScramSha256(SaslScramCreds {
            username: String::from("u"),
            password: SecretString::from("p"),
            nonce: Vec::new(),
            channel_binding: SaslGs2ChannelBinding::Unsupported,
        })
    }

    /// The line a client authenticating with SCRAM-SHA-256 sends after the
    /// EHLO of a server offering it, `None` when it sends none.
    fn scram_line() -> Option<String> {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let (tx, rx) = mpsc::channel();

        thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            stream.write_all(b"220 sink\r\n").unwrap();
            let mut reader = BufReader::new(stream.try_clone().unwrap());
            let mut line = String::new();
            reader.read_line(&mut line).unwrap();
            stream
                .write_all(b"250-sink\r\n250 AUTH SCRAM-SHA-256\r\n")
                .unwrap();
            line.clear();
            let read = reader.read_line(&mut line).unwrap_or(0);
            let _ = tx.send((read > 0).then_some(line));
        });

        let server = Url::parse(&format!("smtp://127.0.0.1:{port}")).unwrap();
        let session = SmtpSessionOpenOptions::default();
        let opened = SmtpHost::connect_with(
            &server,
            Ipv4Addr::LOCALHOST.into(),
            Tls::default(),
            Proxy::None,
            Some(scram()),
            session,
            Some(DEADLINE),
        );
        drop(opened);
        rx.recv_timeout(Duration::from_secs(10)).unwrap()
    }

    /// Each connection authenticating with SCRAM-SHA-256 sends a client
    /// nonce of its own, though the account carries none.
    #[test]
    fn each_connection_authenticates_with_a_nonce_of_its_own() {
        let first = scram_line().expect("no AUTH sent");
        let second = scram_line().expect("no AUTH sent");

        assert!(first.starts_with("AUTH SCRAM-SHA-256"), "{first}");
        assert_ne!(first, second);
    }

    /// A host moves to the worker thread its connection runs on.
    #[test]
    fn a_host_is_send() {
        fn send<T: Send>() {}

        send::<SmtpHost>();
    }
}
