//! # HTTP host
//!
//! The connection the REST connectors (Gmail, Google Calendar, Google
//! People, Microsoft Graph) run their library's commands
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

use io_free::{buffer::ReadBuffers, run::Run};
use io_http::{
    client::HttpRun, coroutine::HttpSendError, layer::HttpLayer,
    rfc9112::read_headers::HTTP_DEFAULT_MAX_HEADERS_LEN,
};
use io_net::{
    NetAsk, NetError,
    connect::{NetEndpoint, NetProfile},
};
use io_net_std::view::NetView;
use url::{Host as UrlHost, Url};

use crate::app::{
    App,
    net::{Exchange, NetConfig, NetHost},
};
#[cfg(test)]
use crate::scripted::Server;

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
    #[cfg_attr(
        not(any(
            feature = "gmail",
            feature = "gcal",
            feature = "gpeople",
            feature = "msgraph"
        )),
        allow(dead_code)
    )]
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
    #[cfg_attr(
        not(any(
            feature = "gmail",
            feature = "gcal",
            feature = "gpeople",
            feature = "msgraph"
        )),
        allow(dead_code)
    )]
    pub fn reach(&mut self, url: &Url) -> Result<(), NetError> {
        let alpn = self.session.layer().alpn.clone();
        reach_on(&mut self.app, url, alpn)
    }
}

/// [`HttpHost::reach`] for a host running on a catalogue of its own.
#[cfg(any(feature = "carddav", feature = "caldav"))]
pub fn reach(view: Arc<NetView>, url: &Url, alpn: Vec<String>) -> Result<(), NetError> {
    reach_on(&mut app(view), url, alpn)
}

fn reach_on(app: &mut App<'_>, url: &Url, alpn: Vec<String>) -> Result<(), NetError> {
    let endpoint = endpoint(url, alpn)?;

    match &app.modules.net.host {
        NetHost::Std(_) => {}
        #[cfg(test)]
        NetHost::Script(server) => return server.reaches(&endpoint),
    }

    let handle = app.run(|io| io.connect(endpoint, NetProfile::default()))?;
    app.run(|io| io.close(handle))
}

/// The endpoint serving `url`: plain TCP for `http`, TLS offering `alpn`
/// for `https`, any other scheme refused.
fn endpoint(url: &Url, alpn: Vec<String>) -> Result<NetEndpoint, NetError> {
    let host = match url.host() {
        Some(UrlHost::Domain(domain)) => domain.to_owned(),
        Some(UrlHost::Ipv4(addr)) => addr.to_string(),
        Some(UrlHost::Ipv6(addr)) => addr.to_string(),
        None => return Err(NetError::failed(io::Error::other("URL without a host"))),
    };
    let port = url.port_or_known_default().unwrap_or(443);

    match url.scheme() {
        "http" => Ok(NetEndpoint::Tcp { host, port }),
        "https" => Ok(NetEndpoint::Tls { host, port, alpn }),
        scheme => {
            let err = io::Error::other(format!("URL scheme {scheme} is no HTTP"));
            Err(NetError::failed(err))
        }
    }
}

/// The catalogue of a connection over `view`, its read buffers sized for
/// HTTP.
fn app(view: Arc<NetView>) -> App<'static> {
    let mut app = App::new(&NetConfig(view));
    app.buffers = buffers();
    app
}

/// The read buffers of an HTTP connection.
pub fn buffers() -> ReadBuffers {
    ReadBuffers::new(READ_BUFFER_SIZE, READ_BUFFER_LIMIT)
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
    use std::error::Error;

    use io_http::{
        client::HttpRun,
        coroutine::HttpSendError,
        layer::HttpLayer,
        rfc9110::{request::HttpRequest, response::HttpResponse, status::HttpStatusCode},
    };
    use io_net::{NetError, connect::NetEndpoint};
    use url::Url;

    use crate::{
        http::{HttpHost, endpoint},
        scripted::{Server, Step, reply},
    };

    fn ok() -> Step {
        Step::Reply(reply("200 OK", &[]).into_bytes())
    }

    fn request(method: &str) -> HttpRequest {
        let mut request = HttpRequest::get(Url::parse("https://dav.example.org/book/").unwrap());
        request.method = method.to_owned();
        request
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

    /// A read timing out fails the request with the deadline.
    #[test]
    fn a_read_timing_out_fails_the_request() {
        let server = Server::new(vec![vec![Step::Timeout]]);
        let mut host = HttpHost::scripted(server, HttpLayer::default());

        let err = send(&mut host, "GET").unwrap_err();
        assert!(timed_out(&err), "{err:?}");
    }

    /// A server is reached over plain TCP for `http`, over TLS offering the
    /// layer's ALPN for `https`, on the scheme's port unless the URL names one.
    #[test]
    fn a_server_is_reached_at_the_endpoint_its_url_names() {
        let alpn = vec![String::from("http/1.1")];

        let url = Url::parse("http://127.0.0.1:8080/dav/").unwrap();
        let host = String::from("127.0.0.1");
        let tcp = NetEndpoint::Tcp { host, port: 8080 };
        assert_eq!(endpoint(&url, alpn.clone()).unwrap(), tcp);

        let url = Url::parse("https://dav.example.org/dav/").unwrap();
        let host = String::from("dav.example.org");
        let alpn_sent = alpn.clone();
        let tls = NetEndpoint::Tls {
            host,
            port: 443,
            alpn: alpn_sent,
        };
        assert_eq!(endpoint(&url, alpn.clone()).unwrap(), tls);

        let url = Url::parse("https://[::1]:8443/").unwrap();
        let host = String::from("::1");
        let alpn_sent = alpn.clone();
        let tls = NetEndpoint::Tls {
            host,
            port: 8443,
            alpn: alpn_sent,
        };
        assert_eq!(endpoint(&url, alpn).unwrap(), tls);
    }

    /// A URL of another scheme than `http` and `https`, or of no host, names
    /// no endpoint, so nothing connects.
    #[test]
    fn a_server_of_another_scheme_is_refused_unreached() {
        let url = Url::parse("ftp://127.0.0.1:21/dav/").unwrap();
        let err = endpoint(&url, Vec::new()).unwrap_err();
        let why = err.source().map(ToString::to_string).unwrap_or_default();
        assert!(why.contains("ftp"), "{why}");

        let url = Url::parse("unix:/run/dav.sock").unwrap();
        assert!(endpoint(&url, Vec::new()).is_err());
    }

    /// A host moves to the worker thread its connection runs on.
    #[test]
    fn a_host_is_send() {
        fn send<T: Send>() {}

        send::<HttpHost<HttpLayer>>();
    }
}
