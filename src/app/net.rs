//! # Net module
//!
//! [`NetModule`], the net module of neverest's catalogue: io-net-std's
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

use io_env::EnvGet;
use io_free::{
    app::{self, Serve},
    buffer::HostBuffers,
    io::Io,
    pump::Answer,
    vocab::{Vocab, Yields},
};
use io_net::{
    Net, NetAnswer, NetIo, NetOpenIo, NetRead, NetSlot, NetYield, connect::NetProfile,
    datagram::DatagramIo, tls::NetTlsAccept,
};
use io_net_std::{
    NetHostStd,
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

/// Serves io-net's network group through the host, recording each request
/// in [`Exchange`].
///
/// A TLS upgrade starts the record of the request anew, so that a proxy's
/// handshake reads as no request.
impl<V> Serve<Net, V> for NetModule
where
    V: NetIo + NetOpenIo + DatagramIo + Yields<NetTlsAccept> + Yields<EnvGet>,
{
    fn serve<B: HostBuffers>(&mut self, ask: NetYield, mut answer: Answer<'_, V, B>) {
        let asked = Asked::of(&ask);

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
        };

        record(&mut self.exchange, &mut self.wrote, asked, filled);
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
pub type Slot = NetSlot;

/// What answers the network requests of a [`NetModule`].
pub enum NetHost {
    /// io-net-std's blocking net module, over real sockets.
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

/// A network request, as the exchange record reads it.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Asked {
    /// A connect or an open: a new connection.
    Connect,
    /// A TLS upgrade, after which the record starts anew: what went before
    /// was a proxy's handshake.
    Upgrade,
    /// A write.
    Write,
    /// A read waiting for an answer.
    Read,
    /// Anything else, the layer's probe of an idle connection (a read
    /// asking a zero timeout) included.
    Other,
}

impl Asked {
    /// What `ask` is to the record.
    pub fn of(ask: &NetYield) -> Self {
        match ask {
            NetYield::Connect(_) | NetYield::Open(_) => Self::Connect,
            NetYield::TlsUpgrade(_) => Self::Upgrade,
            NetYield::Write(_) => Self::Write,
            NetYield::Read(params) if params.timeout != Some(Duration::ZERO) => Self::Read,
            _ => Self::Other,
        }
    }
}

/// Records in `exchange` the request `asked`, a read having `filled` that
/// many octets.
///
/// `wrote` tells whether a request was written since the record was last
/// reset: a read after it means the request went whole.
pub fn record(exchange: &mut Exchange, wrote: &mut bool, asked: Asked, filled: Option<usize>) {
    match asked {
        Asked::Connect => exchange.connected = true,
        Asked::Upgrade => {
            *wrote = false;
            exchange.written = false;
            exchange.heard = false;
            exchange.ended = false;
        }
        Asked::Write => *wrote = true,
        Asked::Read => {
            if *wrote {
                exchange.written = true;
            }
            match filled {
                Some(0) => exchange.ended = true,
                Some(_) => exchange.heard = true,
                None => {}
            }
        }
        Asked::Other => {}
    }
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
    use io_net_std::proxy::NetProxy;

    let profile = NetProfileView {
        proxy: NetProxy::None,
        ..Default::default()
    };

    view(profile, NET_TIMEOUT)
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use io_free::{app::Module, buffer::Handle};
    use io_net::{NetReadParams, NetWriteParams, NetYield};
    use io_net_std::view::NetProfileView;

    use crate::app::net::{Asked, Exchange, NetModule, record, timed};

    /// What the record ends on after `steps`, each a request and what a read
    /// filled.
    fn recorded(steps: &[(Asked, Option<usize>)]) -> Exchange {
        let mut exchange = Exchange::default();
        let mut wrote = false;
        for (asked, filled) in steps {
            record(&mut exchange, &mut wrote, *asked, *filled);
        }
        exchange
    }

    #[test]
    fn a_read_asking_a_zero_timeout_is_the_probe_and_no_read() {
        let read = |timeout| {
            NetYield::Read(NetReadParams {
                handle: Handle(0),
                timeout,
            })
        };
        let write = NetYield::Write(NetWriteParams {
            handle: Handle(0),
            bytes: Vec::new(),
        });

        assert_eq!(Asked::of(&read(None)), Asked::Read);
        assert_eq!(Asked::of(&read(Some(Duration::from_secs(1)))), Asked::Read);
        assert_eq!(Asked::of(&read(Some(Duration::ZERO))), Asked::Other);
        assert_eq!(Asked::of(&write), Asked::Write);
        assert_eq!(Asked::of(&NetYield::Close(Handle(0))), Asked::Other);
    }

    #[test]
    fn a_request_written_then_read_went_whole() {
        let exchange = recorded(&[(Asked::Write, None), (Asked::Read, None)]);
        assert!(exchange.written);
        assert!(!exchange.heard && !exchange.ended && !exchange.connected);
    }

    #[test]
    fn a_write_no_read_followed_did_not_go_whole() {
        assert!(!recorded(&[(Asked::Write, None)]).written);
        assert!(!recorded(&[(Asked::Write, None), (Asked::Other, Some(0))]).written);
        assert!(!recorded(&[(Asked::Read, Some(4))]).written);
    }

    #[test]
    fn an_octet_read_is_heard_and_none_is_the_end_of_the_stream() {
        let heard = recorded(&[(Asked::Write, None), (Asked::Read, Some(12))]);
        assert!(heard.heard && !heard.ended);

        let ended = recorded(&[(Asked::Write, None), (Asked::Read, Some(0))]);
        assert!(ended.ended && !ended.heard);

        let probed = recorded(&[(Asked::Other, Some(0)), (Asked::Other, Some(3))]);
        assert_eq!(probed, Exchange::default(), "the probe is no read");
    }

    #[test]
    fn a_tls_upgrade_starts_the_record_of_the_request_anew() {
        let exchange = recorded(&[
            (Asked::Connect, None),
            (Asked::Write, None),
            (Asked::Read, Some(5)),
            (Asked::Upgrade, None),
            (Asked::Read, Some(0)),
        ]);

        assert!(exchange.connected, "the connection stays new");
        assert!(!exchange.written, "the proxy's handshake is no request");
        assert!(!exchange.heard);
        assert!(exchange.ended);
    }

    #[test]
    fn forgetting_resets_the_record() {
        let profile = NetProfileView::default();
        let view = timed(profile, Duration::from_secs(1), Duration::from_secs(1));
        let mut net = <NetModule as Module>::new(view);
        record(&mut net.exchange, &mut net.wrote, Asked::Write, None);
        record(&mut net.exchange, &mut net.wrote, Asked::Read, Some(3));
        assert!(net.exchange.written);

        net.forget();
        assert_eq!(net.exchange, Exchange::default());
        record(&mut net.exchange, &mut net.wrote, Asked::Read, None);
        assert!(!net.exchange.written, "the write before is forgotten");
    }

    #[test]
    fn a_timed_view_waits_its_deadlines() {
        let read = Duration::from_secs(30);
        let other = Duration::from_secs(60);
        let view = timed(NetProfileView::default(), read, other);

        assert_eq!(view.read_timeout, Some(read));
        assert_eq!(view.connect_timeout, Some(other));
        assert_eq!(view.write_timeout, Some(other));
        assert_eq!(view.profiles.len(), 1);
    }
}
