//! # HTTP host
//!
//! The io-free host the HTTP connectors (CardDAV, CalDAV, Gmail, Google
//! Calendar, Google People, Microsoft Graph) run their library's coroutines
//! on: io-http's [`HttpLayer`] answering their [`Http`] requests over
//! pimalaya-stream's [`NetHost`], with the read buffers.
//!
//! The layer keeps one connection per origin, opened again once the server
//! closed it; a read lost with a reused connection goes again once on a new
//! one, a write never. A redirect comes back unfollowed, and one a coroutine
//! asks to decide gets what it proposed.
//!
//! Each connector hands the host the context its library's client trait
//! reads (the credential, the discovered URLs, the mailbox owner) and
//! implements that trait over [`HttpHost::pump`]. A connection has its own
//! host, owned by its client.

use std::{
    future::Future,
    io,
    pin::{Pin, pin},
    time::Duration,
};

use io_free::{
    buffer::{HostBuffers, ReadBufferFull, ReadBufferNone, ReadBuffers},
    io::Io,
    net::{Handle, Net, NetEndpoint, NetError, NetProfile, NetYield, ReadView},
    pump::{Pump, PumpState},
};
use io_http::{
    coroutine::{Http, HttpSendError},
    layer::HttpLayer,
    rfc9112::read_headers::HTTP_DEFAULT_MAX_HEADERS_LEN,
};
use pimalaya_stream::{net::NetHost, proxy::Proxy, tls::Tls};
use url::{Host as UrlHost, Url};

use crate::net::{NET_TIMEOUT, net_host};
#[cfg(test)]
use crate::scripted::Server;

/// The size the read buffers start at, in octets.
const READ_BUFFER_SIZE: usize = 16 * 1024;

/// The size a read buffer may grow to, in octets: past the largest head.
///
/// A head too long fails in its coroutine before the buffer is full; a body
/// moves out as it is read and never needs it.
const READ_BUFFER_LIMIT: usize = 16 * HTTP_DEFAULT_MAX_HEADERS_LEN;

/// How long a read of the REST connectors (Gmail, Google Calendar, Google
/// People, Microsoft Graph) waits for the server before the exchange fails.
#[cfg_attr(
    not(any(
        feature = "gmail",
        feature = "gcal",
        feature = "gpeople",
        feature = "msgraph"
    )),
    allow(dead_code)
)]
pub const READ_TIMEOUT: Duration = Duration::from_secs(30);

/// The network vocabulary token the layer runs with.
const NET: Io<Net> = Io::new();

/// The HTTP connections of one connector, beside the `context` its
/// library's client trait reads.
pub struct HttpHost<C> {
    net: HttpNet,
    buffers: ReadBuffers,
    layer: HttpLayer,
    /// What the last exchange did on the network.
    exchange: Exchange,
    /// What the connector's client trait reads.
    pub context: C,
}

/// What answers the network requests of the layer.
enum HttpNet {
    /// pimalaya-stream's host, over real sockets.
    Host(NetHost),
    /// A scripted server, for the tests.
    #[cfg(test)]
    Script(Server),
    /// Streams a test serves, one a connection, for the tests.
    #[cfg(test)]
    #[cfg_attr(not(feature = "msgraph"), allow(dead_code))]
    Streams(Streams),
}

impl<C> HttpHost<C> {
    /// A host opening its connections with `tls` and `proxy` as the
    /// requests need them, offering the ALPN protocols of `tls`.
    ///
    /// A read asking no deadline waits `read_timeout` at most, the connect,
    /// the TLS handshake and each write [`NET_TIMEOUT`]. Nothing is sent
    /// yet.
    pub fn new(tls: Tls, proxy: Proxy, read_timeout: Duration, context: C) -> Self {
        Self::with_timeouts(tls, proxy, read_timeout, NET_TIMEOUT, context)
    }

    /// A host as [`HttpHost::new`] builds it, the connect, the TLS handshake
    /// and each write waiting `timeout` at most.
    fn with_timeouts(
        tls: Tls,
        proxy: Proxy,
        read_timeout: Duration,
        timeout: Duration,
        context: C,
    ) -> Self {
        let mut layer = HttpLayer::default();
        layer.alpn = tls.rustls.alpn.clone();

        let mut net = net_host(tls, proxy, Some(timeout));
        net.set_read_timeout(Some(read_timeout));

        Self {
            net: HttpNet::Host(net),
            buffers: ReadBuffers::new(READ_BUFFER_SIZE, READ_BUFFER_LIMIT),
            layer,
            exchange: Exchange::default(),
            context,
        }
    }

    /// A host whose network is the scripted `server`.
    #[cfg(test)]
    pub(crate) fn scripted(server: Server, context: C) -> Self {
        Self {
            net: HttpNet::Script(server),
            buffers: ReadBuffers::new(READ_BUFFER_SIZE, READ_BUFFER_LIMIT),
            layer: HttpLayer::default(),
            exchange: Exchange::default(),
            context,
        }
    }

    /// A host whose connections are the streams `open` gives, each read
    /// served from what was written to it.
    #[cfg(test)]
    #[cfg_attr(not(feature = "msgraph"), allow(dead_code))]
    pub(crate) fn streamed(
        open: impl FnMut() -> anyhow::Result<Box<dyn Duplex>> + Send + 'static,
        context: C,
    ) -> Self {
        let streams = Streams {
            open: Box::new(open),
            opened: Vec::new(),
        };

        Self {
            net: HttpNet::Streams(streams),
            buffers: ReadBuffers::new(READ_BUFFER_SIZE, READ_BUFFER_LIMIT),
            layer: HttpLayer::default(),
            exchange: Exchange::default(),
            context,
        }
    }

    /// Runs a coroutine over [`Http`] to completion, each request answered
    /// by the layer over the network.
    ///
    /// The coroutine comes behind a trait object, so this loop compiles once
    /// per output type, not once per method.
    pub fn pump<O>(&mut self, coroutine: Pin<&mut dyn Future<Output = O>>) -> O {
        let Self {
            net,
            buffers,
            layer,
            exchange,
            ..
        } = self;

        *exchange = Exchange::default();
        let mut pump = Pump::<Http, _, _>::new(coroutine, ReadBufferNone::default());

        loop {
            match pump.resume() {
                PumpState::Yielded { request, answer } => {
                    let reply = pin!(layer.answer(NET, request));
                    answer.reply(net.pump(buffers, reply, exchange));
                }
                PumpState::Complete(output) => break output,
            }
        }
    }

    /// What the last exchange of [`HttpHost::pump`] did on the network.
    #[cfg_attr(not(any(feature = "gmail", feature = "msgraph")), allow(dead_code))]
    pub fn exchange(&self) -> Exchange {
        self.exchange
    }

    /// Closes every connection of the layer, so the next request goes over
    /// a new one.
    #[cfg_attr(not(any(feature = "gmail", feature = "msgraph")), allow(dead_code))]
    pub fn fresh(&mut self) -> Result<(), HttpSendError> {
        let Self {
            net,
            buffers,
            layer,
            ..
        } = self;

        let close = pin!(layer.close(NET));
        net.pump(buffers, close, &mut Exchange::default())
    }

    /// Opens a connection to the origin of `url`, TLS included, then closes
    /// it: a server out of reach fails before the first request.
    pub fn reach(&mut self, url: &Url) -> Result<(), NetError> {
        let host = match url.host() {
            Some(UrlHost::Domain(domain)) => domain.to_owned(),
            Some(UrlHost::Ipv4(addr)) => addr.to_string(),
            Some(UrlHost::Ipv6(addr)) => addr.to_string(),
            None => return Err(NetError::failed(io::Error::other("URL without a host"))),
        };
        let port = url.port_or_known_default().unwrap_or(443);
        let endpoint = match url.scheme() {
            "http" => NetEndpoint::Tcp { host, port },
            "https" => NetEndpoint::Tls {
                host,
                port,
                alpn: self.layer.alpn.clone(),
            },
            scheme => {
                let err = io::Error::other(format!("URL scheme {scheme} is no HTTP"));
                return Err(NetError::failed(err));
            }
        };

        self.net.reach(endpoint)
    }
}

impl HttpNet {
    /// Opens a stream to `endpoint` and closes it, the scripted network
    /// reaching the hosts it routes.
    fn reach(&mut self, endpoint: NetEndpoint) -> Result<(), NetError> {
        match self {
            Self::Host(host) => {
                let handle = host.connect(endpoint, NetProfile::default())?;
                host.close(handle)
            }
            #[cfg(test)]
            Self::Script(server) => server.reaches(&endpoint),
            #[cfg(test)]
            Self::Streams(_) => Ok(()),
        }
    }

    /// Runs a coroutine over the network requests to completion, writing
    /// what it did into `exchange` once it asked anything.
    fn pump<O>(
        &mut self,
        buffers: &mut ReadBuffers,
        coroutine: Pin<&mut dyn Future<Output = O>>,
        exchange: &mut Exchange,
    ) -> O {
        let recorded = Recorded {
            buffers,
            filled: None,
        };
        let mut pump = Pump::<Net, _, _>::new(coroutine, recorded);
        let mut record = Exchange::default();
        let mut asked = false;
        let mut wrote = false;

        let output = loop {
            let (request, answer) = match pump.resume() {
                PumpState::Yielded { request, answer } => (request, answer),
                PumpState::Complete(output) => break output,
            };

            asked = true;
            let reads = match &request {
                NetYield::Connect(_) => {
                    record.connected = true;
                    false
                }
                NetYield::Write(_) => {
                    wrote = true;
                    false
                }
                NetYield::Read((_, timeout)) => *timeout != Some(Duration::ZERO),
                _ => false,
            };
            if reads && wrote {
                record.written = true;
            }

            match self {
                Self::Host(host) => host.answer(request, answer),
                #[cfg(test)]
                Self::Script(server) => server.serve(request, answer),
                #[cfg(test)]
                Self::Streams(streams) => streams.answer(request, answer),
            }

            match pump.buffers().filled.take() {
                Some(0) if reads => record.ended = true,
                Some(_) if reads => record.heard = true,
                _ => {}
            }
        };

        if asked {
            *exchange = record;
        }
        output
    }
}

/// What one exchange did on the network, as the host answered it.
///
/// It says what the layer's error cannot: whether a request may have
/// reached the server.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct Exchange {
    /// Whether the exchange opened a connection rather than reuse one.
    pub connected: bool,
    /// Whether the request went whole: written, then its answer asked for.
    /// From then on the server may have acted on it, whatever comes back.
    pub written: bool,
    /// Whether any octet of an answer came.
    pub heard: bool,
    /// Whether a read met the end of the stream.
    pub ended: bool,
}

/// The host's read buffers, recording how many octets the last read
/// filled.
struct Recorded<'a> {
    buffers: &'a mut ReadBuffers,
    filled: Option<usize>,
}

impl HostBuffers for Recorded<'_> {
    fn spare(&mut self, handle: Handle) -> Result<&mut [u8], ReadBufferFull> {
        self.buffers.spare(handle)
    }

    fn filled(&mut self, handle: Handle, n: usize) {
        self.filled = Some(n);
        self.buffers.filled(handle, n);
    }

    fn view(&mut self, handle: Handle) -> ReadView<'_> {
        self.buffers.view(handle)
    }

    fn consume(&mut self, handle: Handle) {
        self.buffers.consume(handle);
    }

    fn remove(&mut self, handle: Handle) {
        self.buffers.remove(handle);
    }
}

/// A stream a test serves a connection over: what is written to it is
/// served, what it serves is read.
#[cfg(test)]
pub(crate) trait Duplex: io::Read + io::Write + Send {}

#[cfg(test)]
impl<T: io::Read + io::Write + Send> Duplex for T {}

/// The streams of a test network, one a connection, opened in turn.
#[cfg(test)]
struct Streams {
    open: Box<dyn FnMut() -> anyhow::Result<Box<dyn Duplex>> + Send>,
    opened: Vec<Option<Box<dyn Duplex>>>,
}

#[cfg(test)]
impl Streams {
    /// Answers one network request over the streams.
    ///
    /// A read asking a zero timeout, the layer's probe of an idle
    /// connection, finds nothing there.
    fn answer<B: HostBuffers>(
        &mut self,
        ask: NetYield,
        mut answer: io_free::pump::Answer<'_, Net, B>,
    ) {
        use io_free::net::{NetOutput, NetRead};

        match ask {
            NetYield::Connect(_) => match (self.open)() {
                Ok(stream) => {
                    self.opened.push(Some(stream));
                    let handle = Handle((self.opened.len() - 1) as u32);
                    answer.reply(NetOutput::Connect(Ok(handle)));
                }
                Err(err) => {
                    let err = NetError::failed(io::Error::other(format!("{err:#}")));
                    answer.reply(NetOutput::Connect(Err(err)));
                }
            },
            NetYield::TlsUpgrade(_) => answer.reply(NetOutput::TlsUpgrade(Ok(()))),
            NetYield::Close(handle) => {
                self.opened[handle.0 as usize] = None;
                answer.buffers().remove(handle);
                answer.reply(NetOutput::Close(Ok(())));
            }
            NetYield::Write((handle, bytes)) => {
                let stream = self.opened[handle.0 as usize].as_mut();
                let written = match stream {
                    Some(stream) => stream.write_all(&bytes).map_err(NetError::failed),
                    None => Err(NetError::Eof),
                };
                answer.reply(NetOutput::Write(written));
            }
            NetYield::Read((handle, timeout)) => {
                if timeout == Some(Duration::ZERO) {
                    return answer.fail::<NetRead>(NetError::TimedOut);
                }
                let Some(stream) = self.opened[handle.0 as usize].as_mut() else {
                    return answer.fail::<NetRead>(NetError::Eof);
                };
                let spare = answer.spare(handle).expect("read buffer full");
                match stream.read(spare) {
                    Ok(n) => answer.filled(handle, n),
                    Err(err) => answer.fail::<NetRead>(NetError::failed(err)),
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use std::{
        error::Error,
        io::{BufRead, BufReader, Read},
        net::TcpListener,
        pin::pin,
        sync::mpsc,
        thread,
        time::Duration,
    };

    use io_free::{io::Io, net::NetError};
    use io_http::{
        coroutine::{Http, HttpSendError, HttpSendParams, http_send},
        rfc9110::{request::HttpRequest, response::HttpResponse, status::HttpStatusCode},
    };
    use pimalaya_stream::{proxy::Proxy, tls::Tls};
    use url::Url;

    use crate::{
        http::HttpHost,
        scripted::{Server, Step, reply},
    };

    /// The deadline the deadline tests give the host.
    const DEADLINE: Duration = Duration::from_millis(200);

    fn ok() -> Step {
        Step::Reply(reply("200 OK", &[]).into_bytes())
    }

    fn request(method: &str) -> HttpRequest {
        let mut request = HttpRequest::get(Url::parse("https://dav.example.org/book/").unwrap());
        request.method = method.to_owned();
        request
    }

    /// Sends a `method` request through `host`.
    fn send(host: &mut HttpHost<()>, method: &str) -> Result<HttpResponse, HttpSendError> {
        let params = HttpSendParams::new(request(method));
        host.pump(pin!(http_send(Io::<Http>::new(), params)))
    }

    /// Whether `err` or one of its sources is a deadline passed.
    fn timed_out(err: &(dyn Error + 'static)) -> bool {
        let mut source = Some(err);
        while let Some(err) = source {
            if matches!(err.downcast_ref(), Some(NetError::TimedOut)) {
                return true;
            }
            source = err.source();
        }
        false
    }

    /// Sends `request` off the test's thread through a host waiting
    /// [`DEADLINE`] at most, `None` when it is still blocked 10 s later.
    fn send_within(request: HttpRequest) -> Option<Result<(), HttpSendError>> {
        let (tx, rx) = mpsc::channel();

        thread::spawn(move || {
            let mut host =
                HttpHost::with_timeouts(Tls::default(), Proxy::None, DEADLINE, DEADLINE, ());
            let params = HttpSendParams::new(request);
            let send = pin!(http_send(Io::<Http>::new(), params));
            let _ = tx.send(host.pump(send).map(|_| ()));
        });

        rx.recv_timeout(Duration::from_secs(10)).ok()
    }

    /// Requests on one origin share its connection while the server keeps
    /// it.
    #[test]
    fn a_connection_serves_requests_in_turn() {
        let server = Server::new(vec![vec![ok(), ok()]]);
        let mut host = HttpHost::scripted(server.clone(), ());

        assert_eq!(send(&mut host, "GET").unwrap().status, HttpStatusCode(200));
        assert_eq!(send(&mut host, "PUT").unwrap().status, HttpStatusCode(200));
        assert_eq!(server.lines(), ["GET /book/", "PUT /book/"]);
        assert_eq!(server.requests().len(), 1);
    }

    /// A connection the server closed, or reset, while it idled is found
    /// before the next request, which goes on a new one, a write included.
    #[test]
    fn a_connection_closed_while_idle_is_opened_again() {
        for gone in [Step::Close, Step::Reset] {
            let server = Server::new(vec![vec![ok(), gone], vec![ok()]]);
            let mut host = HttpHost::scripted(server.clone(), ());

            send(&mut host, "GET").unwrap();
            assert_eq!(send(&mut host, "PUT").unwrap().status, HttpStatusCode(200));
            assert_eq!(server.requests(), [vec!["GET /book/"], vec!["PUT /book/"]]);
        }
    }

    /// A read lost with a reused connection goes again once on a new one,
    /// a write never: it may have landed.
    #[test]
    fn only_a_read_lost_with_a_reused_connection_goes_again() {
        let server = Server::new(vec![vec![ok(), Step::Broken], vec![ok()]]);
        let mut host = HttpHost::scripted(server.clone(), ());
        send(&mut host, "GET").unwrap();
        assert_eq!(
            send(&mut host, "REPORT").unwrap().status,
            HttpStatusCode(200)
        );
        assert_eq!(server.lines(), ["GET /book/", "REPORT /book/"]);

        let server = Server::new(vec![vec![ok(), Step::Broken], vec![ok()]]);
        let mut host = HttpHost::scripted(server.clone(), ());
        send(&mut host, "GET").unwrap();
        assert!(send(&mut host, "PUT").is_err());
        assert_eq!(server.lines(), ["GET /book/"]);
        assert_eq!(server.left(), 1);
    }

    /// A read timing out fails the request with the deadline.
    #[test]
    fn a_read_timing_out_fails_the_request() {
        let server = Server::new(vec![vec![Step::Timeout]]);
        let mut host = HttpHost::scripted(server, ());

        let err = send(&mut host, "GET").unwrap_err();
        assert!(timed_out(&err), "{err:?}");
    }

    /// A 3xx comes back to the coroutine as its response, the host sending
    /// nothing more.
    #[test]
    fn a_redirect_comes_back_unfollowed() {
        let moved = reply("302 Found", &[("Location", "https://other.example/")]);
        let server = Server::new(vec![vec![Step::Reply(moved.into_bytes())]]);
        let mut host = HttpHost::scripted(server.clone(), ());

        assert_eq!(send(&mut host, "GET").unwrap().status, HttpStatusCode(302));
        assert_eq!(server.lines(), ["GET /book/"]);
    }

    /// A server accepting the connection and never answering the
    /// ClientHello fails the request at the deadline.
    #[test]
    fn a_silent_tls_peer_fails_the_connect_at_the_deadline() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();

        thread::spawn(move || {
            let (_stream, _) = listener.accept().unwrap();
            thread::sleep(Duration::from_secs(30));
        });

        let url = Url::parse(&format!("https://127.0.0.1:{port}/")).unwrap();
        let res = send_within(HttpRequest::get(url));
        let err = res.expect("connect still blocked 10 s after a 200 ms deadline");
        let err = err.unwrap_err();

        assert!(timed_out(&err), "{err:?}");
    }

    /// A server reading the request and never answering fails it at the
    /// deadline.
    #[test]
    fn a_silent_peer_fails_the_read_at_the_deadline() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();

        thread::spawn(move || {
            let (stream, _) = listener.accept().unwrap();
            let mut reader = BufReader::new(stream);
            let mut line = String::new();
            reader.read_line(&mut line).unwrap();
            thread::sleep(Duration::from_secs(30));
        });

        let url = Url::parse(&format!("http://127.0.0.1:{port}/")).unwrap();
        let res = send_within(HttpRequest::get(url));
        let err = res.expect("response still read 10 s after a 200 ms deadline");
        let err = err.unwrap_err();

        assert!(timed_out(&err), "{err:?}");
    }

    /// A server that stops reading fails a large request at the deadline.
    #[test]
    fn a_peer_not_reading_fails_a_write_at_the_deadline() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();

        thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            let mut first = [0; 1];
            stream.read_exact(&mut first).unwrap();
            thread::sleep(Duration::from_secs(30));
        });

        let url = Url::parse(&format!("http://127.0.0.1:{port}/")).unwrap();
        let mut request = HttpRequest::get(url).body(vec![b'x'; 64 << 20]);
        request.method = String::from("PUT");
        let res = send_within(request);
        let err = res.expect("request still written 10 s after a 200 ms deadline");
        let err = err.unwrap_err();

        assert!(timed_out(&err), "{err:?}");
    }

    /// Reaching a server opens a connection and closes it; nothing
    /// listening fails.
    #[test]
    fn a_server_is_reached_before_any_request() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let mut host = HttpHost::new(Tls::default(), Proxy::None, DEADLINE, ());

        let url = Url::parse(&format!("http://127.0.0.1:{port}/dav/")).unwrap();
        host.reach(&url).unwrap();
        let (mut stream, _) = listener.accept().unwrap();
        let mut rest = Vec::new();
        stream.read_to_end(&mut rest).unwrap();
        assert!(rest.is_empty());

        drop(listener);
        assert!(host.reach(&url).is_err());
    }

    /// A URL of another scheme than `http` and `https` is refused before
    /// anything connects, as io-http refuses it.
    #[test]
    fn a_server_of_another_scheme_is_refused_unreached() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        listener.set_nonblocking(true).unwrap();
        let mut host = HttpHost::with_timeouts(Tls::default(), Proxy::None, DEADLINE, DEADLINE, ());

        let url = Url::parse(&format!("ftp://127.0.0.1:{port}/dav/")).unwrap();
        assert!(host.reach(&url).is_err());
        assert!(listener.accept().is_err(), "a connection was opened");
    }

    /// A host moves to the worker thread its connection runs on.
    #[test]
    fn a_host_is_send() {
        fn send<T: Send>() {}

        send::<HttpHost<()>>();
    }
}
