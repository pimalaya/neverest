//! # IMAP bodies
//!
//! The body module of the IMAP catalogue ([`crate::imap::host`]): io-imap's
//! [`ImapMessageBodies`] over a [`BodySlot`], which the host lends the
//! sync's storage for one streamed command, so no body is held whole.
//!
//! A failure of the storage fails the command's request; the slot keeps the
//! first one, which the host returns in place of the command's error.

use std::io::{self, Read, Write};

use io_free::net::NetError;
use io_imap::body::{ImapMessageBodies, ImapMessageBody, ImapMessageBodySink};

/// The storage lent to the command running, and its first failure.
#[derive(Default)]
pub struct BodySlot<'a> {
    /// The storage, `None` between streamed commands.
    pub host: Option<&'a mut dyn BodyHost>,
    /// The first failure of the storage.
    pub failed: Option<io::Error>,
}

impl BodySlot<'_> {
    /// Keeps `done`'s failure, answering the command a network one.
    fn kept(&mut self, done: io::Result<()>) -> Result<(), NetError> {
        let err = match done {
            Ok(()) => return Ok(()),
            Err(err) => err,
        };

        let net = NetError::failed(io::Error::new(err.kind(), "body storage failed"));
        self.failed.get_or_insert(err);
        Err(net)
    }
}

impl ImapMessageBodySink for BodySlot<'_> {
    fn start(&mut self, uid: u32) -> Result<(), NetError> {
        let started = match &mut self.host {
            Some(host) => host.start(uid),
            None => Err(io::ErrorKind::Unsupported.into()),
        };
        self.kept(started)
    }

    fn write(&mut self, bytes: &[u8]) -> Result<(), NetError> {
        let written = match &mut self.host {
            Some(host) => host.write(bytes),
            None => Err(io::ErrorKind::Unsupported.into()),
        };
        self.kept(written)
    }

    fn end(&mut self) -> Result<(), NetError> {
        let ended = match &mut self.host {
            Some(host) => host.end(),
            None => Err(io::ErrorKind::Unsupported.into()),
        };
        self.kept(ended)
    }

    fn read(&mut self, buf: &mut [u8]) -> Result<usize, NetError> {
        loop {
            let read = match &mut self.host {
                Some(host) => host.read(buf),
                None => Err(io::ErrorKind::Unsupported.into()),
            };

            match read {
                Ok(n) => return Ok(n),
                Err(err) if err.kind() == io::ErrorKind::Interrupted => continue,
                Err(err) => return self.kept(Err(err)).map(|()| 0),
            }
        }
    }
}

/// The module `app!` reads.
pub type Module<'a> = ImapMessageBodies<BodySlot<'a>>;

/// Its slot.
pub type Slot = ImapMessageBody;

/// The storage a streamed command moves message bodies to or from, one
/// method per body request; what it has no use for fails as unsupported.
pub trait BodyHost {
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
pub struct BodySink<W>(pub W);

impl<W: Write> BodyHost for BodySink<W> {
    fn write(&mut self, bytes: &[u8]) -> io::Result<()> {
        self.0.write_all(bytes)
    }
}

/// Several bodies, each into the sink `open` gives and `done` commits.
pub struct BodySinks<S, O, D> {
    /// Opens the sink of a message's body.
    pub open: O,
    /// Commits a message's body.
    pub done: D,
    /// The message whose body is being written, and its sink.
    pub current: Option<(u32, S)>,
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
pub struct BodySource<R>(pub R);

impl<R: Read> BodyHost for BodySource<R> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        self.0.read(buf)
    }
}
