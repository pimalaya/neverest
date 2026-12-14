//! # IMAP writes
//!
//! The writes whose command order matters, as io-free coroutines the
//! connection runs on its session: a move falling back to a copy then the
//! expunge of its source UIDs alone, and the delete of one message.
//!
//! Each takes what the server can do as a plan decided before any command,
//! so a server lacking what the write needs refuses it unwritten.

use anyhow::{Result, bail};
use io_free::io::Io;
use io_imap::{
    client::{ImapSession, error::ImapClientError},
    coroutine::ImapIo,
    rfc3501::{
        copy::{ImapCopyUid, ImapMessageCopyOptions, imap_message_copy},
        store::{ImapMessageStoreOptions, imap_message_store},
    },
    rfc4315::expunge_uid::imap_message_expunge_uid,
    rfc6851::r#move::{ImapMessageMoveOptions, imap_message_move},
    types::{
        flag::{Flag, StoreType},
        mailbox::Mailbox,
        response::Capability,
        sequence::SequenceSet,
    },
};

use crate::imap::client::{supports_move, supports_uid_expunge};

/// How a server moves a UID set to another mailbox.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum MovePlan {
    /// `UID MOVE` (RFC 6851, built into IMAP4rev2).
    Move,
    /// `UID COPY`, then the expunge of the source UIDs alone (RFC 6851
    /// §3.3), the server taking `UID EXPUNGE` (RFC 4315).
    CopyThenExpunge,
    /// Neither: a plain `EXPUNGE` would remove what any client marked
    /// `\Deleted`.
    Refuse,
}

/// How a server stating `capabilities` moves a UID set.
pub fn move_plan(capabilities: &[Capability<'_>]) -> MovePlan {
    if supports_move(capabilities) {
        MovePlan::Move
    } else if supports_uid_expunge(capabilities) {
        MovePlan::CopyThenExpunge
    } else {
        MovePlan::Refuse
    }
}

/// Moves `uids` of the selected mailbox to `mailbox` as `plan` says,
/// answering the `COPYUID` the server stated.
///
/// A refused plan fails before any command; a move cut after its copy is
/// finished by the next push, which finds the message there.
pub async fn imap_move_fallback<V: ImapIo>(
    io: Io<V>,
    session: &mut ImapSession,
    plan: MovePlan,
    uids: SequenceSet,
    mailbox: Mailbox<'static>,
) -> Result<Option<ImapCopyUid>> {
    let handle = session.handle;

    match plan {
        MovePlan::Refuse => bail!(
            "The IMAP server offers neither MOVE, UIDPLUS nor IMAP4rev2, so a copy \
             cannot be followed by an expunge of its source alone: move refused"
        ),
        MovePlan::Move => {
            let opts = ImapMessageMoveOptions { uid: true };
            let moved = imap_message_move(io, handle, uids, mailbox, opts);
            Ok(session.run(moved).await?)
        }
        MovePlan::CopyThenExpunge => {
            let opts = ImapMessageCopyOptions { uid: true };
            let copied = imap_message_copy(io, handle, uids.clone(), mailbox, opts);
            let copyuid = session.run(copied).await?;
            imap_expunge_alone(io, session, uids).await?;
            Ok(copyuid)
        }
    }
}

/// Deletes the message `uid` of the selected mailbox: marks it `\Deleted`,
/// then `UID EXPUNGE`s it alone (RFC 4315, built into IMAP4rev2).
///
/// A server without `uid_expunge` fails it before any flag is stored, a
/// plain `EXPUNGE` removing what any client marked `\Deleted`.
pub async fn imap_delete_message<V: ImapIo>(
    io: Io<V>,
    session: &mut ImapSession,
    uid_expunge: bool,
    mailbox: &str,
    uid: SequenceSet,
) -> Result<()> {
    if !uid_expunge {
        bail!(
            "The IMAP server offers neither UIDPLUS nor IMAP4rev2, so a single message \
             cannot be expunged without expunging every message marked \\Deleted in \
             {mailbox}: delete refused"
        );
    }

    Ok(imap_expunge_alone(io, session, uid).await?)
}

/// Marks `uids` of the selected mailbox `\Deleted`, then `UID EXPUNGE`s
/// those alone.
async fn imap_expunge_alone<V: ImapIo>(
    io: Io<V>,
    session: &mut ImapSession,
    uids: SequenceSet,
) -> Result<(), ImapClientError> {
    let handle = session.handle;
    let opts = ImapMessageStoreOptions { uid: true };
    let flags = vec![Flag::Deleted];
    let stored = imap_message_store(io, handle, uids.clone(), StoreType::Add, flags, opts);
    session.run(stored).await?;
    session
        .run(imap_message_expunge_uid(io, handle, uids))
        .await?;

    Ok(())
}

#[cfg(test)]
mod tests {
    use std::{collections::VecDeque, future::Future, num::NonZeroU32, pin::pin};

    use io_free::{
        buffer::{Handle, ReadBuffers},
        io::Io,
        pump::{Pump, PumpState},
    };
    use io_imap::{
        client::ImapSession,
        coroutine::{IMAP_TAG_LEN, Imap, ImapOutput, ImapYield},
        types::{core::Atom, mailbox::Mailbox, response::Capability, sequence::SequenceSet},
    };
    use io_net::{NetAnswer, NetOutput, NetYield};

    use crate::imap::write::{MovePlan, imap_delete_message, imap_move_fallback, move_plan};

    /// A host driven by hand, the writes kept, the tags drawn `A1`, `A2`.
    ///
    /// Each read is answered with the next canned chunk, then with the end
    /// of the stream.
    #[derive(Debug, Default)]
    struct Hand {
        reads: VecDeque<Vec<u8>>,
        written: Vec<u8>,
        tags: u64,
    }

    impl Hand {
        /// A host answering each read with the next of `reads`.
        fn new(reads: &[&str]) -> Self {
            Self {
                reads: reads.iter().map(|read| read.as_bytes().to_vec()).collect(),
                ..Default::default()
            }
        }

        /// Runs `coroutine` to completion over [`Imap`].
        fn pump<F: Future>(&mut self, coroutine: F) -> F::Output {
            let coroutine = pin!(coroutine);
            let buffers = ReadBuffers::new(1024, 64 * 1024);
            let mut pump = Pump::<Imap, _, _>::new(coroutine, buffers);

            loop {
                let (request, mut answer) = match pump.resume() {
                    PumpState::Yielded { request, answer } => (request, answer),
                    PumpState::Complete(output) => break output,
                };

                match request {
                    ImapYield::Random(len) => {
                        assert_eq!(len, IMAP_TAG_LEN, "only tags are drawn");
                        self.tags += 1;
                        answer.reply(ImapOutput::Random(Ok(self.tags.to_be_bytes().to_vec())));
                    }
                    ImapYield::Net(NetYield::Write(params)) => {
                        self.written.extend_from_slice(&params.bytes);
                        answer.reply(ImapOutput::Net(NetOutput::Write(Ok(()))));
                    }
                    ImapYield::Net(NetYield::Read(params)) => {
                        let chunk = self.reads.pop_front().unwrap_or_default();
                        let spare = answer.spare(params.handle).expect("read buffer full");
                        spare[..chunk.len()].copy_from_slice(&chunk);
                        answer.filled(params.handle, chunk.len());
                    }
                    _ => panic!("the writes ask tags, reads and writes only"),
                }
            }
        }

        /// The command lines written, CRLF dropped.
        fn lines(&self) -> Vec<String> {
            String::from_utf8_lossy(&self.written)
                .split_terminator("\r\n")
                .map(String::from)
                .collect()
        }
    }

    fn caps(atoms: &[&'static str]) -> Vec<Capability<'static>> {
        atoms
            .iter()
            .map(|atom| Capability::from(Atom::try_from(*atom).unwrap()))
            .collect()
    }

    fn uids(set: &str) -> SequenceSet {
        set.try_into().unwrap()
    }

    fn archive() -> Mailbox<'static> {
        Mailbox::try_from("Archive").unwrap()
    }

    /// A move is a `UID MOVE` where the server has one, a copy then an
    /// expunge where it takes `UID EXPUNGE` alone, refused elsewhere.
    #[test]
    fn a_move_is_planned_by_what_the_server_states() {
        assert_eq!(move_plan(&caps(&["IMAP4rev1", "MOVE"])), MovePlan::Move);
        assert_eq!(move_plan(&caps(&["IMAP4rev2"])), MovePlan::Move);
        assert_eq!(
            move_plan(&caps(&["IMAP4rev1", "UIDPLUS"])),
            MovePlan::CopyThenExpunge
        );
        assert_eq!(move_plan(&caps(&["IMAP4rev1", "IDLE"])), MovePlan::Refuse);
    }

    /// A server with MOVE gets one `UID MOVE`, nothing else.
    #[test]
    fn a_move_sends_one_uid_move() {
        let mut hand = Hand::new(&["A1 OK [COPYUID 7 2 5] moved\r\n"]);
        let mut session = ImapSession::new(Handle(0));

        let copyuid = hand
            .pump(imap_move_fallback(
                Io::<Imap>::new(),
                &mut session,
                MovePlan::Move,
                uids("2"),
                archive(),
            ))
            .unwrap()
            .expect("a COPYUID");

        assert_eq!(hand.lines(), ["A1 UID MOVE 2 Archive"]);
        assert_eq!(copyuid.uid_validity, 7);
        assert_eq!(copyuid.destination[0].start().get(), 5);
    }

    /// Without MOVE, the relocation copies, marks the source UIDs
    /// `\Deleted`, then expunges those UIDs alone, in that order.
    #[test]
    fn a_move_without_move_copies_then_expunges_its_uids_alone() {
        let mut hand = Hand::new(&[
            "A1 OK [COPYUID 7 2:3 8:9] copied\r\n",
            "* 2 FETCH (FLAGS (\\Deleted))\r\n* 3 FETCH (FLAGS (\\Deleted))\r\nA2 OK stored\r\n",
            "* 2 EXPUNGE\r\n* 2 EXPUNGE\r\nA3 OK expunged\r\n",
        ]);
        let mut session = ImapSession::new(Handle(0));

        let copyuid = hand
            .pump(imap_move_fallback(
                Io::<Imap>::new(),
                &mut session,
                MovePlan::CopyThenExpunge,
                uids("2:3"),
                archive(),
            ))
            .unwrap()
            .expect("a COPYUID");

        assert_eq!(
            hand.lines(),
            [
                "A1 UID COPY 2:3 Archive",
                "A2 UID STORE 2:3 +FLAGS (\\Deleted)",
                "A3 UID EXPUNGE 2:3",
            ]
        );
        assert_eq!(copyuid.destination[0].end().get(), 9);
    }

    /// A copy the server refuses stops the move: no source UID is marked
    /// nor expunged.
    #[test]
    fn a_refused_copy_stores_and_expunges_nothing() {
        let mut hand = Hand::new(&["A1 NO [TRYCREATE] no such mailbox\r\n"]);
        let mut session = ImapSession::new(Handle(0));

        let res = hand.pump(imap_move_fallback(
            Io::<Imap>::new(),
            &mut session,
            MovePlan::CopyThenExpunge,
            uids("2"),
            archive(),
        ));

        assert!(res.is_err());
        assert_eq!(hand.lines(), ["A1 UID COPY 2 Archive"]);
    }

    /// With neither MOVE nor `UID EXPUNGE`, the move is refused before any
    /// command.
    #[test]
    fn a_move_the_server_cannot_do_alone_is_refused_unwritten() {
        let mut hand = Hand::default();
        let mut session = ImapSession::new(Handle(0));

        let err = hand
            .pump(imap_move_fallback(
                Io::<Imap>::new(),
                &mut session,
                MovePlan::Refuse,
                uids("2"),
                archive(),
            ))
            .unwrap_err();

        assert!(err.to_string().contains("move refused"), "{err:#}");
        assert!(hand.written.is_empty());
    }

    /// A delete marks its UID `\Deleted`, then expunges that UID alone.
    #[test]
    fn a_delete_marks_then_expunges_its_uid_alone() {
        let mut hand = Hand::new(&[
            "* 4 FETCH (FLAGS (\\Deleted))\r\nA1 OK stored\r\n",
            "* 4 EXPUNGE\r\nA2 OK expunged\r\n",
        ]);
        let mut session = ImapSession::new(Handle(0));
        let uid = SequenceSet::from(NonZeroU32::new(9).unwrap());

        hand.pump(imap_delete_message(
            Io::<Imap>::new(),
            &mut session,
            true,
            "INBOX",
            uid,
        ))
        .unwrap();

        assert_eq!(
            hand.lines(),
            ["A1 UID STORE 9 +FLAGS (\\Deleted)", "A2 UID EXPUNGE 9"]
        );
    }

    /// Without `UID EXPUNGE`, a delete is refused before any flag is
    /// stored.
    #[test]
    fn a_delete_without_uid_expunge_is_refused_unwritten() {
        let mut hand = Hand::default();
        let mut session = ImapSession::new(Handle(0));

        let err = hand
            .pump(imap_delete_message(
                Io::<Imap>::new(),
                &mut session,
                false,
                "INBOX",
                uids("9"),
            ))
            .unwrap_err();

        assert!(err.to_string().contains("delete refused"), "{err:#}");
        assert!(hand.written.is_empty());
    }
}
