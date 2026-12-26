//! # IMAP host
//!
//! The catalogue an IMAP connection runs on, and [`ImapHost`], one
//! connection: neverest's net module, the read buffers and io-imap's binding
//! on an io-pim endpoint, which holds the session.
//!
//! Its two body modules ([`crate::imap::body`] to append, [`crate::pim`] to
//! fetch) are lent the sync's storage for one command, so no body is held
//! whole. The catalogue is built around each command from the parts the host
//! keeps, the lent storage borrowed for that command alone.
//!
//! Once a command lost the connection, every later one is refused until the
//! connector opens it again: an endpoint would sign in again at once, for
//! each collection left of a server that is gone.

use std::{
    io::{self, Read},
    marker::PhantomData,
    mem,
    sync::Arc,
};

use anyhow::Result;
use io_env_std::EnvHostStd;
use io_free::{app, app::Module as _, buffer::ReadBuffers, run::Run};
use io_imap::{
    body::ImapMessageBodies,
    client::{ImapBodyRun, ImapSession, error::ImapClientError},
    pim::ImapPimConfig,
    rfc3501::append::{ImapMessageAppendOptions, ImapMessageAppendOutput},
    send::IMAP_MAX_MESSAGE_LEN,
    types::mailbox::Mailbox,
};
use io_net_std::view::NetView;
use io_pim::{
    endpoint::{PimEndpoint, PimEndpointSession, PimMemo},
    sync::{PimEndpointSync, PimSyncBodies, PimSyncFetchParams, PimSyncListed, PimSyncParams},
};
use io_process_std::ProcessHostStd;
use io_random_std::RandomHost;
use pimalaya_config::secret::Secret;

use crate::{
    app::net::NetModule,
    imap::body::AppendSlot,
    pim::{FetchSink, FetchSlot, error_of},
};

/// The size each read buffer starts at, in octets.
const READ_BUFFER_SIZE: usize = 16 * 1024;

/// The size a read buffer may grow to, in octets: a response may reach
/// io-imap's bound with bytes of the next one behind it.
const READ_BUFFER_LIMIT: usize = 2 * IMAP_MAX_MESSAGE_LEN;

app! {
    net: crate::app::net;
    env: io_env_std;
    process: io_process_std;
    random: io_random_std;
    append: crate::imap::body;
    fetch: crate::pim;
}

/// One IMAP connection: the parts of its catalogue and its endpoint.
pub struct ImapHost {
    view: Arc<NetView>,
    net: NetModule,
    buffers: ReadBuffers,
    endpoint: PimEndpoint<ImapPimConfig>,
    memo: PimMemo,
}

/// The storage lent to one command.
#[derive(Default)]
struct Lent<'a> {
    source: Option<&'a mut dyn Read>,
    sink: Option<&'a mut dyn FetchSink>,
}

impl ImapHost {
    /// Connects as `config` and `view` say, authenticating with `secret`.
    pub fn connect(
        config: ImapPimConfig,
        view: Arc<NetView>,
        secret: Option<Secret>,
    ) -> Result<Self> {
        let mut host = Self {
            net: NetModule::new(Arc::clone(&view)),
            view,
            buffers: buffers(),
            endpoint: PimEndpoint::new(config, secret),
            memo: PimMemo::new(),
        };
        host.open()?;
        Ok(host)
    }

    /// Opens the connection again as it first opened, whatever it is at.
    ///
    /// The session is dropped without a word when its stream holds the rest
    /// of a response.
    pub fn reopen(&mut self) -> Result<()> {
        if self.live().is_some() {
            let (closed, _) = self.run(Lent::default(), |app, endpoint, _| {
                app.run(|io| PimEndpointSession::close(endpoint, io))
            });
            closed.map_err(error_of::<ImapClientError>)?;
        }
        self.open()
    }

    fn open(&mut self) -> Result<()> {
        let (opened, _) = self.run(Lent::default(), |app, endpoint, memo| {
            app.run(|io| PimEndpointSession::open(endpoint, io, memo))
        });
        opened.map_err(error_of::<ImapClientError>)
    }

    /// The session, `None` once it lost its connection.
    pub fn live(&self) -> Option<&ImapSession> {
        self.endpoint.session().filter(|session| !session.is_lost())
    }

    /// Runs one of io-imap's own commands on the session.
    pub fn command<T, E: From<ImapClientError>>(
        &mut self,
        f: impl FnOnce(&mut App<'_>, &mut ImapSession) -> Result<T, E>,
    ) -> Result<T, E> {
        self.on_session(Lent::default(), f).0
    }

    /// Lists a mailbox.
    pub fn list_page(&mut self, params: &PimSyncParams<'_>) -> Result<PimSyncListed> {
        self.guard()?;
        let (listed, _) = self.run(Lent::default(), |app, endpoint, memo| {
            app.run(|io| PimEndpointSync::enumerate(endpoint, io, memo, params))
        });
        listed.map_err(error_of::<ImapClientError>)
    }

    /// Fetches bodies into `sink`, returning the ids the server no longer
    /// holds.
    pub fn fetch_into(
        &mut self,
        params: &PimSyncFetchParams<'_>,
        sink: &mut dyn FetchSink,
    ) -> Result<Vec<String>> {
        self.guard()?;
        let lent = Lent {
            sink: Some(sink),
            ..Default::default()
        };
        let (fetched, failed) = self.run(lent, |app, endpoint, memo| {
            app.run(|io| PimEndpointSync::fetch(endpoint, io, memo, params))
        });

        match failed {
            Some(err) => Err(err.into()),
            None => fetched.map_err(error_of::<ImapClientError>),
        }
    }

    /// `APPEND` writing `len` octets read from `source`.
    ///
    /// `len` must match the source: a shorter one leaves the server waiting
    /// for the rest of the literal, which loses the connection. A `len` past
    /// what a literal announces fails before anything is written.
    pub fn append_stream(
        &mut self,
        mailbox: Mailbox<'_>,
        mut source: impl Read,
        len: usize,
        opts: ImapMessageAppendOptions,
    ) -> Result<ImapMessageAppendOutput> {
        let lent = Lent {
            source: Some(&mut source),
            ..Default::default()
        };
        let (appended, failed) = self.on_session(lent, |app, session| {
            app.imap_message_append_stream(session, mailbox, len, opts)
        });

        match failed {
            Some(err) => Err(err.into()),
            None => Ok(appended?),
        }
    }

    /// Refuses what comes after a lost connection.
    fn guard(&self) -> Result<(), ImapClientError> {
        match self.live() {
            Some(_) => Ok(()),
            None => Err(ImapClientError::ConnectionLost),
        }
    }

    fn on_session<'b, T, E: From<ImapClientError>>(
        &mut self,
        lent: Lent<'b>,
        f: impl FnOnce(&mut App<'b>, &mut ImapSession) -> Result<T, E>,
    ) -> (Result<T, E>, Option<io::Error>) {
        self.run(lent, |app, endpoint, _| match endpoint.session_mut() {
            Some(session) => f(app, session),
            None => Err(ImapClientError::ConnectionLost.into()),
        })
    }

    /// Runs `f` on the catalogue built from the parts the host keeps, `lent`
    /// going to its body modules.
    ///
    /// The parts are taken back after, with the storage's first failure.
    fn run<'b, T>(
        &mut self,
        lent: Lent<'b>,
        f: impl FnOnce(&mut App<'b>, &mut PimEndpoint<ImapPimConfig>, &mut PimMemo) -> T,
    ) -> (T, Option<io::Error>) {
        let mut app = App {
            modules: AppModules {
                net: mem::replace(&mut self.net, NetModule::new(Arc::clone(&self.view))),
                env: EnvHostStd,
                process: ProcessHostStd::default(),
                random: RandomHost,
                append: ImapMessageBodies {
                    sink: AppendSlot {
                        source: lent.source,
                        failed: None,
                    },
                },
                fetch: PimSyncBodies {
                    sink: FetchSlot {
                        sink: lent.sink,
                        failed: None,
                    },
                },
                events: (),
                lifetime: PhantomData,
            },
            buffers: mem::replace(&mut self.buffers, ReadBuffers::new(0, 0)),
        };

        let output = f(&mut app, &mut self.endpoint, &mut self.memo);

        let App { modules, buffers } = app;
        self.net = modules.net;
        self.buffers = buffers;

        let failed = modules.append.sink.failed.or(modules.fetch.sink.failed);
        (output, failed)
    }
}

/// The read buffers of a connection.
fn buffers() -> ReadBuffers {
    ReadBuffers::new(READ_BUFFER_SIZE, READ_BUFFER_LIMIT)
}

#[cfg(test)]
mod tests {
    use std::{
        io::{self, Write},
        pin::pin,
    };

    use anyhow::Error;
    use io_free::{
        app::Serve,
        buffer::{Handle, ReadBuffers},
        io::Io,
        pump::{Pump, PumpState},
    };
    use io_imap::{
        client::{ImapSession, error::ImapClientError},
        pim::ImapPimConfig,
        session::{ImapSessionOpenOptions, ImapSessionTransport},
    };
    use io_net::{NetAnswer, NetOutput, NetYield};
    use io_pim::{
        capability::PimDomain,
        error::{PimError, PimErrorCode},
        sync::{PimSync, PimSyncBodies, PimSyncBody, PimSyncFetchParams},
    };

    use crate::{
        imap::host::{AppOutput, AppVocab, AppYield, ImapHost, READ_BUFFER_SIZE, buffers},
        pim::{FetchSinks, FetchSlot, error_of},
    };

    /// A host moves to the worker thread its connection runs on.
    #[test]
    fn a_host_is_send() {
        fn send<T: Send>() {}

        send::<ImapHost>();
    }

    /// The binding's own error comes back, which the push reads its refusals
    /// off; any other keeps its text, its causes under it.
    #[test]
    fn a_binding_error_gives_io_imap_s_own_back() {
        let lost = ImapClientError::ConnectionLost;
        let text = lost.to_string();
        let err =
            error_of::<ImapClientError>(PimError::originated(PimErrorCode::Disconnected, lost));
        assert!(err.downcast_ref::<ImapClientError>().is_some());
        assert_eq!(err.to_string(), text);

        let mut err = PimError::new(PimErrorCode::Backend, "a");
        err.sources = vec![String::from("b"), String::from("c")];
        let chain = |err: Error| Vec::from_iter(err.chain().map(ToString::to_string));
        assert_eq!(chain(error_of::<ImapClientError>(err)), ["a", "b", "c"]);
        let alone = PimError::new(PimErrorCode::Backend, "a");
        assert_eq!(chain(error_of::<ImapClientError>(alone)), ["a"]);
    }

    /// A sink recording the largest write it took.
    #[derive(Default)]
    struct Pieces {
        body: Vec<u8>,
        largest: usize,
    }

    impl Write for &mut Pieces {
        fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
            self.largest = self.largest.max(buf.len());
            self.body.extend_from_slice(buf);
            Ok(buf.len())
        }

        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }

    /// A body larger than the read buffer reaches the sink whole, in pieces
    /// no larger than that buffer.
    ///
    /// The binding's fetch is driven by hand over the connection's read
    /// buffers, its bodies served by the connection's body module.
    #[test]
    fn a_body_crosses_the_host_in_pieces() {
        let body: Vec<u8> = (0..32 * READ_BUFFER_SIZE)
            .map(|i| (i % 251) as u8)
            .collect();
        let mut reply = format!("* 1 FETCH (BODY[] {{{}}}\r\n", body.len()).into_bytes();
        reply.extend_from_slice(&body);
        reply.extend_from_slice(b")\r\nA1 OK done\r\n");
        let mut unread = &reply[..];

        let mut pieces = Pieces::default();
        let mut sink = Some(&mut pieces);
        let mut sinks = FetchSinks {
            open: |_: &str| Ok(sink.take().expect("one body")),
            done: |_: &str, _: Option<&str>, _: &mut Pieces| Ok(()),
            current: None,
        };
        let mut bodies = PimSyncBodies {
            sink: FetchSlot {
                sink: Some(&mut sinks),
                failed: None,
            },
        };

        let config = ImapPimConfig {
            transport: ImapSessionTransport::Unix(String::new()),
            session: ImapSessionOpenOptions::default(),
            sasl: None,
            sort_fallback: None,
        };
        let mut session = ImapSession::new(Handle(0));
        session.selected = Some(String::from("INBOX"));
        let params = PimSyncFetchParams {
            domain: PimDomain::Mail,
            collection: "INBOX",
            ids: &["1"],
        };
        let io = Io::<AppVocab>::new();
        let fetch = pin!(PimSync::fetch(&config, io, &mut session, &params));
        let mut buffers: ReadBuffers = buffers();
        let mut pump = Pump::<AppVocab, _, _>::new(fetch, &mut buffers);

        let gone = loop {
            let (request, mut answer) = match pump.resume() {
                PumpState::Yielded { request, answer } => (request, answer),
                PumpState::Complete(output) => break output,
            };

            match request {
                AppYield::random(_) => {
                    answer.reply(AppOutput::random(Ok(1u64.to_be_bytes().to_vec())));
                }
                AppYield::net(NetYield::Write(_)) => {
                    answer.reply(AppOutput::net(NetOutput::Write(Ok(()))));
                }
                AppYield::net(NetYield::Read(params)) => {
                    let spare = answer.spare(params.handle).expect("read buffer full");
                    let n = spare.len().min(unread.len());
                    spare[..n].copy_from_slice(&unread[..n]);
                    unread = &unread[n..];
                    answer.filled(params.handle, n);
                }
                AppYield::fetch(ask) => {
                    Serve::<PimSyncBody, _>::serve(&mut bodies, ask, answer);
                }
                _ => panic!("a FETCH asks a tag, reads, writes and body requests only"),
            }
        };

        assert!(gone.unwrap().is_empty());
        assert!(bodies.sink.failed.is_none());
        drop(sinks);
        assert!(pieces.body == body, "the body arrived altered");
        assert!(pieces.largest <= READ_BUFFER_SIZE, "{}", pieces.largest);
    }
}
