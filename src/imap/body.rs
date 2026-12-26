//! # Appended message
//!
//! The module reading the message of a streamed `APPEND` from the source the
//! host lends it.

use std::io::{self, Read};

use io_imap::body::{ImapMessageBodies, ImapMessageBody, ImapMessageBodySink};
use io_net::NetError;

use crate::pim::kept;

/// The source lent to the `APPEND` running, and its first failure.
#[derive(Default)]
pub struct AppendSlot<'a> {
    /// The message, `None` outside an `APPEND`.
    pub source: Option<&'a mut dyn Read>,
    /// The first failure of the source.
    pub failed: Option<io::Error>,
}

impl AppendSlot<'_> {
    /// Refuses a body handed over: the sync's module takes those.
    fn refuse(&mut self) -> Result<(), NetError> {
        let refused = Err(io::ErrorKind::Unsupported.into());
        kept(refused, &mut self.failed, NetError::failed)
    }
}

impl ImapMessageBodySink for AppendSlot<'_> {
    fn start(&mut self, _: u32) -> Result<(), NetError> {
        self.refuse()
    }

    fn write(&mut self, _: &[u8]) -> Result<(), NetError> {
        self.refuse()
    }

    fn end(&mut self) -> Result<(), NetError> {
        self.refuse()
    }

    fn read(&mut self, buf: &mut [u8]) -> Result<usize, NetError> {
        loop {
            let read = match &mut self.source {
                Some(source) => source.read(buf),
                None => Err(io::ErrorKind::Unsupported.into()),
            };

            match read {
                Err(err) if err.kind() == io::ErrorKind::Interrupted => continue,
                read => return kept(read, &mut self.failed, NetError::failed),
            }
        }
    }
}

/// The module `app!` reads.
pub type Module<'a> = ImapMessageBodies<AppendSlot<'a>>;

/// Its slot.
pub type Slot = ImapMessageBody;
