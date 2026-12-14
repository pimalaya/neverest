//! # IMAP host
//!
//! The catalogue an IMAP connection runs io-imap's commands on, and
//! [`ImapHost`], one connection: neverest's net module, the read buffers
//! and the [`ImapSession`] the open gave.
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
use io_env_std::EnvHostStd;
use io_free::{
    app,
    app::Module as _,
    buffer::{Handle, ReadBuffers},
};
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
    types::{mailbox::Mailbox, response::Capability, sequence::SequenceSet},
};
use io_net_std::view::NetView;
use io_random_std::RandomHost;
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

app! {
    net: crate::app::net;
    env: io_env_std;
    random: io_random_std;
    body: crate::imap::body;
}

/// One IMAP connection: the parts of its catalogue and its session.
pub struct ImapHost {
    view: Arc<NetView>,
    net: NetModule,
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
        future::Future,
        io::{self, Write},
        num::NonZeroU32,
        pin::{Pin, pin},
    };

    use io_free::{
        app::Serve,
        buffer::{Handle, ReadBuffers},
        io::Io,
        pump::{Answer, Pump, PumpState},
    };
    use io_imap::{
        body::{ImapMessageBodies, ImapMessageBody},
        rfc3501::fetch_stream::{ImapMessageFetchStreamOptions, imap_message_fetch_stream},
    };
    use io_net::{NetAnswer, NetOutput, NetYield};

    use crate::imap::{
        body::{BodySink, BodySlot},
        host::{AppOutput, AppVocab, AppYield, ImapHost, READ_BUFFER_SIZE, buffers},
    };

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

    /// The host a streamed command is driven by hand with.
    ///
    /// Each read is answered with all the buffer takes of `unread`, each body
    /// request served by the body module, through its front as the catalogue
    /// does.
    struct Hand<'a, 'b> {
        unread: &'a [u8],
        bodies: ImapMessageBodies<BodySlot<'b>>,
    }

    impl Hand<'_, '_> {
        /// Runs `coroutine` to completion over `buffers`.
        fn pump<F: Future>(
            &mut self,
            coroutine: Pin<&mut F>,
            buffers: &mut ReadBuffers,
        ) -> F::Output {
            let mut pump = Pump::<AppVocab, _, _>::new(coroutine, buffers);

            loop {
                match pump.resume() {
                    PumpState::Yielded { request, answer } => self.dispatch(request, answer),
                    PumpState::Complete(output) => break output,
                }
            }
        }

        /// Answers `ask`.
        fn dispatch(&mut self, ask: AppYield, mut answer: Answer<'_, AppVocab, &mut ReadBuffers>) {
            match ask {
                AppYield::random(_) => {
                    answer.reply(AppOutput::random(Ok(1u64.to_be_bytes().to_vec())));
                }
                AppYield::net(NetYield::Write(_)) => {
                    answer.reply(AppOutput::net(NetOutput::Write(Ok(()))));
                }
                AppYield::net(NetYield::Read(params)) => {
                    let spare = answer.spare(params.handle).expect("read buffer full");
                    let n = spare.len().min(self.unread.len());
                    spare[..n].copy_from_slice(&self.unread[..n]);
                    self.unread = &self.unread[n..];
                    answer.filled(params.handle, n);
                }
                AppYield::body(ask) => {
                    match Serve::<ImapMessageBody, AppVocab>::front(&self.bodies, Io::new(), ask) {
                        Ok(front) => {
                            let front = pin!(front);
                            let output = self.pump(front, answer.buffers());
                            answer.reply(output);
                        }
                        Err(ask) => self.bodies.serve(ask, answer),
                    }
                }
                _ => panic!("a FETCH asks a tag, reads, writes and body requests only"),
            }
        }
    }

    /// A body larger than the read buffer reaches the sink whole, in
    /// pieces no larger than that buffer.
    ///
    /// io-imap's streamed FETCH is driven by hand over the connection's
    /// read buffers, its body requests served by the connection's body
    /// module.
    #[test]
    fn a_body_crosses_the_host_in_pieces() {
        let body: Vec<u8> = (0..32 * READ_BUFFER_SIZE)
            .map(|i| (i % 251) as u8)
            .collect();
        let mut reply = format!("* 1 FETCH (UID 1 BODY[] {{{}}}\r\n", body.len()).into_bytes();
        reply.extend_from_slice(&body);
        reply.extend_from_slice(b")\r\nA1 OK done\r\n");

        let mut sink = Pieces {
            body: Vec::new(),
            largest: 0,
        };
        let mut storage = BodySink(&mut sink);
        let mut hand = Hand {
            unread: &reply,
            bodies: ImapMessageBodies {
                sink: BodySlot {
                    host: Some(&mut storage),
                    failed: None,
                },
            },
        };

        let uid = NonZeroU32::new(1).unwrap();
        let opts = ImapMessageFetchStreamOptions {
            uid: true,
            ..Default::default()
        };
        let fetch = pin!(imap_message_fetch_stream(
            Io::<AppVocab>::new(),
            Handle(0),
            uid,
            opts
        ));
        let fetched = hand.pump(fetch, &mut buffers());

        fetched.unwrap();
        assert!(hand.bodies.sink.failed.is_none());
        drop(hand);
        assert!(sink.body == body, "the body arrived altered");
        assert!(sink.largest <= READ_BUFFER_SIZE, "{}", sink.largest);
    }
}
