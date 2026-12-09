//! # Net module
//!
//! [`NetModule`], the net module of neverest's catalogue: io-free-hosts'
//! blocking net module, which decides each connection's proxy and TLS from
//! the endpoint's [`NetView`], recording what each exchange did on the
//! network ([`Exchange`]). The tests swap its host for a scripted network.
//!
//! An endpoint's view is built once for the run ([`view`]) and shared:
//! every connection of the endpoint, each an `App` built from a
//! [`NetConfig`], holds it, and the pool keeps its connections from fetch
//! to fetch.

#![cfg_attr(
    not(any(
        feature = "imap",
        feature = "smtp",
        feature = "carddav",
        feature = "caldav",
        feature = "msgraph",
        feature = "gpeople",
        feature = "gcal",
        feature = "gmail"
    )),
    allow(dead_code)
)]

use std::{collections::BTreeMap, future::Future, sync::Arc, time::Duration};

use io_free::{
    app::{self, Serve},
    buffer::HostBuffers,
    env::EnvGet,
    io::Io,
    net::{
        Net, NetIo, NetOpenIo, NetRead, NetYield, connect::NetProfile, datagram::DatagramIo,
        tls::NetTlsAccept,
    },
    pump::Answer,
    slot,
    vocab::{Vocab, Yields},
};
use io_free_hosts::net::{
    std::NetHostStd,
    view::{NetProfileView, NetView},
};

#[cfg(test)]
use crate::scripted::Server;

/// How long a connect, a TLS handshake or a write waits for the server:
/// one minute, each socket operation its own budget.
pub const NET_TIMEOUT: Duration = Duration::from_secs(60);

/// The net module of the catalogue.
pub struct NetModule {
    /// What answers the network requests.
    pub host: NetHost,
    /// What the exchanges did since the record was last reset.
    pub exchange: Exchange,
    /// Whether a request was written since the record was last reset or
    /// the stream was upgraded to TLS.
    wrote: bool,
}

impl NetModule {
    /// Resets the record, before an exchange it reports on.
    #[cfg_attr(not(any(feature = "gmail", feature = "msgraph")), allow(dead_code))]
    pub fn forget(&mut self) {
        self.exchange = Exchange::default();
        self.wrote = false;
    }
}

/// Built from the endpoint's view, shared.
impl app::Module<'_> for NetModule {
    type Vocab = Net;
    type View = Arc<NetView>;

    fn new(view: Arc<NetView>) -> Self {
        Self {
            host: NetHost::Std(NetHostStd::new(view)),
            exchange: Exchange::default(),
            wrote: false,
        }
    }
}

/// Serves io-free's network group through the host, recording each request
/// in [`Exchange`].
///
/// A TLS upgrade starts the record of the request anew, so that a proxy's
/// handshake reads as no request.
impl<V> Serve<Net, V> for NetModule
where
    V: NetIo + NetOpenIo + DatagramIo + Yields<NetTlsAccept> + Yields<EnvGet>,
{
    fn serve<B: HostBuffers>(&mut self, ask: NetYield, mut answer: Answer<'_, V, B>) {
        let reads = match &ask {
            NetYield::Connect(_) | NetYield::Open(_) => {
                self.exchange.connected = true;
                false
            }
            NetYield::TlsUpgrade(_) => {
                self.wrote = false;
                self.exchange.written = false;
                self.exchange.heard = false;
                self.exchange.ended = false;
                false
            }
            NetYield::Write(_) => {
                self.wrote = true;
                false
            }
            NetYield::Read(params) => params.timeout != Some(Duration::ZERO),
            _ => false,
        };

        if reads && self.wrote {
            self.exchange.written = true;
        }

        let filled = match &mut self.host {
            NetHost::Std(host) => match ask {
                NetYield::Read(params) => {
                    let read = match answer.spare(params.handle) {
                        Ok(spare) => host.read(params.handle, spare, params.timeout),
                        Err(err) => Err(err.into()),
                    };

                    match read {
                        Ok(n) => {
                            answer.filled(params.handle, n);
                            Some(n)
                        }
                        Err(err) => {
                            answer.fail::<NetRead>(err);
                            None
                        }
                    }
                }
                ask => {
                    Serve::<Net, V>::serve(host, ask, answer);
                    None
                }
            },
            #[cfg(test)]
            NetHost::Script(server) => server.serve(ask, answer),
            #[cfg(test)]
            NetHost::Streams(streams) => streams.serve(ask, answer),
        };

        match filled {
            Some(0) if reads => self.exchange.ended = true,
            Some(_) if reads => self.exchange.heard = true,
            _ => {}
        }
    }

    fn front(
        &self,
        io: Io<V>,
        ask: NetYield,
    ) -> Result<impl Future<Output = <V as Vocab>::Output<'static>> + use<V>, NetYield> {
        match &self.host {
            NetHost::Std(host) => Serve::<Net, V>::front(host, io, ask),
            #[cfg(test)]
            _ => Err(ask),
        }
    }
}

/// The module `app!` reads.
pub type Module<'a> = NetModule;

/// Its slot.
pub type Slot = slot::Net;

/// What answers the network requests of a [`NetModule`].
pub enum NetHost {
    /// io-free-hosts' blocking net module, over real sockets.
    Std(NetHostStd),
    /// A scripted server, for the tests.
    #[cfg(test)]
    #[cfg_attr(
        not(any(
            feature = "carddav",
            feature = "caldav",
            feature = "msgraph",
            feature = "gpeople",
            feature = "gcal",
            feature = "gmail"
        )),
        allow(dead_code)
    )]
    Script(Server),
    /// Streams a test serves, one a connection, for the tests.
    #[cfg(test)]
    #[cfg_attr(not(feature = "msgraph"), allow(dead_code))]
    Streams(Streams),
}

/// What one exchange did on the network, as the host answered it.
///
/// It says what a library's error cannot: whether a request may have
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

/// The configuration a connection's catalogue is built from: its
/// endpoint's view, shared.
#[cfg_attr(
    not(any(
        feature = "smtp",
        feature = "carddav",
        feature = "caldav",
        feature = "msgraph",
        feature = "gpeople",
        feature = "gcal",
        feature = "gmail"
    )),
    allow(dead_code)
)]
pub struct NetConfig(pub Arc<NetView>);

impl AsRef<Arc<NetView>> for NetConfig {
    fn as_ref(&self) -> &Arc<NetView> {
        &self.0
    }
}

/// The view of an endpoint's connections, kept for the run, `profile` its
/// default profile.
///
/// A read asking no deadline waits `read_timeout` at most, a connect, a TLS
/// handshake and a write [`NET_TIMEOUT`].
pub fn view(profile: NetProfileView, read_timeout: Duration) -> Arc<NetView> {
    timed(profile, read_timeout, NET_TIMEOUT)
}

/// The view [`view`] builds, a connect, a TLS handshake and a write waiting
/// `timeout` at most.
pub fn timed(profile: NetProfileView, read_timeout: Duration, timeout: Duration) -> Arc<NetView> {
    let view = NetView {
        profiles: BTreeMap::from([(NetProfile::default(), profile)]),
        connect_timeout: Some(timeout),
        read_timeout: Some(read_timeout),
        write_timeout: Some(timeout),
        tls_accept: None,
    };

    Arc::new(view)
}

/// A view connecting directly with the default TLS, for the tests.
#[cfg(test)]
#[cfg_attr(
    not(any(
        feature = "imap",
        feature = "carddav",
        feature = "caldav",
        feature = "msgraph",
        feature = "gpeople",
        feature = "gcal",
        feature = "gmail"
    )),
    allow(dead_code)
)]
pub fn direct() -> Arc<NetView> {
    use io_free_hosts::net::proxy::NetProxy;

    let profile = NetProfileView {
        proxy: NetProxy::None,
        ..Default::default()
    };

    view(profile, NET_TIMEOUT)
}

/// A stream a test serves a connection over: what is written to it is
/// served, what it serves is read.
#[cfg(test)]
#[cfg_attr(not(feature = "msgraph"), allow(dead_code))]
pub(crate) trait Duplex: std::io::Read + std::io::Write + Send {}

#[cfg(test)]
impl<T: std::io::Read + std::io::Write + Send> Duplex for T {}

/// The streams of a test network, one a connection, opened in turn.
#[cfg(test)]
#[cfg_attr(not(feature = "msgraph"), allow(dead_code))]
pub struct Streams {
    /// Opens the stream of the next connection.
    pub open: Box<dyn FnMut() -> anyhow::Result<Box<dyn Duplex>> + Send>,
    opened: Vec<Option<Box<dyn Duplex>>>,
}

#[cfg(test)]
#[cfg_attr(not(feature = "msgraph"), allow(dead_code))]
impl Streams {
    /// Streams opened by `open`, none yet.
    pub fn new(open: impl FnMut() -> anyhow::Result<Box<dyn Duplex>> + Send + 'static) -> Self {
        Self {
            open: Box::new(open),
            opened: Vec::new(),
        }
    }

    /// Answers one network request over the streams, giving how many
    /// octets a read filled.
    ///
    /// A read asking a zero timeout, the layer's probe of an idle
    /// connection, finds nothing there.
    fn serve<V, B>(&mut self, ask: NetYield, mut answer: Answer<'_, V, B>) -> Option<usize>
    where
        V: NetIo,
        B: HostBuffers,
    {
        use std::io;

        use io_free::net::{
            Handle, NetClose, NetError, NetWrite, connect::NetConnect, tls::NetTlsUpgrade,
        };

        match ask {
            NetYield::Connect(_) => match (self.open)() {
                Ok(stream) => {
                    self.opened.push(Some(stream));
                    let handle = Handle((self.opened.len() - 1) as u32);
                    answer.reply(<V as Yields<NetConnect>>::reply(Ok(handle)));
                }
                Err(err) => {
                    let err = NetError::failed(io::Error::other(format!("{err:#}")));
                    answer.fail::<NetConnect>(err);
                }
            },
            NetYield::TlsUpgrade(_) => answer.reply(<V as Yields<NetTlsUpgrade>>::reply(Ok(()))),
            NetYield::Close(handle) => {
                self.opened[handle.0 as usize] = None;
                answer.buffers().remove(handle);
                answer.reply(<V as Yields<NetClose>>::reply(Ok(())));
            }
            NetYield::Write(params) => {
                let stream = self.opened[params.handle.0 as usize].as_mut();
                let written = match stream {
                    Some(stream) => stream.write_all(&params.bytes).map_err(NetError::failed),
                    None => Err(NetError::Eof),
                };
                answer.reply(<V as Yields<NetWrite>>::reply(written));
            }
            NetYield::Read(params) => {
                if params.timeout == Some(Duration::ZERO) {
                    answer.fail::<NetRead>(NetError::TimedOut);
                    return None;
                }

                let Some(stream) = self.opened[params.handle.0 as usize].as_mut() else {
                    answer.fail::<NetRead>(NetError::Eof);
                    return None;
                };

                let spare = answer.spare(params.handle).expect("read buffer full");
                match stream.read(spare) {
                    Ok(n) => {
                        answer.filled(params.handle, n);
                        return Some(n);
                    }
                    Err(err) => answer.fail::<NetRead>(NetError::failed(err)),
                }
            }
            _ => unimplemented!("a test network serves streams only"),
        }

        None
    }
}
