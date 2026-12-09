//! # HTTP host
//!
//! The connection the HTTP connectors (CardDAV, CalDAV, Gmail, Google
//! Calendar, Google People, Microsoft Graph) run their library's commands
//! on: an [`App`] beside the library's session, whose io-http layer keeps
//! one connection per origin.
//!
//! The layer opens a connection again once the server closed it; a read
//! lost with a reused connection goes again once on a new one, a write
//! never. A redirect comes back unfollowed, and one a coroutine asks to
//! decide gets what it proposed.
//!
//! A connection has its own host, owned by its client: a pool of
//! connections is as many [`App`].

use std::{io, sync::Arc, time::Duration};

use io_free::{
    buffer::ReadBuffers,
    net::{
        NetError,
        connect::{NetEndpoint, NetProfile},
    },
    run::Run,
};
use io_free_hosts::net::view::NetView;
use io_http::{
    client::HttpRun, coroutine::HttpSendError, layer::HttpLayer,
    rfc9112::read_headers::HTTP_DEFAULT_MAX_HEADERS_LEN,
};
use url::{Host as UrlHost, Url};

use crate::app::{
    App,
    net::{Exchange, NetConfig, NetHost},
};
#[cfg(test)]
use crate::{
    app::net::{Duplex, Streams},
    scripted::Server,
};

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

/// The size the read buffers start at, in octets.
const READ_BUFFER_SIZE: usize = 16 * 1024;

/// The size a read buffer may grow to, in octets: past the largest head.
///
/// A head too long fails in its coroutine before the buffer is full; a body
/// moves out as it is read and never needs it.
const READ_BUFFER_LIMIT: usize = 16 * HTTP_DEFAULT_MAX_HEADERS_LEN;

/// The HTTP connections of one connector: the catalogue they run on and
/// the library's session.
pub struct HttpHost<S> {
    /// The catalogue the commands run on.
    pub app: App<'static>,
    /// The library's session: its layer, credential and discoveries.
    pub session: S,
}

impl<S: HttpSession> HttpHost<S> {
    /// A host opening its connections as `view` says, offering `alpn`
    /// through ALPN. Nothing is sent yet.
    pub fn new(view: Arc<NetView>, alpn: Vec<String>, mut session: S) -> Self {
        session.layer().alpn = alpn;
        let app = app(view);
        Self { app, session }
    }

    /// A host whose network is the scripted `server`.
    #[cfg(test)]
    pub(crate) fn scripted(server: Server, session: S) -> Self {
        let mut app = app(crate::app::net::direct());
        app.modules.net.host = NetHost::Script(server);
        Self { app, session }
    }

    /// A host whose connections are the streams `open` gives, each read
    /// served from what was written to it.
    #[cfg(test)]
    #[cfg_attr(not(feature = "msgraph"), allow(dead_code))]
    pub(crate) fn streamed(
        open: impl FnMut() -> anyhow::Result<Box<dyn Duplex>> + Send + 'static,
        session: S,
    ) -> Self {
        let mut app = app(crate::app::net::direct());
        app.modules.net.host = NetHost::Streams(Streams::new(open));
        Self { app, session }
    }

    /// What the exchanges did on the network since [`Self::forget`].
    #[cfg_attr(not(any(feature = "gmail", feature = "msgraph")), allow(dead_code))]
    pub fn exchange(&self) -> Exchange {
        self.app.modules.net.exchange
    }

    /// Resets the record [`Self::exchange`] reads, before an exchange.
    #[cfg_attr(not(any(feature = "gmail", feature = "msgraph")), allow(dead_code))]
    pub fn forget(&mut self) {
        self.app.modules.net.forget();
    }

    /// Closes every connection of the layer, so the next request goes over
    /// a new one.
    #[cfg_attr(not(any(feature = "gmail", feature = "msgraph")), allow(dead_code))]
    pub fn fresh(&mut self) -> Result<(), HttpSendError> {
        self.app.http_connections_close(self.session.layer())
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
                alpn: self.session.layer().alpn.clone(),
            },
            scheme => {
                let err = io::Error::other(format!("URL scheme {scheme} is no HTTP"));
                return Err(NetError::failed(err));
            }
        };

        match &self.app.modules.net.host {
            NetHost::Std(_) => {}
            #[cfg(test)]
            NetHost::Script(server) => return server.reaches(&endpoint),
            #[cfg(test)]
            NetHost::Streams(_) => return Ok(()),
        }

        let handle = self
            .app
            .run(|io| io.connect(endpoint, NetProfile::default()))?;
        self.app.close(handle)
    }
}

/// The catalogue of a connection over `view`, its read buffers sized for
/// HTTP.
fn app(view: Arc<NetView>) -> App<'static> {
    let mut app = App::new(&NetConfig(view));
    app.buffers = ReadBuffers::new(READ_BUFFER_SIZE, READ_BUFFER_LIMIT);
    app
}

/// A library's session holding the io-http layer its commands send on.
pub trait HttpSession {
    /// The layer.
    fn layer(&mut self) -> &mut HttpLayer;
}

/// The layer alone, for the tests.
#[cfg(test)]
impl HttpSession for HttpLayer {
    fn layer(&mut self) -> &mut HttpLayer {
        self
    }
}

#[cfg(any(feature = "carddav", feature = "caldav"))]
impl HttpSession for io_webdav::client::WebdavSession {
    fn layer(&mut self) -> &mut HttpLayer {
        &mut self.layer
    }
}

#[cfg(feature = "msgraph")]
impl HttpSession for io_msgraph::v1::client::MsgraphSession {
    fn layer(&mut self) -> &mut HttpLayer {
        &mut self.layer
    }
}

#[cfg(feature = "gmail")]
impl HttpSession for io_gmail::v1::client::GmailSession {
    fn layer(&mut self) -> &mut HttpLayer {
        &mut self.layer
    }
}

#[cfg(feature = "gcal")]
impl HttpSession for io_gcal::v3::client::GcalSession {
    fn layer(&mut self) -> &mut HttpLayer {
        &mut self.layer
    }
}

#[cfg(feature = "gpeople")]
impl HttpSession for io_gpeople::v1::client::GpeopleSession {
    fn layer(&mut self) -> &mut HttpLayer {
        &mut self.layer
    }
}

#[cfg(test)]
mod tests {
    use std::{
        error::Error,
        io::{BufRead, BufReader, Read},
        net::TcpListener,
        sync::mpsc,
        thread,
        time::Duration,
    };

    use io_free::net::NetError;
    use io_free_hosts::net::{proxy::NetProxy, view::NetProfileView};
    use io_http::{
        client::HttpRun,
        coroutine::HttpSendError,
        layer::HttpLayer,
        rfc9110::{request::HttpRequest, response::HttpResponse, status::HttpStatusCode},
    };
    use url::Url;

    use crate::{
        app::net::timed,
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

    /// A host connecting directly, every connect, handshake, read and write
    /// waiting [`DEADLINE`] at most.
    fn deadlined() -> HttpHost<HttpLayer> {
        let profile = NetProfileView {
            proxy: NetProxy::None,
            ..Default::default()
        };

        HttpHost::new(
            timed(profile, DEADLINE, DEADLINE),
            Vec::new(),
            HttpLayer::default(),
        )
    }

    /// Sends a `method` request through `host`.
    fn send(host: &mut HttpHost<HttpLayer>, method: &str) -> Result<HttpResponse, HttpSendError> {
        host.app.http_send(&mut host.session, request(method))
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
            let mut host = deadlined();
            let sent = host.app.http_send(&mut host.session, request);
            let _ = tx.send(sent.map(|_| ()));
        });

        rx.recv_timeout(Duration::from_secs(10)).ok()
    }

    /// Requests on one origin share its connection while the server keeps
    /// it.
    #[test]
    fn a_connection_serves_requests_in_turn() {
        let server = Server::new(vec![vec![ok(), ok()]]);
        let mut host = HttpHost::scripted(server.clone(), HttpLayer::default());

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
            let mut host = HttpHost::scripted(server.clone(), HttpLayer::default());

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
        let mut host = HttpHost::scripted(server.clone(), HttpLayer::default());
        send(&mut host, "GET").unwrap();
        assert_eq!(
            send(&mut host, "REPORT").unwrap().status,
            HttpStatusCode(200)
        );
        assert_eq!(server.lines(), ["GET /book/", "REPORT /book/"]);

        let server = Server::new(vec![vec![ok(), Step::Broken], vec![ok()]]);
        let mut host = HttpHost::scripted(server.clone(), HttpLayer::default());
        send(&mut host, "GET").unwrap();
        assert!(send(&mut host, "PUT").is_err());
        assert_eq!(server.lines(), ["GET /book/"]);
        assert_eq!(server.left(), 1);
    }

    /// A read timing out fails the request with the deadline.
    #[test]
    fn a_read_timing_out_fails_the_request() {
        let server = Server::new(vec![vec![Step::Timeout]]);
        let mut host = HttpHost::scripted(server, HttpLayer::default());

        let err = send(&mut host, "GET").unwrap_err();
        assert!(timed_out(&err), "{err:?}");
    }

    /// A 3xx comes back to the coroutine as its response, the host sending
    /// nothing more.
    #[test]
    fn a_redirect_comes_back_unfollowed() {
        let moved = reply("302 Found", &[("Location", "https://other.example/")]);
        let server = Server::new(vec![vec![Step::Reply(moved.into_bytes())]]);
        let mut host = HttpHost::scripted(server.clone(), HttpLayer::default());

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
        let mut host = deadlined();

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
        let mut host = deadlined();

        let url = Url::parse(&format!("ftp://127.0.0.1:{port}/dav/")).unwrap();
        assert!(host.reach(&url).is_err());
        assert!(listener.accept().is_err(), "a connection was opened");
    }

    /// A host moves to the worker thread its connection runs on.
    #[test]
    fn a_host_is_send() {
        fn send<T: Send>() {}

        send::<HttpHost<HttpLayer>>();
    }
}
