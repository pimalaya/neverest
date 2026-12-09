//! # IMAP host
//!
//! The catalogue an IMAP connection runs io-imap's commands on, and
//! [`ImapHost`], one connection: neverest's net module, io-imap's tags, the
//! read buffers and the [`ImapSession`] the open gave.
//!
//! Its body module ([`crate::imap::body`]) is lent the sync's sinks and
//! sources for one streamed command, so no body is held whole. The
//! catalogue is built around each command from the parts the host keeps,
//! the lent storage borrowed for that command alone.
//!
//! Once a command lost the connection, the rest of its response would
//! answer the next one, so the session refuses every later command, a
//! streamed one included, until the connector opens a new connection.

use std::{
    io::{self, Read, Write},
    marker::PhantomData,
    mem,
    num::NonZeroU32,
    sync::Arc,
};

use anyhow::Result;
use io_free::{app::Module as _, buffer::ReadBuffers, net::Handle};
use io_free_hosts::{env::std::EnvHostStd, net::view::NetView, random::RandomHost};
use io_imap::{
    body::ImapMessageBodies,
    client::{ImapBodyRun, ImapRun, ImapSession, error::ImapClientError},
    rfc3501::{
        append::{ImapMessageAppendOptions, ImapMessageAppendOutput},
        fetch_stream::ImapMessageFetchStreamOptions,
        fetch_stream_batch::ImapMessageFetchStreamBatchOptions,
    },
    send::IMAP_MAX_MESSAGE_LEN,
    session::{ImapSessionOpenOptions, ImapSessionTransport},
    tag::ImapTags,
    types::{mailbox::Mailbox, response::Capability, sequence::SequenceSet},
};
use io_sasl::mechanism::Sasl;
use url::Url;

use crate::{
    app::net::NetModule,
    imap::body::{BodyHost, BodySink, BodySinks, BodySlot, BodySource},
};

/// The size each read buffer starts at, in octets.
const READ_BUFFER_SIZE: usize = 16 * 1024;

/// The size a read buffer may grow to, in octets: a response may reach
/// io-imap's bound with bytes of the next one behind it.
const READ_BUFFER_LIMIT: usize = 2 * IMAP_MAX_MESSAGE_LEN;

io_free::app! {
    net: crate::app::net;
    env: io_free_hosts::env::std;
    random: io_free_hosts::random;
    tag: io_imap::tag;
    body: crate::imap::body;
}

/// One IMAP connection: the parts of its catalogue and its session.
pub struct ImapHost {
    view: Arc<NetView>,
    net: NetModule,
    tags: ImapTags,
    buffers: ReadBuffers,
    /// The session the commands run on.
    pub session: ImapSession,
}

impl ImapHost {
    /// Connects to `server` as `view` says and opens the session, returning
    /// the host beside the capabilities the session ended on.
    ///
    /// The session offers the ALPN protocols of `opts`.
    pub fn connect(
        server: &Url,
        view: Arc<NetView>,
        sasl: Option<Sasl>,
        opts: ImapSessionOpenOptions,
    ) -> Result<(Self, Vec<Capability<'static>>), ImapClientError> {
        let transport = ImapSessionTransport::from_url(server)?;

        let mut host = Self {
            net: NetModule::new(Arc::clone(&view)),
            view,
            tags: ImapTags::default(),
            buffers: buffers(),
            session: ImapSession::new(Handle(0)),
        };

        let (opened, _) = host.run(None, |app, _| app.imap_session_open(&transport, sasl, opts));
        let (session, capabilities) = opened?;
        host.session = session;

        Ok((host, capabilities))
    }

    /// Runs one command on the session.
    pub fn command<T>(&mut self, f: impl FnOnce(&mut App<'_>, &mut ImapSession) -> T) -> T {
        self.run(None, f).0
    }

    /// `FETCH <id> (BODY.PEEK[])` moving the body into `sink`.
    ///
    /// Peek leaves `\Seen` untouched; a missing id completes with an empty
    /// sink.
    pub fn fetch_body_stream(&mut self, id: NonZeroU32, uid: bool, sink: impl Write) -> Result<()> {
        let opts = ImapMessageFetchStreamOptions {
            uid,
            ..Default::default()
        };

        let mut body = BodySink(sink);
        let (fetched, failed) = self.run(Some(&mut body), |app, session| {
            app.imap_message_fetch_stream(session, id, opts)
        });

        kept(fetched, failed)
    }

    /// `UID FETCH <set> (UID BODY.PEEK[])` moving each body into the sink
    /// `open` gives for its UID, which `done` commits.
    ///
    /// A UID the server answers nothing for calls neither.
    pub fn fetch_bodies_stream<S: Write>(
        &mut self,
        sequence_set: SequenceSet,
        uid: bool,
        open: impl FnMut(u32) -> io::Result<S>,
        done: impl FnMut(u32, S) -> io::Result<()>,
    ) -> Result<()> {
        let opts = ImapMessageFetchStreamBatchOptions {
            uid,
            ..Default::default()
        };

        let mut body = BodySinks {
            open,
            done,
            current: None,
        };
        let (fetched, failed) = self.run(Some(&mut body), |app, session| {
            app.imap_message_fetch_stream_batch(session, sequence_set, opts)
        });

        kept(fetched, failed)
    }

    /// `APPEND` writing `len` octets read from `source`.
    ///
    /// `len` must match the source: a shorter one leaves the server waiting
    /// for the rest of the literal, which loses the connection. A `len` past
    /// what a literal announces fails before anything is written.
    pub fn append_stream(
        &mut self,
        mailbox: Mailbox<'_>,
        source: impl Read,
        len: usize,
        opts: ImapMessageAppendOptions,
    ) -> Result<ImapMessageAppendOutput> {
        let mut body = BodySource(source);
        let (appended, failed) = self.run(Some(&mut body), |app, session| {
            app.imap_message_append_stream(session, mailbox, len, opts)
        });

        kept(appended, failed)
    }

    /// Runs `f` on the catalogue built from the parts the host keeps, `body`
    /// lent to its body module.
    ///
    /// The parts are taken back after, with the storage's first failure.
    fn run<'b, T>(
        &mut self,
        body: Option<&'b mut dyn BodyHost>,
        f: impl FnOnce(&mut App<'b>, &mut ImapSession) -> T,
    ) -> (T, Option<io::Error>) {
        let mut app = App {
            modules: AppModules {
                net: mem::replace(&mut self.net, NetModule::new(Arc::clone(&self.view))),
                env: EnvHostStd,
                random: RandomHost,
                tag: mem::take(&mut self.tags),
                body: ImapMessageBodies {
                    sink: BodySlot {
                        host: body,
                        failed: None,
                    },
                },
                lifetime: PhantomData,
            },
            buffers: mem::replace(&mut self.buffers, ReadBuffers::new(0, 0)),
        };

        let output = f(&mut app, &mut self.session);

        let App { modules, buffers } = app;
        self.net = modules.net;
        self.tags = modules.tag;
        self.buffers = buffers;

        (output, modules.body.sink.failed)
    }
}

/// The read buffers of a connection.
fn buffers() -> ReadBuffers {
    ReadBuffers::new(READ_BUFFER_SIZE, READ_BUFFER_LIMIT)
}

/// The output of a streamed command, the storage's failure in place of the
/// command's, which only saw its request fail.
fn kept<T>(output: Result<T, ImapClientError>, failed: Option<io::Error>) -> Result<T> {
    match failed {
        Some(err) => Err(err.into()),
        None => Ok(output?),
    }
}

#[cfg(test)]
mod tests {
    use std::{
        io::{self, BufRead, BufReader, Read, Write},
        net::{TcpListener, TcpStream},
        num::NonZeroU32,
        sync::mpsc,
        thread,
        time::Duration,
    };

    use io_free::net::NetError;
    use io_free_hosts::net::{proxy::NetProxy, view::NetProfileView};
    use io_imap::{
        client::{ImapRun, error::ImapClientError},
        rfc3501::append::ImapMessageAppendOptions,
        session::{ImapSessionOpenError, ImapSessionOpenOptions},
        types::mailbox::Mailbox,
    };
    use io_sasl::{mechanism::Sasl, rfc5801::SaslGs2ChannelBinding, rfc5802::SaslScramCreds};
    use secrecy::SecretString;
    use url::Url;

    use crate::{
        app::net::timed,
        imap::host::{ImapHost, READ_BUFFER_SIZE},
    };

    /// The deadline the tests give the host.
    const DEADLINE: Duration = Duration::from_millis(200);

    /// Connects to `server` with `sasl`, every connect, handshake, read and
    /// write waiting [`DEADLINE`] at most.
    fn open(server: &str, sasl: Option<Sasl>) -> Result<ImapHost, ImapClientError> {
        let server = Url::parse(server).unwrap();
        let profile = NetProfileView {
            proxy: NetProxy::None,
            ..Default::default()
        };
        let view = timed(profile, DEADLINE, DEADLINE);
        let opts = ImapSessionOpenOptions::default();

        ImapHost::connect(&server, view, sasl, opts).map(|(host, _)| host)
    }

    /// Connects to `server` without authenticating.
    fn connect(server: &str) -> Result<ImapHost, ImapClientError> {
        open(server, None)
    }

    /// A loopback server greeting with `PREAUTH`, then running `serve` on
    /// the stream and the first command line it reads.
    fn preauth(serve: impl FnOnce(TcpStream, String) + Send + 'static) -> u16 {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();

        thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            stream
                .write_all(b"* PREAUTH [CAPABILITY IMAP4rev1] ready\r\n")
                .unwrap();
            let mut line = String::new();
            BufReader::new(stream.try_clone().unwrap())
                .read_line(&mut line)
                .unwrap();
            serve(stream, line);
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

    /// Sends `NOOP` on the host's session.
    fn noop(host: &mut ImapHost) -> Result<(), ImapClientError> {
        host.command(|app, session| app.imap_noop(session).map(|_| ()))
    }

    /// Whether `err` is the refusal of a command after a lost connection.
    fn refused(err: &anyhow::Error) -> bool {
        matches!(
            err.downcast_ref::<ImapClientError>(),
            Some(ImapClientError::ConnectionLost)
        )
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

        let res = within(move || connect(&format!("imaps://127.0.0.1:{port}")).map(|_| ()));
        let err = res.expect("connect still blocked 10 s after a 200 ms deadline");

        assert!(
            matches!(
                err,
                Err(ImapClientError::SessionOpen(ImapSessionOpenError::Net(
                    NetError::TimedOut
                )))
            ),
            "{err:?}"
        );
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

        let res = within(move || connect(&format!("imap://127.0.0.1:{port}")).map(|_| ()));
        let err = res.expect("greeting still read 10 s after a 200 ms deadline");
        let err = err.unwrap_err();

        assert!(err.is_connection_lost(), "{err:?}");
    }

    /// A server that stops reading fails a large streamed APPEND at the
    /// deadline.
    #[test]
    fn a_peer_not_reading_fails_a_streamed_append_at_the_deadline() {
        let port = preauth(|mut stream, _| {
            stream.write_all(b"+ go\r\n").unwrap();
            thread::sleep(Duration::from_secs(30));
        });

        let mut host = connect(&format!("imap://127.0.0.1:{port}")).unwrap();
        let res = within(move || {
            let mailbox = Mailbox::try_from("INBOX").unwrap();
            let len = 64 << 20;
            let source = io::repeat(b'x').take(len as u64);
            let opts = ImapMessageAppendOptions::default();
            host.append_stream(mailbox, source, len, opts).map(|_| ())
        });
        let err = res.expect("APPEND still writing 10 s after a 200 ms deadline");
        let err = err.unwrap_err();
        let err = err.downcast_ref::<ImapClientError>().unwrap();

        assert!(err.is_connection_lost(), "{err:?}");
    }

    /// A command failing mid-response loses the connection: the next one,
    /// streamed or not, is refused unwritten.
    #[test]
    fn a_command_after_a_lost_connection_is_refused_unwritten() {
        let (late, send_late) = mpsc::channel::<()>();
        let (done, rest) = mpsc::channel();

        let port = preauth(move |mut stream, line| {
            let tag = line.split(' ').next().unwrap().to_owned();
            let _ = send_late.recv();
            let reply = format!("* LIST () \"/\" Ghost\r\n{tag} OK done\r\n");
            stream.write_all(reply.as_bytes()).unwrap();

            let mut bytes = Vec::new();
            let _ = stream.read_to_end(&mut bytes);
            let _ = done.send(bytes);
        });

        let mut host = connect(&format!("imap://127.0.0.1:{port}")).unwrap();
        let res = within(move || (noop(&mut host), host));
        let (noop_lost, mut host) = res.expect("NOOP still read 10 s after a 200 ms deadline");
        let err = noop_lost.unwrap_err();
        assert!(err.is_connection_lost(), "{err:?}");

        late.send(()).unwrap();
        thread::sleep(Duration::from_millis(100));

        let again = noop(&mut host);
        assert!(
            matches!(again, Err(ImapClientError::ConnectionLost)),
            "{again:?}"
        );

        let uid = NonZeroU32::new(1).unwrap();
        let streamed = host.fetch_body_stream(uid, true, io::sink()).unwrap_err();
        assert!(refused(&streamed), "{streamed:?}");

        drop(host);
        let rest = rest.recv_timeout(Duration::from_secs(10)).unwrap();
        assert!(rest.is_empty(), "{}", String::from_utf8_lossy(&rest));
    }

    /// A streamed FETCH cut short loses the connection: the next command
    /// is refused unwritten.
    #[test]
    fn a_command_after_a_cut_body_is_refused_unwritten() {
        let port = preauth(|mut stream, _| {
            stream
                .write_all(b"* 1 FETCH (UID 1 BODY[] {100}\r\nshort")
                .unwrap();
            thread::sleep(Duration::from_secs(5));
        });

        let mut host = connect(&format!("imap://127.0.0.1:{port}")).unwrap();
        let uid = NonZeroU32::new(1).unwrap();
        let res = within(move || (host.fetch_body_stream(uid, true, io::sink()), host));
        let (fetch, mut host) = res.expect("FETCH still read 10 s after a 200 ms deadline");
        let err = fetch.unwrap_err();
        let err = err.downcast_ref::<ImapClientError>().unwrap();
        assert!(err.is_connection_lost(), "{err:?}");

        let again = noop(&mut host);
        assert!(
            matches!(again, Err(ImapClientError::ConnectionLost)),
            "{again:?}"
        );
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

    /// The first line a client authenticating with SCRAM-SHA-256 sends to
    /// a server offering it, `None` when it sends none.
    fn scram_line() -> Option<String> {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let (tx, rx) = mpsc::channel();

        thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            let greeting = "* OK [CAPABILITY IMAP4rev1 SASL-IR AUTH=SCRAM-SHA-256] ready\r\n";
            stream.write_all(greeting.as_bytes()).unwrap();
            let mut line = String::new();
            let read = BufReader::new(&mut stream)
                .read_line(&mut line)
                .unwrap_or(0);
            let _ = tx.send((read > 0).then_some(line));
        });

        let opened = open(&format!("imap://127.0.0.1:{port}"), Some(scram()));
        drop(opened);
        rx.recv_timeout(Duration::from_secs(10)).unwrap()
    }

    /// Each connection authenticating with SCRAM-SHA-256 sends a client
    /// nonce of its own, though the account carries none.
    #[test]
    fn each_connection_authenticates_with_a_nonce_of_its_own() {
        let first = scram_line().expect("no AUTHENTICATE sent");
        let second = scram_line().expect("no AUTHENTICATE sent");

        assert!(first.contains("AUTHENTICATE SCRAM-SHA-256 "), "{first}");
        assert_ne!(first.split(' ').nth(3), second.split(' ').nth(3));
    }

    /// A host moves to the worker thread its connection runs on.
    #[test]
    fn a_host_is_send() {
        fn send<T: Send>() {}

        send::<ImapHost>();
    }

    /// A sink recording the largest write it took.
    struct Pieces {
        body: Vec<u8>,
        largest: usize,
    }

    impl Write for Pieces {
        fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
            self.largest = self.largest.max(buf.len());
            self.body.extend_from_slice(buf);
            Ok(buf.len())
        }

        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }

    /// A body larger than the read buffer reaches the sink whole, in
    /// pieces no larger than that buffer.
    #[test]
    fn a_body_crosses_the_host_in_pieces() {
        let body: Vec<u8> = (0..32 * READ_BUFFER_SIZE)
            .map(|i| (i % 251) as u8)
            .collect();
        let sent = body.clone();

        let port = preauth(move |mut stream, line| {
            let tag = line.split(' ').next().unwrap().to_owned();
            let mut reply = format!("* 1 FETCH (UID 1 BODY[] {{{}}}\r\n", sent.len()).into_bytes();
            reply.extend_from_slice(&sent);
            reply.extend_from_slice(format!(")\r\n{tag} OK done\r\n").as_bytes());
            stream.write_all(&reply).unwrap();
            thread::sleep(Duration::from_secs(5));
        });

        let mut host = connect(&format!("imap://127.0.0.1:{port}")).unwrap();
        thread::sleep(Duration::from_millis(100));

        let mut sink = Pieces {
            body: Vec::new(),
            largest: 0,
        };
        let uid = NonZeroU32::new(1).unwrap();
        host.fetch_body_stream(uid, true, &mut sink).unwrap();

        assert!(sink.body == body, "the body arrived altered");
        assert!(sink.largest <= READ_BUFFER_SIZE, "{}", sink.largest);
    }
}
