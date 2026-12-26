//! # Bindings
//!
//! What the connectors running an io-pim binding share: the module writing
//! the bodies of a fetch into the storage a host lends it for one command,
//! so no body is held whole, and the error a binding failed with, read back
//! as its library's own.
//!
//! A failure of the storage fails the command's request; the slot keeps the
//! first one, which the host returns in place of the command's error.

use std::{
    error::Error as StdError,
    io::{self, Write},
};

use anyhow::{Error, anyhow};
use io_pim::{
    error::{PimError, PimErrorCode, Result as PimResult},
    sync::{PimSyncBodies, PimSyncBody, PimSyncBodySink},
};

/// The storage the bodies of one fetch go to.
pub trait FetchSink {
    /// The body of `id` begins.
    fn start(&mut self, id: String) -> io::Result<()>;

    /// Octets of the body begun.
    fn write(&mut self, bytes: &[u8]) -> io::Result<()>;

    /// The body begun ended, at `revision`.
    fn end(&mut self, revision: Option<String>) -> io::Result<()>;
}

/// The storage lent to the fetch running, and its first failure.
#[derive(Default)]
pub struct FetchSlot<'a> {
    /// The storage, `None` outside a fetch.
    pub sink: Option<&'a mut dyn FetchSink>,
    /// The first failure of the storage.
    pub failed: Option<io::Error>,
}

impl FetchSlot<'_> {
    /// Runs `f` on the storage lent, keeping its failure.
    fn on(&mut self, f: impl FnOnce(&mut dyn FetchSink) -> io::Result<()>) -> PimResult<()> {
        let done = match &mut self.sink {
            Some(sink) => f(&mut **sink),
            None => Err(io::ErrorKind::Unsupported.into()),
        };
        let lift = |err| PimError::new(PimErrorCode::Backend, err);
        kept(done, &mut self.failed, lift)
    }
}

impl PimSyncBodySink for FetchSlot<'_> {
    fn start(&mut self, id: String) -> PimResult<()> {
        self.on(|sink| sink.start(id))
    }

    fn write(&mut self, bytes: &[u8]) -> PimResult<()> {
        self.on(|sink| sink.write(bytes))
    }

    fn end(&mut self, revision: Option<String>) -> PimResult<()> {
        self.on(|sink| sink.end(revision))
    }
}

/// The module `app!` reads.
pub type Module<'a> = PimSyncBodies<FetchSlot<'a>>;

/// Its slot.
pub type Slot = PimSyncBody;

/// Several bodies, each into the sink `open` gives and `done` commits.
pub struct FetchSinks<S, O, D> {
    /// Opens the sink of a body.
    pub open: O,
    /// Commits a body.
    pub done: D,
    /// The item whose body is being written, and its sink.
    pub current: Option<(String, S)>,
}

impl<S, O, D> FetchSink for FetchSinks<S, O, D>
where
    S: Write,
    O: FnMut(&str) -> io::Result<S>,
    D: FnMut(&str, Option<&str>, S) -> io::Result<()>,
{
    fn start(&mut self, id: String) -> io::Result<()> {
        let sink = (self.open)(&id)?;
        self.current = Some((id, sink));
        Ok(())
    }

    fn write(&mut self, bytes: &[u8]) -> io::Result<()> {
        match &mut self.current {
            Some((_, sink)) => sink.write_all(bytes),
            None => Err(io::Error::other("body octets outside a body")),
        }
    }

    fn end(&mut self, revision: Option<String>) -> io::Result<()> {
        match self.current.take() {
            Some((id, sink)) => (self.done)(&id, revision.as_deref(), sink),
            None => Err(io::Error::other("body end outside a body")),
        }
    }
}

/// Keeps `done`'s failure in `failed` when it is the first, `lift` telling
/// the command of it.
pub fn kept<T, E>(
    done: io::Result<T>,
    failed: &mut Option<io::Error>,
    lift: impl FnOnce(io::Error) -> E,
) -> Result<T, E> {
    done.map_err(|err| {
        let told = lift(io::Error::new(err.kind(), "body storage failed"));
        failed.get_or_insert(err);
        told
    })
}

/// The error a binding failed with: its library's own `E`, which the
/// connector and the push read back, else the text of the binding.
pub fn error_of<E: StdError + Send + Sync + 'static>(err: PimError) -> Error {
    let PimError {
        text,
        sources,
        origin,
        ..
    } = err;

    match origin.map(|origin| origin.downcast::<E>()) {
        Some(Ok(err)) => Error::new(*err),
        _ => {
            let causes = sources.into_iter().rev().map(Error::msg);
            let cause = causes.reduce(|cause, err| Error::context(cause, err.to_string()));
            match cause {
                Some(cause) => cause.context(text),
                None => anyhow!(text),
            }
        }
    }
}
