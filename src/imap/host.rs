//! # IMAP host
//!
//! The io-free host neverest runs io-imap's coroutines on: pimalaya-stream's
//! [`NetHost`] for the network, the handle of the connection's stream, the
//! buffer its responses are read in and the generator of its command tags.
//!
//! It implements io-imap's [`ImapClient`], and moves message bodies between
//! the stream and the sync's own sinks and sources, 128 KiB at a time, so no
//! body is held whole. A connection has its own host, owned by its
//! [`crate::imap::client::ImapClient`].
//!
//! Once a command lost the connection, the rest of its response would answer
//! the next one, so the host refuses every later command, a streamed one
//! included, until the connector opens a new connection.

use std::{
    io::{self, Read, Write},
    num::NonZeroU32,
    pin::{Pin, pin},
    time::Duration,
};

use io_free::{
    buffer::ReadBuffer,
    io::Io,
    net::{Handle, NetError},
    pump::{Pump, PumpState},
    vocab,
};
use io_imap::{
    client::{ImapClient, ImapClientError},
    coroutine::{Imap, ImapOutput, ImapTagNext, ImapYield},
    rfc3501::{
        append::{ImapMessageAppendOptions, ImapMessageAppendOutput},
        append_stream::{ImapMessageBodyWrite, imap_message_append_stream},
        fetch_stream::{
            ImapMessageBodyChunk, ImapMessageBodyStream, ImapMessageFetchStreamOptions,
            imap_message_fetch_stream,
        },
        fetch_stream_batch::{
            ImapMessageBodyEnd, ImapMessageBodyStart, ImapMessageFetchStreamBatchOptions,
            imap_message_fetch_stream_batch,
        },
    },
    send::IMAP_MAX_MESSAGE_LEN,
    session::{ImapSessionOpenOptions, ImapSessionTransport, imap_session_open},
    types::{core::TagGenerator, mailbox::Mailbox, response::Capability, sequence::SequenceSet},
};
use io_sasl::mechanism::Sasl;
use pimalaya_stream::{net::NetHost, proxy::Proxy, tls::Tls};
use url::Url;

use crate::{
    net::{NET_TIMEOUT, net_host},
    sasl::with_client_nonce,
};

/// The size the read buffer starts at, in octets.
const READ_BUFFER_SIZE: usize = 16 * 1024;

/// The size the read buffer may grow to, in octets: a response may reach
/// io-imap's bound with bytes of the next one behind it.
const READ_BUFFER_LIMIT: usize = 2 * IMAP_MAX_MESSAGE_LEN;

/// The size of the buffer a message body crosses, in octets.
const BODY_COPY_SIZE: usize = 128 * 1024;

vocab! {
    ImapBodies, ImapBodiesYield, ImapBodiesOutput {
        Net(group io_free::net_group),
        Tag(ImapTagNext),
        Chunk(ImapMessageBodyChunk),
        Stream(ImapMessageBodyStream),
        Start(ImapMessageBodyStart),
        End(ImapMessageBodyEnd),
        Write(ImapMessageBodyWrite),
    }
}

/// One IMAP connection over neverest's own host.
pub struct ImapHost {
    net: NetHost,
    buffer: ReadBuffer,
    tags: TagGenerator,
    handle: Handle,
    /// Whether a command lost the connection, refusing every later one.
    lost: bool,
}

impl ImapHost {
    /// Connects to `server` and opens the session, returning the host
    /// beside the capabilities the session ended on.
    ///
    /// The session offers the ALPN protocols of `tls`. The connect, the TLS
    /// handshake, each read asking no deadline and each write wait
    /// [`NET_TIMEOUT`] at most.
    pub fn connect(
        server: &Url,
        tls: Tls,
        proxy: Proxy,
        sasl: Option<Sasl>,
        session: ImapSessionOpenOptions,
    ) -> Result<(Self, Vec<Capability<'static>>), ImapClientError> {
        Self::connect_with(server, tls, proxy, sasl, session, Some(NET_TIMEOUT))
    }

    /// Connects as [`ImapHost::connect`] does, every connect, handshake,
    /// read and write waiting `timeout` at most.
    pub(crate) fn connect_with(
        server: &Url,
        tls: Tls,
        proxy: Proxy,
        sasl: Option<Sasl>,
        mut session: ImapSessionOpenOptions,
        timeout: Option<Duration>,
    ) -> Result<(Self, Vec<Capability<'static>>), ImapClientError> {
        session.alpn = tls.rustls.alpn.clone();

        let transport = ImapSessionTransport::from_url(server)?;

        let mut host = Self {
            net: net_host(tls, proxy, timeout),
            buffer: ReadBuffer::new(READ_BUFFER_SIZE, READ_BUFFER_LIMIT),
            tags: TagGenerator::new(),
            handle: Handle(0),
            lost: false,
        };

        let sasl = sasl.map(with_client_nonce);
        let open = imap_session_open(Io::<Imap>::new(), &transport, sasl, session);
        let (handle, data) = host.run(open)?;
        host.handle = handle;

        Ok((host, data.capability))
    }

    /// `FETCH <id> (BODY.PEEK[])` moving the body into `sink`.
    ///
    /// Peek leaves `\Seen` untouched; a missing id completes with an empty
    /// sink.
    pub fn fetch_body_stream(
        &mut self,
        id: NonZeroU32,
        uid: bool,
        sink: impl Write,
    ) -> Result<(), ImapClientError> {
        let opts = ImapMessageFetchStreamOptions {
            uid,
            ..Default::default()
        };
        let fetch = imap_message_fetch_stream(Io::<ImapBodies>::new(), self.handle, id, opts);
        self.pump_bodies(pin!(fetch), &mut BodySink(sink))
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
    ) -> Result<(), ImapClientError> {
        let opts = ImapMessageFetchStreamBatchOptions {
            uid,
            ..Default::default()
        };
        let fetch = imap_message_fetch_stream_batch(
            Io::<ImapBodies>::new(),
            self.handle,
            sequence_set,
            opts,
        );
        let mut sinks = BodySinks {
            open,
            done,
            current: None,
        };
        self.pump_bodies(pin!(fetch), &mut sinks)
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
    ) -> Result<ImapMessageAppendOutput, ImapClientError> {
        let Ok(literal_len) = u32::try_from(len) else {
            return Err(ImapClientError::MessageTooLong(len));
        };

        let append = imap_message_append_stream(
            Io::<ImapBodies>::new(),
            self.handle,
            mailbox,
            literal_len,
            opts,
        );
        self.pump_bodies(pin!(append), &mut BodySource(source))
    }

    /// Runs a coroutine moving message bodies to completion, the bodies
    /// crossing `body` between the stream and the sync's storage.
    ///
    /// The first failure of the storage is returned in place of the
    /// coroutine's, which only saw its request fail.
    fn pump_bodies<T, E>(
        &mut self,
        coroutine: Pin<&mut dyn Future<Output = Result<T, E>>>,
        body: &mut dyn BodyHost,
    ) -> Result<T, ImapClientError>
    where
        ImapClientError: From<E>,
    {
        if self.lost {
            return Err(ImapClientError::ConnectionLost);
        }

        let Self {
            net, buffer, tags, ..
        } = self;
        let mut pump = Pump::<ImapBodies, _, _>::new(coroutine, buffer);
        let mut copy = vec![0u8; BODY_COPY_SIZE];
        let mut failed: Option<io::Error> = None;

        let output = loop {
            let (request, answer) = match pump.resume() {
                PumpState::Yielded { request, answer } => (request, answer),
                PumpState::Complete(output) => break output,
            };

            let mut kept = |done: Result<(), BodyError>| match done {
                Ok(()) => Ok(()),
                Err(BodyError::Net(err)) => Err(err),
                Err(BodyError::Io(err)) => {
                    let net = NetError::failed(io::Error::new(err.kind(), "body storage failed"));
                    failed.get_or_insert(err);
                    Err(net)
                }
            };

            match request {
                ImapBodiesYield::Net(ask) => net.answer(ask, answer),
                ImapBodiesYield::Tag(()) => answer.reply(ImapBodiesOutput::Tag(tags.generate())),
                ImapBodiesYield::Chunk(bytes) => {
                    let done = kept(body.write(&bytes).map_err(BodyError::Io));
                    answer.reply(ImapBodiesOutput::Chunk(done));
                }
                ImapBodiesYield::Start(uid) => {
                    let done = kept(body.start(uid).map_err(BodyError::Io));
                    answer.reply(ImapBodiesOutput::Start(done));
                }
                ImapBodiesYield::End(()) => {
                    let done = kept(body.end().map_err(BodyError::Io));
                    answer.reply(ImapBodiesOutput::End(done));
                }
                ImapBodiesYield::Stream((handle, len)) => {
                    let done = kept(body_from_stream(net, handle, len, &mut copy, body));
                    answer.reply(ImapBodiesOutput::Stream(done));
                }
                ImapBodiesYield::Write((handle, len)) => {
                    let done = kept(body_to_stream(net, handle, len, &mut copy, body));
                    answer.reply(ImapBodiesOutput::Write(done));
                }
            }
        };

        let output = match failed {
            Some(err) => Err(<ImapClientError as From<io::Error>>::from(err)),
            None => output.map_err(ImapClientError::from),
        };

        self.lost = output
            .as_ref()
            .is_err_and(ImapClientError::is_connection_lost);
        output
    }
}

impl ImapClient for ImapHost {
    fn run<F, T, E>(&mut self, coroutine: F) -> Result<T, ImapClientError>
    where
        F: Future<Output = Result<T, E>>,
        ImapClientError: From<E>,
    {
        if self.lost {
            return Err(ImapClientError::ConnectionLost);
        }

        let coroutine = pin!(coroutine);
        let mut pump = Pump::<Imap, _, _>::new(coroutine, &mut self.buffer);

        let output = loop {
            match pump.resume() {
                PumpState::Yielded { request, answer } => match request {
                    ImapYield::Tag(()) => answer.reply(ImapOutput::Tag(self.tags.generate())),
                    ImapYield::Net(ask) => self.net.answer(ask, answer),
                },
                PumpState::Complete(output) => break output,
            }
        };

        let output = output.map_err(ImapClientError::from);
        self.lost = output
            .as_ref()
            .is_err_and(ImapClientError::is_connection_lost);
        output
    }

    fn handle(&self) -> Handle {
        self.handle
    }
}

/// Why moving a message body failed: the stream, or the sync's storage.
enum BodyError {
    Net(NetError),
    Io(io::Error),
}

/// The storage a streamed command moves message bodies to or from, one
/// method per body request; what it has no use for fails as unsupported.
trait BodyHost {
    /// A message body begins, for the message `uid`.
    fn start(&mut self, uid: u32) -> io::Result<()> {
        let _ = uid;
        Err(io::ErrorKind::Unsupported.into())
    }

    /// Octets of the current message body.
    fn write(&mut self, bytes: &[u8]) -> io::Result<()> {
        let _ = bytes;
        Err(io::ErrorKind::Unsupported.into())
    }

    /// The current message body ended.
    fn end(&mut self) -> io::Result<()> {
        Err(io::ErrorKind::Unsupported.into())
    }

    /// Reads the next octets of the message to append into `buf`.
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        let _ = buf;
        Err(io::ErrorKind::Unsupported.into())
    }
}

/// One body, into one sink.
struct BodySink<W>(W);

impl<W: Write> BodyHost for BodySink<W> {
    fn write(&mut self, bytes: &[u8]) -> io::Result<()> {
        self.0.write_all(bytes)
    }
}

/// Several bodies, each into the sink `open` gives and `done` commits.
struct BodySinks<S, O, D> {
    open: O,
    done: D,
    current: Option<(u32, S)>,
}

impl<S, O, D> BodyHost for BodySinks<S, O, D>
where
    S: Write,
    O: FnMut(u32) -> io::Result<S>,
    D: FnMut(u32, S) -> io::Result<()>,
{
    fn start(&mut self, uid: u32) -> io::Result<()> {
        self.current = Some((uid, (self.open)(uid)?));
        Ok(())
    }

    fn write(&mut self, bytes: &[u8]) -> io::Result<()> {
        match &mut self.current {
            Some((_, sink)) => sink.write_all(bytes),
            None => Err(io::Error::other("message body outside a message")),
        }
    }

    fn end(&mut self) -> io::Result<()> {
        match self.current.take() {
            Some((uid, sink)) => (self.done)(uid, sink),
            None => Err(io::Error::other("message end outside a message")),
        }
    }
}

/// One message to append, read from a source.
struct BodySource<R>(R);

impl<R: Read> BodyHost for BodySource<R> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        self.0.read(buf)
    }
}

/// Moves exactly `len` octets of `handle` into the current body through
/// `copy`; the stream ending first is [`NetError::Eof`].
fn body_from_stream(
    net: &mut NetHost,
    handle: Handle,
    len: u32,
    copy: &mut [u8],
    body: &mut dyn BodyHost,
) -> Result<(), BodyError> {
    let mut left = len as usize;

    while left > 0 {
        let want = left.min(copy.len());
        let n = net
            .read(handle, &mut copy[..want], None)
            .map_err(BodyError::Net)?;

        if n == 0 {
            return Err(BodyError::Net(NetError::Eof));
        }

        body.write(&copy[..n]).map_err(BodyError::Io)?;
        left -= n;
    }

    Ok(())
}

/// Moves exactly `len` octets of the message to append to `handle` through
/// `copy`; the source ending first is [`NetError::Eof`].
fn body_to_stream(
    net: &mut NetHost,
    handle: Handle,
    len: u32,
    copy: &mut [u8],
    body: &mut dyn BodyHost,
) -> Result<(), BodyError> {
    let mut left = len as usize;

    while left > 0 {
        let want = left.min(copy.len());

        let n = match body.read(&mut copy[..want]) {
            Ok(n) => n,
            Err(err) if err.kind() == io::ErrorKind::Interrupted => continue,
            Err(err) => return Err(BodyError::Io(err)),
        };

        if n == 0 {
            return Err(BodyError::Net(NetError::Eof));
        }

        net.write(handle, &copy[..n]).map_err(BodyError::Net)?;
        left -= n;
    }

    Ok(())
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
    use io_imap::{
        client::{ImapClient, ImapClientError},
        rfc3501::append::ImapMessageAppendOptions,
        session::{ImapSessionOpenError, ImapSessionOpenOptions},
        types::mailbox::Mailbox,
    };
    use io_sasl::{mechanism::Sasl, rfc5801::SaslGs2ChannelBinding, rfc5802::SaslScramCreds};
    use pimalaya_stream::{proxy::Proxy, tls::Tls};
    use secrecy::SecretString;
    use url::Url;

    use crate::imap::host::{BODY_COPY_SIZE, ImapHost};

    /// The deadline the tests give the host.
    const DEADLINE: Duration = Duration::from_millis(200);

    /// Connects to `server` without authenticating, every connect,
    /// handshake, read and write waiting [`DEADLINE`] at most.
    fn connect(server: &str) -> Result<ImapHost, ImapClientError> {
        let server = Url::parse(server).unwrap();
        let session = ImapSessionOpenOptions::default();
        let opened = ImapHost::connect_with(
            &server,
            Tls::default(),
            Proxy::None,
            None,
            session,
            Some(DEADLINE),
        );

        opened.map(|(host, _)| host)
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
        let res = within(move || (host.noop().map(|_| ()), host));
        let (noop, mut host) = res.expect("NOOP still read 10 s after a 200 ms deadline");
        let err = noop.unwrap_err();
        assert!(err.is_connection_lost(), "{err:?}");

        late.send(()).unwrap();
        thread::sleep(Duration::from_millis(100));

        let again = host.noop().map(|_| ());
        assert!(
            matches!(again, Err(ImapClientError::ConnectionLost)),
            "{again:?}"
        );

        let uid = NonZeroU32::new(1).unwrap();
        let streamed = host.fetch_body_stream(uid, true, io::sink());
        assert!(
            matches!(streamed, Err(ImapClientError::ConnectionLost)),
            "{streamed:?}"
        );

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
        assert!(err.is_connection_lost(), "{err:?}");

        let again = host.noop().map(|_| ());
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

        let server = Url::parse(&format!("imap://127.0.0.1:{port}")).unwrap();
        let session = ImapSessionOpenOptions::default();
        let opened = ImapHost::connect_with(
            &server,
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

    /// A body larger than the copy buffer reaches the sink whole, in
    /// pieces no larger than that buffer.
    #[test]
    fn a_body_crosses_the_host_in_pieces() {
        let body: Vec<u8> = (0..4 * BODY_COPY_SIZE).map(|i| (i % 251) as u8).collect();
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
        assert!(sink.largest <= BODY_COPY_SIZE, "{}", sink.largest);
    }
}
