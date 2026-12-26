//! # DAV host
//!
//! The catalogue a DAV source runs on, and [`DavHost`]: neverest's net
//! module, the read buffers and io-webdav's binding of the flavour served,
//! on an io-pim endpoint, which holds the session.
//!
//! The catalogue is built around each command from the parts the host keeps,
//! its body module ([`crate::pim`]) lent the sync's storage for that command
//! alone. The HTTP layer opens a connection again by itself, so the session
//! is never lost.

use std::{io, marker::PhantomData, mem, sync::Arc};

use anyhow::Result;
use io_env_std::EnvHostStd;
use io_free::{app, app::Module as _, buffer::ReadBuffers, run::Run};
use io_net::connect::NetProfile;
use io_net_std::view::NetView;
use io_pim::{
    endpoint::{PimEndpoint, PimEndpointSession, PimMemo},
    sync::{PimEndpointSync, PimSyncBodies, PimSyncFetchParams, PimSyncListed, PimSyncParams},
};
use io_process_std::ProcessHostStd;
use io_random_std::RandomHost;
use io_webdav::{
    client::{WebdavSession, error::WebdavClientError},
    pim::{WebdavPimAuth, WebdavPimRoot, caldav::CaldavPimConfig, carddav::CarddavPimConfig},
};
use log::warn;
use pimalaya_config::secret::Secret;

use crate::{
    account::{DavAccount, DavEndpoint},
    app::net::NetModule,
    dav::client::DavKind,
    http,
    pim::{FetchSink, FetchSlot, error_of},
};

app! {
    net: crate::app::net;
    env: io_env_std;
    process: io_process_std;
    random: io_random_std;
    fetch: crate::pim;
}

/// The parts of one source's catalogue, and its endpoint.
pub struct DavHost {
    view: Arc<NetView>,
    net: NetModule,
    buffers: ReadBuffers,
    binding: Binding,
    memo: PimMemo,
}

/// The endpoint of the flavour served.
enum Binding {
    Card(PimEndpoint<CarddavPimConfig>),
    Cal(PimEndpoint<CaldavPimConfig>),
}

/// Runs `$run` on the endpoint of either flavour.
macro_rules! on_binding {
    ($binding:expr, $endpoint:ident => $run:expr) => {
        match $binding {
            Binding::Card($endpoint) => $run,
            Binding::Cal($endpoint) => $run,
        }
    };
}

impl DavHost {
    /// A host serving `account`, nothing sent yet.
    pub fn new(account: &DavAccount) -> Self {
        let root = match &account.endpoint {
            DavEndpoint::Server(url) => WebdavPimRoot::Base(url.clone()),
            DavEndpoint::Home(url) => WebdavPimRoot::Home(url.clone()),
        };
        let alpn = account.alpn.clone();
        let auth = match &account.auth {
            Some(_) => WebdavPimAuth::Header,
            None => WebdavPimAuth::None,
        };
        let profile = NetProfile::default();
        let secret = account.auth.clone().map(Secret::Raw);
        let warn = |text: &str| warn!("{text}");

        let binding = match account.kind {
            DavKind::Card => {
                let config = CarddavPimConfig {
                    root,
                    alpn,
                    auth,
                    profile,
                    warn,
                };
                Binding::Card(PimEndpoint::new(config, secret))
            }
            DavKind::Cal => {
                let config = CaldavPimConfig {
                    root,
                    alpn,
                    auth,
                    profile,
                    warn,
                };
                Binding::Cal(PimEndpoint::new(config, secret))
            }
        };

        Self {
            net: NetModule::new(Arc::clone(&account.net)),
            view: Arc::clone(&account.net),
            buffers: http::buffers(),
            binding,
            memo: PimMemo::new(),
        }
    }

    /// Opens the session, discovering the home set unless it is configured.
    pub fn open(&mut self) -> Result<()> {
        let (opened, _) = self.run(None, |app, binding, memo| {
            on_binding!(binding, endpoint => {
                app.run(|io| PimEndpointSession::open(endpoint, io, memo))
            })
        });
        opened.map_err(error_of::<WebdavClientError>)
    }

    /// The session, `None` until it is open.
    pub fn session(&self) -> Option<&WebdavSession> {
        on_binding!(&self.binding, endpoint => endpoint.session())
    }

    /// Runs one of io-webdav's own commands on the session.
    pub fn command<T>(
        &mut self,
        f: impl FnOnce(&mut App<'_>, &mut WebdavSession) -> Result<T, WebdavClientError>,
    ) -> Result<T, WebdavClientError> {
        let (output, _) = self.run(None, |app, binding, _| {
            let session = on_binding!(binding, endpoint => endpoint.session_mut());
            match session {
                Some(session) => f(app, session),
                None => Err(WebdavClientError::MissingPrincipal),
            }
        });
        output
    }

    /// Lists a page of a collection.
    pub fn list_page(&mut self, params: &PimSyncParams<'_>) -> Result<PimSyncListed> {
        let (listed, _) = self.run(None, |app, binding, memo| {
            on_binding!(binding, endpoint => {
                app.run(|io| PimEndpointSync::enumerate(endpoint, io, memo, params))
            })
        });
        listed.map_err(error_of::<WebdavClientError>)
    }

    /// Fetches bodies into `sink`, returning the ids the server no longer
    /// holds.
    pub fn fetch_into(
        &mut self,
        params: &PimSyncFetchParams<'_>,
        sink: &mut dyn FetchSink,
    ) -> Result<Vec<String>> {
        let (fetched, failed) = self.run(Some(sink), |app, binding, memo| {
            on_binding!(binding, endpoint => {
                app.run(|io| PimEndpointSync::fetch(endpoint, io, memo, params))
            })
        });

        match failed {
            Some(err) => Err(err.into()),
            None => fetched.map_err(error_of::<WebdavClientError>),
        }
    }

    /// Runs `f` on the catalogue built from the parts the host keeps, `sink`
    /// going to its body module.
    ///
    /// The parts are taken back after, with the storage's first failure.
    fn run<'b, T>(
        &mut self,
        sink: Option<&'b mut dyn FetchSink>,
        f: impl FnOnce(&mut App<'b>, &mut Binding, &mut PimMemo) -> T,
    ) -> (T, Option<io::Error>) {
        let mut app = App {
            modules: AppModules {
                net: mem::replace(&mut self.net, NetModule::new(Arc::clone(&self.view))),
                env: EnvHostStd,
                process: ProcessHostStd::default(),
                random: RandomHost,
                fetch: PimSyncBodies {
                    sink: FetchSlot { sink, failed: None },
                },
                events: (),
                lifetime: PhantomData,
            },
            buffers: mem::replace(&mut self.buffers, ReadBuffers::new(0, 0)),
        };

        let output = f(&mut app, &mut self.binding, &mut self.memo);

        let App { modules, buffers } = app;
        self.net = modules.net;
        self.buffers = buffers;
        (output, modules.fetch.sink.failed)
    }

    /// A host serving `account` over the scripted `server`, its session
    /// open.
    #[cfg(all(test, feature = "carddav"))]
    pub(crate) fn scripted(account: &DavAccount, server: crate::scripted::Server) -> Self {
        let mut host = Self::new(account);
        host.net.host = crate::app::net::NetHost::Script(server);
        host.open().unwrap();
        host
    }
}
