//! # IMAP adapter
//!
//! Thin glue over [`ImapClient`], which already wraps io_imap's high-level
//! session. The only real work is converting between the shared
//! [`crate::collection`] and [`crate::flag`] types and io_imap's wire types.

use std::{
    collections::{BTreeMap, HashSet},
    io::{self, Read, Write},
    num::NonZeroU32,
    sync::PoisonError,
};

use anyhow::{Context, Result, anyhow, bail};
use chrono::{DateTime, Utc};
use io_free::run::Run;
use io_imap::{
    client::{ImapRun, error::ImapClientError},
    rfc3501::{
        append::ImapMessageAppendOptions, copy::ImapCopyUid, search::ImapMessageSearchOptions,
        select::ImapMailboxSelectOptions, store::ImapMessageStoreOptions,
    },
    send::ImapCommandOutput,
    types::{
        core::{AString, Atom, QuotedChar, Vec1},
        flag::{Flag as ImapFlag, FlagNameAttribute, StoreType},
        mailbox::{ListMailbox, Mailbox as ImapMailbox},
        response::{Code, StatusKind},
        search::SearchKey,
        sequence::SequenceSet,
        status::{StatusDataItem, StatusDataItemName},
    },
};
use io_pim::{
    capability::PimDomain,
    sync::{
        PimSyncContent, PimSyncFetchParams, PimSyncHead, PimSyncHeld, PimSyncListed,
        PimSyncListing, PimSyncPage, PimSyncParams, PimSyncScope,
    },
};
use io_pimdir::{
    collection::PimdirScope,
    remote::{PimdirEnumerate, PimdirHead, PimdirListing},
    summary::{PimdirDerivation, mail},
};
use log::{debug, warn};

use crate::{
    client::{EnumEntry, Enumeration, Gone, Held, Listed, Renamed},
    collection::Collection,
    error::ErrorCode,
    flag::{Flag, FlagOp, IanaFlag},
    imap::{
        client::ImapClient,
        write::{MovePlan, imap_delete_message, imap_move_fallback},
    },
    pim::FetchSinks,
    sync::invitation::Refusal,
};

impl ImapClient {
    /// Lists every selectable mailbox, following each row with a STATUS to
    /// populate totals and unread counts when `with_counts`.
    pub fn list_mailboxes(&mut self, with_counts: bool) -> Result<Vec<Collection>> {
        let reference: ImapMailbox<'static> = ""
            .try_into()
            .map_err(|_| anyhow!("Invalid IMAP list reference"))?;
        let pattern: ListMailbox<'static> = "*"
            .try_into()
            .map_err(|_| anyhow!("Invalid IMAP list pattern"))?;

        let rows = data_of(
            "LIST",
            self.command(|app, s| app.imap_mailbox_list(s, reference, pattern))?,
        );

        let mut mailboxes: Vec<Collection> = rows
            .into_iter()
            .filter(is_selectable)
            .map(mailbox_from)
            .collect();

        if with_counts {
            for mailbox in &mut mailboxes {
                let mbox = parse_mailbox(&mailbox.id)?;
                let items = self.command(|app, s| {
                    app.imap_mailbox_status(
                        s,
                        mbox,
                        [StatusDataItemName::Messages, StatusDataItemName::Unseen][..].into(),
                    )
                })?;
                apply_status(mailbox, data_of("STATUS", items));
            }
        }

        Ok(mailboxes)
    }

    /// The role each mailbox states, by mailbox name: the SPECIAL-USE
    /// attributes of the `LIST` rows (RFC 6154), and `INBOX` (RFC 3501 §5.1).
    ///
    /// A check-only probe: the shared [`Collection`] stays free of protocol
    /// data.
    pub fn mailbox_roles(&mut self) -> Result<BTreeMap<String, String>> {
        let reference: ImapMailbox<'static> = ""
            .try_into()
            .map_err(|_| anyhow!("Invalid IMAP list reference"))?;
        let pattern: ListMailbox<'static> = "*"
            .try_into()
            .map_err(|_| anyhow!("Invalid IMAP list pattern"))?;

        Ok(data_of(
            "LIST",
            self.command(|app, s| app.imap_mailbox_list(s, reference, pattern))?,
        )
        .into_iter()
        .filter(is_selectable)
        .filter_map(|row| {
            let role = role_of(&row)?;
            Some((mailbox_from(row).id, role.to_owned()))
        })
        .collect())
    }

    /// Lists one page of a mailbox (pimdir SYNC §4).
    ///
    /// By io-imap's binding, [`PAGE_SIZE`] messages a page. A band from an
    /// instant that is not RFC 3339 answers [`Listed::NoHead`].
    pub fn enumerate(
        &mut self,
        mailbox: &str,
        request: &PimdirEnumerate,
        held: Held<'_>,
    ) -> Result<Listed> {
        let listing = match &request.listing {
            PimdirListing::Delta(checkpoint) => PimSyncListing::Delta(&checkpoint.0),
            PimdirListing::Round { cursor, band } => PimSyncListing::Round {
                cursor: cursor.as_ref().map(|cursor| cursor.0.as_slice()),
                band: *band,
            },
            PimdirListing::Head(PimdirHead::Delta(checkpoint)) => {
                PimSyncListing::Head(PimSyncHead::Delta(&checkpoint.0))
            }
            PimdirListing::Head(PimdirHead::Band { since }) => match instant(since) {
                Some(since) => PimSyncListing::Head(PimSyncHead::Band(since)),
                None => {
                    debug!("no band head of {mailbox} from {since}, not an RFC 3339 instant");
                    return Ok(Listed::NoHead);
                }
            },
        };

        self.validity = None;
        let listed = self.list_page(&PimSyncParams {
            domain: PimDomain::Mail,
            collection: mailbox,
            listing,
            scope: scope_of(&request.scope),
            held: PimSyncHeld {
                ids: held.handles,
                checkpoint: held.checkpoint,
                coverage: held.coverage.map(scope_of),
            },
            size: PAGE_SIZE,
        })?;

        if let PimSyncListed::Page(page) = &listed {
            let from = match &request.listing {
                PimdirListing::Delta(checkpoint) => Some(checkpoint.0.as_slice()),
                PimdirListing::Round { cursor, .. } => cursor.as_ref().map(|c| c.0.as_slice()),
                PimdirListing::Head(_) => None,
            };
            let to = page.checkpoint.as_deref().or(page.cursor.as_deref());
            if let Some(validity) = to.or(from).or(held.checkpoint).and_then(validity_of) {
                let mut listed = self.listed.lock().unwrap_or_else(PoisonError::into_inner);
                listed.insert(mailbox.to_owned(), validity);
            }
        }

        Ok(match listed {
            PimSyncListed::Page(page) => Listed::Page(page_of(page)),
            PimSyncListed::CursorRejected => Listed::CursorRejected,
            PimSyncListed::HeadRejected => Listed::HeadRejected,
            PimSyncListed::NoHead => Listed::NoHead,
            PimSyncListed::Renumbered => Listed::Rekey,
        })
    }

    /// SELECTs `mailbox` unless it is already selected, so a run of fetches on
    /// one mailbox pays a single SELECT.
    fn select_cached(&mut self, mailbox: &str) -> Result<()> {
        let selected = self.live().and_then(|session| session.selected.as_deref());
        if selected == Some(mailbox) {
            return Ok(());
        }
        let mbox = parse_mailbox(mailbox)?;
        let select = self.command(|app, s| {
            let select = app.imap_mailbox_select(s, mbox, ImapMailboxSelectOptions::default())?;
            s.selected = Some(mailbox.to_owned());
            Ok::<_, ImapClientError>(select)
        })?;
        self.validity = data_of("SELECT", select).uid_validity.map(NonZeroU32::get);
        Ok(())
    }

    /// The same before a command naming UIDs, refused when `mailbox` was
    /// renumbered since it was listed.
    ///
    /// Each UID names another message then (RFC 3501 §2.3.1.1), whose flags,
    /// body or existence are not the caller's to touch.
    fn select_listed(&mut self, mailbox: &str) -> Result<()> {
        self.select_cached(mailbox)?;

        let listed = self.listed.lock().unwrap_or_else(PoisonError::into_inner);
        match (listed.get(mailbox), self.validity) {
            (Some(listed), Some(stated)) if *listed != stated => bail!(
                "IMAP mailbox {mailbox} was renumbered since it was listed, the next run lists it \
                 again"
            ),
            _ => Ok(()),
        }
    }

    /// What names each of a UID set, read off the header fields.
    ///
    /// Never off an `ENVELOPE`, the server's own parse: a member is named one
    /// way whichever request reads it (pimdir STORAGE Annex A.1). Targeted,
    /// never a whole-mailbox `1:*` sweep.
    pub fn fetch_summaries(
        &mut self,
        mailbox: &str,
        uids: &[&str],
    ) -> Result<Vec<(String, PimdirDerivation)>> {
        if uids.is_empty() {
            return Ok(Vec::new());
        }

        self.select_listed(mailbox)?;
        let listed = self.list_page(&PimSyncParams {
            domain: PimDomain::Mail,
            collection: mailbox,
            listing: PimSyncListing::Items(uids),
            scope: PimSyncScope::default(),
            held: PimSyncHeld {
                ids: &HashSet::new(),
                checkpoint: None,
                coverage: None,
            },
            size: PAGE_SIZE,
        })?;
        let PimSyncListed::Page(page) = listed else {
            bail!("IMAP answered no page for the messages named");
        };

        let entries = page_of(page).items.into_iter();
        Ok(entries
            .filter_map(|entry| Some((entry.id, entry.meta?)))
            .collect())
    }

    /// Adds, sets, or removes `flags` on a UID set in `mailbox`.
    pub fn store_flags(
        &mut self,
        mailbox: &str,
        ids: &[&str],
        flags: &[Flag],
        op: FlagOp,
    ) -> Result<()> {
        let sequence_set = parse_uids(ids)?;
        let imap_flags: Vec<ImapFlag<'static>> = flags.iter().map(flag_from).collect();
        let kind = match op {
            FlagOp::Add => StoreType::Add,
            FlagOp::Remove => StoreType::Remove,
            FlagOp::Set => StoreType::Replace,
        };

        self.select_listed(mailbox)?;
        self.command(|app, s| {
            app.imap_message_store(
                s,
                sequence_set,
                kind,
                imap_flags,
                ImapMessageStoreOptions { uid: true },
            )
        })?;

        Ok(())
    }

    /// Adds `add` to and removes `remove` from a UID set's flags in `mailbox`.
    ///
    /// A `+FLAGS` then a `-FLAGS` store, each skipped when empty: a flag named
    /// in neither stays as the server holds it.
    pub fn update_flags(
        &mut self,
        mailbox: &str,
        ids: &[&str],
        add: &[Flag],
        remove: &[Flag],
    ) -> Result<()> {
        for (op, flags) in store_ops(add, remove) {
            self.store_flags(mailbox, ids, flags, op)?;
        }
        Ok(())
    }

    /// Streams a UID set's bodies in one batched `UID FETCH … (BODY.PEEK[])`,
    /// answering the UIDs the server answered nothing for.
    ///
    /// A `UID FETCH` ignores a UID gone (RFC 9051 §6.4.9), so a completed one
    /// leaves out exactly those. Named apart from the inner
    /// `fetch_bodies_stream` reached through `Deref`, lest it recurse.
    pub fn fetch_bodies<S: Write>(
        &mut self,
        mailbox: &str,
        ids: &[&str],
        open: impl FnMut(&str) -> io::Result<S>,
        done: impl FnMut(&str, Option<&str>, S) -> io::Result<()>,
    ) -> Result<Vec<String>> {
        let mut sinks = FetchSinks {
            open,
            done,
            current: None,
        };
        let params = PimSyncFetchParams {
            domain: PimDomain::Mail,
            collection: mailbox,
            ids,
        };
        self.select_listed(mailbox)?;
        self.fetch_into(&params, &mut sinks)
            .with_context(|| format!("Batched body fetch {mailbox} error"))
    }

    /// Leaves the connection fit for the next command after a batched body
    /// fetch failed with `err`.
    ///
    /// Kept after a tagged `NO` or `BAD`, whose answer was read whole, opened
    /// again after any other failure.
    pub fn recover(&mut self, err: &anyhow::Error) -> Result<()> {
        if keeps_session(err) {
            return Ok(());
        }

        let imap = err
            .chain()
            .find_map(|cause| cause.downcast_ref::<ImapClientError>());
        match imap.is_some_and(ImapClientError::is_connection_lost) {
            true => debug!("imap connection lost, opening it again"),
            false => debug!("imap answer left unread, opening the connection again"),
        }
        self.reconnect()
            .context("Cannot open the IMAP connection again")
    }

    /// Streams one message's raw RFC 5322 bytes into `sink` without flipping
    /// `\Seen` (BODY.PEEK[]); a UID answered with nothing is [`Gone`].
    pub fn get_message_stream(&mut self, mailbox: &str, id: &str, sink: impl Write) -> Result<()> {
        let mut sink = Some(sink);
        let mut sinks = FetchSinks {
            open: |_: &str| {
                sink.take()
                    .ok_or_else(|| io::Error::other("body sent twice"))
            },
            done: |_: &str, _: Option<&str>, _| Ok(()),
            current: None,
        };
        let params = PimSyncFetchParams {
            domain: PimDomain::Mail,
            collection: mailbox,
            ids: &[id],
        };

        self.select_listed(mailbox)?;
        match self.fetch_into(&params, &mut sinks)?.is_empty() {
            true => Ok(()),
            false => Err(anyhow::Error::new(Gone(format!("UID {id} in {mailbox}")))),
        }
    }

    /// Appends `len` octets streamed from `source` to `mailbox` with `flags`.
    ///
    /// Answers the UID from UIDPLUS `APPENDUID`, else a `UID SEARCH` on the
    /// bracketed `message_id`, `HEADER` matching substrings; `None` when
    /// neither names it, the append accepted all the same (pimdir SYNC §4).
    pub fn add_message_stream(
        &mut self,
        mailbox: &str,
        flags: &[Flag],
        source: impl Read,
        len: usize,
        message_id: Option<&str>,
    ) -> Result<Option<String>> {
        let mbox = parse_mailbox(mailbox)?;
        let imap_flags: Vec<ImapFlag<'static>> = flags.iter().map(flag_from).collect();

        let (_, appenduid) = self.append_stream(
            mbox.clone(),
            source,
            len,
            ImapMessageAppendOptions {
                flags: imap_flags,
                date: None,
                non_sync: false,
            },
        )?;

        let appended = appenduid.map(|(_, uid)| uid.to_string());
        let message_id = match append_named(appended, message_id) {
            AppendNamed::Uid(uid) => return Ok(Some(uid)),
            AppendNamed::Search(message_id) => message_id,
            AppendNamed::Unnamed => {
                debug!("append to {mailbox} answered no UID and states no Message-ID");
                return Ok(None);
            }
        };

        self.select_cached(mailbox)?;

        let criteria = Vec1::from(message_id_search(message_id)?);
        let found = self.command(|app, s| {
            app.imap_message_search(s, criteria, ImapMessageSearchOptions { uid: true })
        })?;
        let uid = highest_uid(data_of("SEARCH", found));
        if uid.is_none() {
            debug!("append to {mailbox} answered no UID and a search finds none");
        }
        Ok(uid)
    }

    /// The UID of a message of `mailbox` stating `message_id` (bare, without
    /// its angle brackets), `None` when it holds none.
    ///
    /// `HEADER` matches substrings, so the brackets keep `a@x` off `<a@x.y>`.
    pub fn find_message(&mut self, mailbox: &str, message_id: &str) -> Result<Option<String>> {
        self.select_cached(mailbox)?;

        let criteria = Vec1::from(message_id_search(message_id)?);
        let found = self.command(|app, s| {
            app.imap_message_search(s, criteria, ImapMessageSearchOptions { uid: true })
        })?;
        let uids = rows_of("SEARCH", found)?;

        Ok(uids.into_iter().min().map(|uid| uid.to_string()))
    }

    /// Moves a UID set from `from` to `to` by `UID MOVE` (RFC 6851), else by
    /// `UID COPY` and the expunge of the source UIDs alone (RFC 6851 §3.3).
    ///
    /// Answers each UID with the one `COPYUID` pairs it with (RFC 4315).
    /// Without `UID EXPUNGE` either it fails before any command; one cut
    /// after its copy is finished by the next push, which finds it there.
    pub fn move_messages(
        &mut self,
        from: &str,
        to: &str,
        ids: &[&str],
    ) -> Result<Vec<(String, String)>> {
        let target = parse_mailbox(to)?;
        let sequence_set = parse_uids(ids)?;
        let plan = self.move_plan();

        if plan != MovePlan::Refuse {
            self.select_listed(from)?;
        }
        let copyuid = self.command(|app, s| {
            app.run(|io| imap_move_fallback(io, s, plan, sequence_set, target))
        })?;
        Ok(moved_uids(copyuid.as_ref(), ids))
    }

    /// The name a mailbox `name` takes under `parent`.
    ///
    /// The two joined by the delimiter the parent's `LIST` row states; a flat
    /// namespace (no delimiter) nests nothing.
    pub fn child_mailbox(&mut self, parent: &str, name: &str) -> Result<String> {
        let reference: ImapMailbox<'static> = ""
            .try_into()
            .map_err(|_| anyhow!("Invalid IMAP list reference"))?;
        let pattern: ListMailbox<'static> = String::from(parent)
            .try_into()
            .map_err(|_| anyhow!("Invalid IMAP mailbox {parent}"))?;

        let rows = data_of(
            "LIST",
            self.command(|app, s| app.imap_mailbox_list(s, reference, pattern))?,
        );
        let Some((_, delimiter, attributes)) = rows.first() else {
            return Err(anyhow::Error::new(Refusal(format!(
                "No IMAP mailbox {parent} to create {name} under"
            ))));
        };
        if attributes.contains(&FlagNameAttribute::Noinferiors) {
            return Err(anyhow::Error::new(Refusal(format!(
                "IMAP mailbox {parent} takes no child mailbox"
            ))));
        }
        let Some(delimiter) = delimiter else {
            return Err(anyhow::Error::new(Refusal(format!(
                "The IMAP server has a flat namespace, {name} cannot go under {parent}"
            ))));
        };
        let delimiter = delimiter.inner();
        if name.contains(delimiter) {
            return Err(anyhow::Error::new(Refusal(format!(
                "A mailbox name holds no {delimiter}, the server's hierarchy delimiter"
            ))));
        }

        Ok(format!("{parent}{delimiter}{name}"))
    }

    /// Creates a mailbox.
    pub fn create_mailbox(&mut self, mailbox: &str) -> Result<()> {
        let mbox = parse_mailbox(mailbox)?;
        self.command(|app, s| app.imap_mailbox_create(s, mbox))?;
        Ok(())
    }

    /// Deletes a mailbox.
    pub fn delete_mailbox(&mut self, mailbox: &str) -> Result<()> {
        let mbox = parse_mailbox(mailbox)?;
        self.command(|app, s| app.imap_mailbox_delete(s, mbox))?;
        Ok(())
    }

    /// Every mailbox the server lists, `\Noselect` ones included, by name,
    /// with the hierarchy delimiter its row states.
    fn mailbox_tree(&mut self) -> Result<Vec<(String, Option<char>)>> {
        let reference: ImapMailbox<'static> = ""
            .try_into()
            .map_err(|_| anyhow!("Invalid IMAP list reference"))?;
        let pattern: ListMailbox<'static> = "*"
            .try_into()
            .map_err(|_| anyhow!("Invalid IMAP list pattern"))?;

        Ok(data_of(
            "LIST",
            self.command(|app, s| app.imap_mailbox_list(s, reference, pattern))?,
        )
        .into_iter()
        .map(|row| {
            let delimiter = row.1.as_ref().map(|delimiter| delimiter.inner());
            (mailbox_from(row).id, delimiter)
        })
        .collect())
    }

    /// Renames `mailbox` to `name` under its parent, its children following
    /// (RFC 9051 §6.3.6), answering what it is then (pimdir Annex B.2).
    ///
    /// One already so named, or gone where the new name stands, is success;
    /// `INBOX`, a sibling already named `name`, a name holding the delimiter
    /// and a mailbox gone with nothing in its place are refused.
    pub fn rename_named_mailbox(&mut self, mailbox: &str, name: &str) -> Result<Renamed> {
        let refused = |why: String| Err(anyhow::Error::new(Refusal(why)));

        if mailbox.eq_ignore_ascii_case("INBOX") {
            return refused(String::from("The IMAP INBOX keeps its name"));
        }
        let tree = self.mailbox_tree()?;
        let listed = |id: &str| tree.iter().find(|(listed, _)| listed == id);
        let delimiter = listed(mailbox)
            .or_else(|| tree.first())
            .and_then(|(_, delimiter)| *delimiter);
        let target = renamed_mailbox(mailbox, name, delimiter)?;
        let renamed = Renamed {
            id: target.clone(),
            name: target.clone(),
            delimiter,
        };

        match (listed(mailbox).is_some(), listed(&target).is_some()) {
            _ if target == mailbox => Ok(renamed),
            (true, true) => refused(format!("IMAP mailbox {target} already exists")),
            (false, true) => Ok(renamed),
            (false, false) => refused(format!("No IMAP mailbox {mailbox} to rename")),
            (true, false) => {
                let (from, to) = (parse_mailbox(mailbox)?, parse_mailbox(&target)?);
                self.command(|app, s| app.imap_mailbox_rename(s, from, to))?;
                Ok(renamed)
            }
        }
    }

    /// Deletes `mailbox` with its messages (pimdir Annex B.2
    /// `collection-delete`).
    ///
    /// Refused while a mailbox stands under it, a server then keeping it as a
    /// `\Noselect` container (RFC 9051 §6.3.5), half done. One already gone is
    /// success; `INBOX` is refused.
    pub fn delete_named_mailbox(&mut self, mailbox: &str) -> Result<()> {
        if mailbox.eq_ignore_ascii_case("INBOX") {
            return Err(anyhow::Error::new(Refusal(String::from(
                "The IMAP INBOX cannot be deleted",
            ))));
        }
        let tree = self.mailbox_tree()?;
        let Some((_, delimiter)) = tree.iter().find(|(listed, _)| listed == mailbox) else {
            return Ok(());
        };
        let children = children_of(&tree, mailbox, *delimiter);
        if !children.is_empty() {
            return Err(anyhow::Error::new(Refusal(format!(
                "IMAP mailbox {mailbox} holds {}: delete them first",
                children.join(", ")
            ))));
        }

        self.delete_mailbox(mailbox)
    }

    /// Deletes one message: marks it `\Deleted`, then `UID EXPUNGE`s that
    /// UID alone (RFC 4315, built into IMAP4rev2).
    ///
    /// A plain `EXPUNGE` would remove what any client marked `\Deleted`, so a
    /// server offering neither fails the push before any flag is stored.
    pub fn delete_message(&mut self, mailbox: &str, id: &str) -> Result<()> {
        let uid_expunge = self.supports_uid_expunge();
        let sequence_set = parse_uids(&[id])?;

        if uid_expunge {
            self.select_listed(mailbox)?;
        }
        self.command(|app, s| {
            app.run(|io| imap_delete_message(io, s, uid_expunge, mailbox, sequence_set))
        })
    }
}

/// Whether an IMAP completion in an error chain refused the change as it stands
/// (pimdir SYNC §4).
///
/// A `NO` naming `PARSE`, `TOOBIG` (RFC 7889), `CANNOT` or `NOPERM` (RFC 5530
/// §3) does; a bare `NO`, a `BAD` or a passing state (`OVERQUOTA`, `INUSE`,
/// `UNAVAILABLE`) cannot tell, and stays a rejection.
pub(crate) fn refuses(cause: &(dyn std::error::Error + 'static)) -> bool {
    let Some(status) = cause
        .downcast_ref::<ImapClientError>()
        .and_then(ImapClientError::status)
    else {
        return false;
    };
    if status.kind != StatusKind::No {
        return false;
    }

    match &status.code {
        Some(Code::Parse | Code::TooBig) => true,
        Some(Code::Other(code)) => [&b"CANNOT"[..], b"NOPERM", b"TOOBIG"]
            .iter()
            .any(|name| code.inner().eq_ignore_ascii_case(name)),
        _ => false,
    }
}

/// The code of an IMAP refusal in an error chain (RFC 5530 §3).
///
/// `NOPERM` is `permission-denied`, `OVERQUOTA` `quota-exceeded`.
pub(crate) fn refusal_code(cause: &(dyn std::error::Error + 'static)) -> Option<ErrorCode> {
    let status = cause.downcast_ref::<ImapClientError>()?.status()?;

    match status.code.as_ref()? {
        Code::OverQuota => Some(ErrorCode::QuotaExceeded),
        Code::Other(code) if code.inner().eq_ignore_ascii_case(b"NOPERM") => {
            Some(ErrorCode::PermissionDenied)
        }
        _ => None,
    }
}

/// The name `mailbox` takes renamed `name`, under the parent it has.
///
/// Joined by `delimiter`, at the top on a flat namespace; a blank name, or one
/// holding the delimiter, which would nest by itself, is refused.
fn renamed_mailbox(mailbox: &str, name: &str, delimiter: Option<char>) -> Result<String> {
    if name.trim().is_empty() || delimiter.is_some_and(|delimiter| name.contains(delimiter)) {
        return Err(anyhow::Error::new(Refusal(format!(
            "An IMAP mailbox name is not blank and holds no hierarchy delimiter: {name:?}"
        ))));
    }

    Ok(
        match delimiter.and_then(|delimiter| Some((delimiter, mailbox.rsplit_once(delimiter)?))) {
            Some((delimiter, (parent, _))) => format!("{parent}{delimiter}{name}"),
            None => name.to_owned(),
        },
    )
}

/// The mailboxes of `tree` standing under `mailbox`, at any depth.
fn children_of(
    tree: &[(String, Option<char>)],
    mailbox: &str,
    delimiter: Option<char>,
) -> Vec<String> {
    let Some(delimiter) = delimiter else {
        return Vec::new();
    };
    let under = format!("{mailbox}{delimiter}");
    tree.iter()
        .filter(|(id, _)| id.starts_with(&under))
        .map(|(id, _)| id.clone())
        .collect()
}

/// One IMAP LIST row (mailbox, delimiter, attributes).
type ListRow = (
    ImapMailbox<'static>,
    Option<QuotedChar>,
    Vec<FlagNameAttribute<'static>>,
);

/// Drops `\Noselect` containers (RFC 3501 §6.3.8), which cannot hold messages.
fn is_selectable(row: &ListRow) -> bool {
    !row.2.contains(&FlagNameAttribute::Noselect)
}

/// The role a LIST row states: `INBOX`, or its first SPECIAL-USE attribute
/// (RFC 6154). An attribute neverest does not know states nothing.
fn role_of(row: &ListRow) -> Option<&'static str> {
    if matches!(row.0, ImapMailbox::Inbox) {
        return Some("inbox");
    }

    row.2.iter().find_map(
        |attribute| match attribute.to_string().to_ascii_lowercase().as_str() {
            "\\sent" => Some("sent"),
            "\\drafts" => Some("drafts"),
            "\\trash" => Some("trash"),
            "\\junk" => Some("junk"),
            "\\all" => Some("all"),
            "\\archive" => Some("archive"),
            "\\flagged" => Some("flagged"),
            "\\important" => Some("important"),
            _ => None,
        },
    )
}

/// Converts one IMAP LIST row into the shared [`Collection`] shape.
fn mailbox_from(row: ListRow) -> Collection {
    let role = role_of(&row).map(String::from);
    let name = match row.0 {
        ImapMailbox::Inbox => "INBOX".to_string(),
        ImapMailbox::Other(other) => String::from_utf8_lossy(other.inner().as_ref()).into_owned(),
    };

    Collection {
        id: name.clone(),
        name,
        total: None,
        unread: None,
        role,
        takes_tasks: None,
    }
}

/// Folds a STATUS response into the matching mailbox row.
fn apply_status(mailbox: &mut Collection, items: Vec<StatusDataItem>) {
    for item in items {
        match item {
            StatusDataItem::Messages(n) => mailbox.total = Some(u64::from(n)),
            StatusDataItem::Unseen(n) => mailbox.unread = Some(u64::from(n)),
            _ => {}
        }
    }
}

/// How many UIDs one page of a round lists (pimdir SYNC §4).
///
/// Flags, size and a few header fields are under a kilobyte a message, half a
/// megabyte a response, short enough to resume cheaply.
pub(crate) const PAGE_SIZE: usize = 500;

/// The `UIDVALIDITY` io-imap's binding writes first in its checkpoints and in
/// its cursors.
fn validity_of(position: &[u8]) -> Option<u32> {
    position.first_chunk().copied().map(u32::from_le_bytes)
}

/// A pimdir scope as io-pim's dates, a bound that is no RFC 3339 instant
/// left open.
fn scope_of(scope: &PimdirScope) -> PimSyncScope {
    PimSyncScope {
        since: scope.since.as_deref().and_then(instant),
        until: scope.until.as_deref().and_then(instant),
    }
}

/// An RFC 3339 instant.
fn instant(at: &str) -> Option<DateTime<Utc>> {
    let at = DateTime::parse_from_rfc3339(at).ok()?;
    Some(at.to_utc())
}

/// A page of the binding as the engine reads it.
///
/// A header names its message the way io-pimdir names a whole one, so the same
/// message hydrated later keeps its key and summary.
fn page_of(page: PimSyncPage) -> Enumeration {
    let mut bytes = 0;
    let items = page.items.into_iter().map(|item| {
        let meta = match item.content {
            PimSyncContent::Bare => None,
            PimSyncContent::Header {
                bytes: header,
                size,
                attachment,
            } => {
                bytes += header.len() as u64;
                Some(mail::derive_meta(&header, size, attachment))
            }
        };
        let flags = item.flags.into_iter();
        EnumEntry {
            id: item.id,
            flags: flags.map(|flag| Flag::from_raw(flag.raw)).collect(),
            revision: item.revision,
            meta,
        }
    });

    Enumeration {
        items: items.collect(),
        vanished: page.gone,
        complete: page.round,
        cursor: page.cursor,
        checkpoint: page.checkpoint,
        bytes,
        narrowed: page.narrowed,
        enumerated: page.enumerated,
        truncated: page.truncated,
        errored: page.errored,
        out_of_scope: 0,
        date_narrowed: page.round && page.narrowed,
    }
}

/// The result of `command`, warning of the server's alerts and of the
/// response lines skipped, or decoded in part, for not decoding.
fn data_of<T>(command: &str, output: ImapCommandOutput<T>) -> T {
    for alert in &output.alerts {
        warn!("server sent an alert: {alert}");
    }

    let count = output.skipped.len() + output.partial.len();
    if count > 0 {
        warn!("skipped {count} unreadable line(s) of the {command} response");
    }

    output.data
}

/// The rows a listing `command` answered.
///
/// Refused when a response line was skipped or decoded in part: read short, it
/// would state removals.
fn rows_of<T>(command: &str, output: ImapCommandOutput<T>) -> Result<T> {
    for alert in &output.alerts {
        warn!("server sent an alert: {alert}");
    }

    let count = output.skipped.len() + output.partial.len();
    if count > 0 {
        bail!("IMAP {command} response holds {count} line(s) that do not decode");
    }

    Ok(output.data)
}

/// The stores a flag push sends: a `+FLAGS` of `add`, then a `-FLAGS` of
/// `remove`, each left out when empty.
///
/// Never a replace, so a flag named in neither stays as the server holds it.
fn store_ops<'f>(add: &'f [Flag], remove: &'f [Flag]) -> Vec<(FlagOp, &'f [Flag])> {
    [(FlagOp::Add, add), (FlagOp::Remove, remove)]
        .into_iter()
        .filter(|(_, flags)| !flags.is_empty())
        .collect()
}

/// What names a message an `APPEND` added.
#[derive(Debug, Eq, PartialEq)]
enum AppendNamed<'a> {
    /// The UID the server's `APPENDUID` states (RFC 4315).
    Uid(String),
    /// No UID came back: the `Message-ID` the message states, to search.
    Search(&'a str),
    /// Neither: the append is accepted with no handle (pimdir SYNC §4).
    Unnamed,
}

/// What names a message appended as `appended` (the `APPENDUID` UID, when
/// the server stated one) and stating `message_id`.
fn append_named(appended: Option<String>, message_id: Option<&str>) -> AppendNamed<'_> {
    if let Some(uid) = appended {
        return AppendNamed::Uid(uid);
    }

    match message_id.map(str::trim).filter(|id| !id.is_empty()) {
        Some(message_id) => AppendNamed::Search(message_id),
        None => AppendNamed::Unnamed,
    }
}

/// The highest of the `uids` a search for an appended message found: the
/// latest arrival stating its `Message-ID`.
fn highest_uid(uids: impl IntoIterator<Item = NonZeroU32>) -> Option<String> {
    uids.into_iter().max().map(|uid| uid.to_string())
}

/// The search naming a message by its `Message-ID` (bare, without its angle
/// brackets).
///
/// `HEADER` matches substrings, so the brackets keep `a@x` off `<a@x.y>`.
fn message_id_search(message_id: &str) -> Result<SearchKey<'static>> {
    let field =
        AString::try_from("Message-ID").map_err(|_| anyhow!("Invalid IMAP search header"))?;
    let value = AString::try_from(format!("<{message_id}>"))
        .map_err(|_| anyhow!("Invalid IMAP search Message-ID value"))?;

    Ok(SearchKey::Header(field, value))
}

/// Whether the connection serves the next command after `err` failed a
/// batched read.
///
/// Only a tagged `NO` or `BAD`, whose answer was read whole, keeps it; any
/// other failure leaves it to open again.
pub(crate) fn keeps_session(err: &anyhow::Error) -> bool {
    err.chain()
        .find_map(|cause| cause.downcast_ref::<ImapClientError>())
        .is_some_and(|err| err.status().is_some())
}

/// Maps a shared [`Flag`] to its IMAP wire counterpart: IANA flags become the
/// matching system flag, custom keywords pass through as Keyword atoms.
///
/// An IANA keyword no atom spells (`\Junk`) takes its canonical `$` form.
fn flag_from(flag: &Flag) -> ImapFlag<'static> {
    match flag.iana() {
        Some(IanaFlag::Seen) => ImapFlag::Seen,
        Some(IanaFlag::Answered) => ImapFlag::Answered,
        Some(IanaFlag::Flagged) => ImapFlag::Flagged,
        Some(IanaFlag::Draft) => ImapFlag::Draft,
        Some(IanaFlag::Deleted) => ImapFlag::Deleted,
        Some(iana) => ImapFlag::keyword(
            Atom::try_from(String::from(flag.raw()))
                .or_else(|_| Atom::try_from(String::from(Flag::from_iana(iana).raw())))
                .expect("canonical IANA keyword is a valid IMAP atom"),
        ),
        None => match Atom::try_from(String::from(flag.raw())) {
            Ok(atom) => ImapFlag::keyword(atom),
            Err(_) => ImapFlag::keyword(
                Atom::try_from(sanitise_atom(flag.raw()))
                    .expect("sanitised atom contains only atom-safe ASCII"),
            ),
        },
    }
}

/// Replaces every non-atom-safe byte with `_` so a keyword with spaces,
/// controls or `()<>{}` survives IMAP STORE.
fn sanitise_atom(raw: &str) -> String {
    raw.chars()
        .map(|c| {
            if c.is_ascii()
                && !c.is_control()
                && !matches!(
                    c,
                    ' ' | '(' | ')' | '{' | '%' | '*' | '"' | '\\' | ']' | '\x7f'
                )
            {
                c
            } else {
                '_'
            }
        })
        .collect()
}

/// Parses a shared mailbox name into an IMAP Mailbox token.
fn parse_mailbox(name: &str) -> Result<ImapMailbox<'static>> {
    String::from(name)
        .try_into()
        .map_err(|_| anyhow!("Invalid IMAP mailbox {name}"))
}

/// The `(source, destination)` pairs a `COPYUID` code states for the UIDs
/// `ids` a move named (RFC 4315), as text.
///
/// Empty without a code, or for one naming more UIDs than the move did.
fn moved_uids(copyuid: Option<&ImapCopyUid>, ids: &[&str]) -> Vec<(String, String)> {
    let Some(copyuid) = copyuid else {
        return Vec::new();
    };
    if copyuid.count() > ids.len() as u64 {
        return Vec::new();
    }
    copyuid
        .pairs()
        .map(|(source, destination)| (source.to_string(), destination.to_string()))
        .filter(|(source, _)| ids.contains(&source.as_str()))
        .collect()
}

/// Parses stringified UIDs into an IMAP [`SequenceSet`].
fn parse_uids(ids: &[&str]) -> Result<SequenceSet> {
    if ids.is_empty() {
        bail!("Empty UID set");
    }

    let uids: Vec<NonZeroU32> = ids
        .iter()
        .map(|s| {
            s.parse::<NonZeroU32>()
                .map_err(|_| anyhow!("Invalid message UID {s}"))
        })
        .collect::<Result<_>>()?;

    SequenceSet::try_from(uids).map_err(|_| anyhow!("Invalid UID set"))
}

#[cfg(test)]
mod tests {
    use std::{collections::VecDeque, future::Future, io, pin::pin};

    use anyhow::Error;
    use io_free::{
        buffer::{Handle, ReadBuffers},
        io::Io,
        pump::{Pump, PumpState},
    };
    use io_imap::{
        coroutine::{IMAP_TAG_LEN, Imap, ImapOutput, ImapYield},
        rfc3501::{
            append::imap_message_append, search::imap_message_search, store::imap_message_store,
        },
        types::secret::Secret,
    };
    use io_net::{NetAnswer, NetOutput, NetYield};
    use io_pim::{mail::flag::PimFlag, sync::PimSyncItem};
    use io_pimdir::summary::PimdirSummary;

    use crate::{
        error::{Failure, refusal},
        imap::backend::*,
        kind::mail::vectors::VECTORS,
    };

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
                    _ => panic!("the commands ask tags, reads and writes only"),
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

    /// The error a `UID STORE` fails with, the server answering `reads`.
    fn store_error(reads: &[&str]) -> ImapClientError {
        let mut hand = Hand::new(reads);
        let set = SequenceSet::try_from("7").unwrap();
        let opts = ImapMessageStoreOptions { uid: true };
        let flags = vec![ImapFlag::Seen];
        let store = imap_message_store(
            Io::<Imap>::new(),
            Handle(0),
            set,
            StoreType::Add,
            flags,
            opts,
        );

        ImapClientError::from(hand.pump(store).unwrap_err())
    }

    /// The error an `APPEND` fails with, the server answering `completion`
    /// in place of the continuation.
    fn append_error(completion: &str) -> ImapClientError {
        let mut hand = Hand::new(&[&format!("A1 {completion}\r\n")]);
        let mailbox = ImapMailbox::try_from("INBOX").unwrap();
        let opts = ImapMessageAppendOptions {
            flags: Vec::new(),
            date: None,
            non_sync: false,
        };
        let message = b"Message-ID: <b@x>\r\n\r\nhi\r\n";
        let append = imap_message_append(Io::<Imap>::new(), Handle(0), mailbox, message, opts);

        ImapClientError::from(hand.pump(append).unwrap_err())
    }

    /// The errors a flag push and an append fail with, the server answering
    /// each `completion`, as the client hands them on.
    fn refused_writes(completion: &str) -> [Error; 2] {
        let store = store_error(&[&format!("A1 {completion}\r\n")]);
        [Error::new(store), Error::new(append_error(completion))]
    }

    /// The command line `criteria` searches by, as `UID SEARCH` writes it.
    fn search_line(criteria: Vec1<SearchKey<'static>>) -> String {
        let mut hand = Hand::new(&["* SEARCH\r\nA1 OK done\r\n"]);
        let opts = ImapMessageSearchOptions { uid: true };
        hand.pump(imap_message_search(
            Io::<Imap>::new(),
            Handle(0),
            criteria,
            opts,
        ))
        .unwrap();

        hand.lines().remove(0)
    }

    /// A move answers each UID it named with the one `COPYUID` pairs it
    /// with, none without a code or for one naming more than it moved.
    #[test]
    fn a_move_answers_the_uids_its_copyuid_states() {
        let uid = |n: u32| NonZeroU32::new(n).unwrap();
        let code = |source, destination| ImapCopyUid {
            uid_validity: 7,
            source: Vec::from([source]),
            destination: Vec::from([destination]),
        };

        let one = code(uid(2)..=uid(2), uid(5)..=uid(5));
        assert_eq!(
            moved_uids(Some(&one), &["2"]),
            [(String::from("2"), String::from("5"))]
        );
        let two = code(uid(2)..=uid(3), uid(8)..=uid(9));
        assert_eq!(
            moved_uids(Some(&two), &["2", "3"]),
            [
                (String::from("2"), String::from("8")),
                (String::from("3"), String::from("9"))
            ]
        );
        assert!(moved_uids(Some(&two), &["2"]).is_empty());
        assert!(moved_uids(None, &["2"]).is_empty());
    }

    /// An IANA keyword spelled with a backslash, which no atom holds, is
    /// pushed in its canonical form rather than aborting the push.
    #[test]
    fn an_iana_keyword_no_atom_spells_takes_its_canonical_form() {
        let wire = |raw: &str| flag_from(&Flag::from_raw(raw)).to_string();

        assert_eq!(wire("\\Junk"), "$Junk");
        assert_eq!(wire("\\Important"), "$Important");
        assert_eq!(wire("\\Forwarded"), "$Forwarded");
        assert_eq!(wire("Junk"), "Junk");
        assert_eq!(wire("$NotJunk"), "$NotJunk");
    }

    #[test]
    fn a_renamed_mailbox_keeps_its_parent() {
        assert_eq!(
            renamed_mailbox("Projects/2025", "2026", Some('/')).unwrap(),
            "Projects/2026"
        );
        assert_eq!(renamed_mailbox("Old", "New", Some('.')).unwrap(), "New");
        assert_eq!(renamed_mailbox("A.B", "C", None).unwrap(), "C");
        assert!(renamed_mailbox("Old", "A/B", Some('/')).is_err());
        assert!(renamed_mailbox("Old", " ", Some('/')).is_err());
    }

    #[test]
    fn the_mailboxes_under_one_are_found_at_any_depth() {
        let tree = [
            ("A".to_string(), Some('/')),
            ("A/B".to_string(), Some('/')),
            ("A/B/C".to_string(), Some('/')),
            ("AB".to_string(), Some('/')),
        ];

        assert_eq!(children_of(&tree, "A", Some('/')), ["A/B", "A/B/C"]);
        assert!(children_of(&tree, "AB", Some('/')).is_empty());
        assert!(children_of(&tree, "A", None).is_empty());
    }

    fn row(name: &str, attributes: &[&str]) -> ListRow {
        let mailbox: ImapMailbox<'static> = name.to_owned().try_into().unwrap();
        let attributes = attributes
            .iter()
            .map(|attribute| {
                FlagNameAttribute::from(Atom::try_from(attribute.to_string()).unwrap())
            })
            .collect();
        (mailbox, None, attributes)
    }

    #[test]
    fn a_list_row_states_its_role_by_its_attributes_never_its_name() {
        assert_eq!(role_of(&row("INBOX", &[])), Some("inbox"));
        assert_eq!(role_of(&row("inbox", &[])), Some("inbox"));
        assert_eq!(
            role_of(&row("[Gmail]/Bin", &["HasNoChildren", "Trash"])),
            Some("trash")
        );
        assert_eq!(role_of(&row("[Gmail]/All Mail", &["All"])), Some("all"));
        assert_eq!(role_of(&row("Sent Items", &["SENT"])), Some("sent"));
        assert_eq!(role_of(&row("Drafts", &["Drafts"])), Some("drafts"));
        assert_eq!(role_of(&row("Spam", &["Junk"])), Some("junk"));
        assert_eq!(role_of(&row("Archives", &["Archive"])), Some("archive"));
        assert_eq!(role_of(&row("Sent", &[])), None);
        assert_eq!(
            role_of(&row("Important", &["Important"])),
            Some("important")
        );
        assert_eq!(role_of(&row("Starred", &["Flagged"])), Some("flagged"));
        assert_eq!(role_of(&row("Lists", &["Subscribed"])), None);
    }

    /// A message the binding listed with its header.
    fn listed(uid: u32, size: u64, header: impl AsRef<[u8]>) -> PimSyncItem {
        PimSyncItem {
            id: uid.to_string(),
            flags: vec![PimFlag::from_raw(String::from("\\Seen"))],
            revision: None,
            content: PimSyncContent::Header {
                bytes: header.as_ref().to_vec(),
                size: Some(size),
                attachment: None,
            },
        }
    }

    /// The entries of `items`, with the octets of meta they carried.
    fn entries(items: Vec<PimSyncItem>) -> (Vec<EnumEntry>, u64) {
        let page = page_of(PimSyncPage {
            items,
            ..Default::default()
        });
        (page.items, page.bytes)
    }

    fn summary(derivation: &PimdirDerivation) -> &mail::PimdirMailSummary {
        match derivation.summary.as_ref() {
            Some(PimdirSummary::Mail(summary)) => summary,
            other => panic!("expected a mail summary, got {other:?}"),
        }
    }

    /// A listed message is named off its header fields, as its body would name
    /// it.
    ///
    /// The `Date` header (never the arrival), the size the server states, and
    /// the attachment mark from the top-level `Content-Type`, no
    /// `BODYSTRUCTURE`.
    #[test]
    fn a_listed_message_is_named_by_its_header_fields() {
        let mixed = "Message-ID: <a@example.org>\r\n\
                     Date: Wed, 01 Jan 2020 10:00:00 +0100\r\n\
                     From: Alice <alice@example.org>\r\n\
                     Subject: Report\r\n\
                     Content-Type: multipart/mixed; boundary=x\r\n\r\n";
        let plain = "Message-ID: <b@example.org>\r\nContent-Type: text/plain\r\n\r\n";
        let held = PimSyncItem {
            content: PimSyncContent::Bare,
            ..listed(44, 1, "")
        };
        let items = vec![listed(42, 9_000, mixed), listed(43, 10, plain), held];
        let (entries, read) = entries(items);

        let octets = (mixed.len() + plain.len()) as u64;
        assert_eq!(read, octets, "the header octets are counted");
        assert_eq!(entries[0].id, "42");
        assert!(entries[0].flags.contains(&Flag::from_iana(IanaFlag::Seen)));
        assert!(entries[2].meta.is_none(), "a bound message reads no meta");
        let meta = entries[0].meta.as_ref().unwrap();
        assert_eq!(meta.link_id.as_str(), "a@example.org");
        let named = summary(meta);
        assert_eq!(named.date.as_deref(), Some("2020-01-01T09:00:00Z"));
        assert_eq!(meta.sort_key.as_str(), "2020-01-01T09:00:00Z");
        assert_eq!(named.size, Some(9_000));
        assert_eq!(named.attachment, Some(true));
        assert_eq!(named.sender.as_deref(), Some("alice@example.org"));

        let named = summary(entries[1].meta.as_ref().unwrap());
        assert_eq!(named.attachment, Some(false));
        assert_eq!(named.date, None, "no Date header, no date");
    }

    /// A write the server refuses is coded by its response code, `NOPERM`
    /// or `OVERQUOTA` (RFC 5530 §3), any other left uncoded.
    #[test]
    fn a_refused_write_is_coded_by_its_response_code() {
        let cases = [
            ("NO [NOPERM] denied", Some(ErrorCode::PermissionDenied)),
            ("NO [OVERQUOTA] full", Some(ErrorCode::QuotaExceeded)),
            ("NO [CANNOT] refused", None),
        ];

        for (completion, code) in cases {
            for err in refused_writes(completion) {
                assert_eq!(Failure::of(&err).code, code, "{completion}: {err:#}");
            }
        }
    }

    /// A write refused as it stands is refused for good, one that may land not.
    ///
    /// A `NO` naming a rule the change breaks (`CANNOT`, `PARSE`, `NOPERM`) is
    /// refused; a quota or passing state, a bare `NO` and a `BAD` stay
    /// rejected.
    #[test]
    fn a_write_refused_as_it_stands_is_told_from_one_that_may_land() {
        let cases = [
            ("NO [CANNOT] Cannot store that", true),
            ("NO [PARSE] Unparseable message", true),
            ("NO [NOPERM] denied", true),
            ("NO [OVERQUOTA] full", false),
            ("NO [INUSE] busy", false),
            ("NO [UNAVAILABLE] down", false),
            ("NO failed", false),
            ("BAD [CANNOT] malformed", false),
        ];

        for (completion, refused) in cases {
            for err in refused_writes(completion) {
                let reason = refusal(&err);
                assert_eq!(reason.is_some(), refused, "{completion}: {err:#}");
                if let Some(reason) = reason {
                    assert!(reason.contains(&completion[completion.find(']').unwrap() + 2..]));
                }
            }
        }
    }

    /// A message is searched by its own bracketed `Message-ID`, never by
    /// one holding it, which `HEADER` would match as a substring.
    #[test]
    fn a_message_is_searched_by_its_whole_bracketed_message_id() {
        let criteria = Vec1::from(message_id_search("b@x").unwrap());

        assert_eq!(
            search_line(criteria),
            "A1 UID SEARCH HEADER Message-ID <b@x>"
        );
    }

    /// An append answered with no `APPENDUID` and stating no `Message-ID`
    /// is accepted with no handle, nothing searched.
    ///
    /// One answered with its UID is named by it, nothing searched either.
    #[test]
    fn an_append_answered_no_uid_is_accepted_with_no_handle() {
        assert_eq!(append_named(None, None), AppendNamed::Unnamed);
        assert_eq!(append_named(None, Some("  ")), AppendNamed::Unnamed);
        assert_eq!(
            append_named(Some(String::from("8")), Some("new@x")),
            AppendNamed::Uid(String::from("8"))
        );
    }

    /// An append to a server with no UIDPLUS is named by a search on its
    /// `Message-ID`, the highest UID found kept: the latest arrival.
    #[test]
    fn an_append_to_a_server_without_uidplus_is_found_by_its_message_id() {
        assert_eq!(
            append_named(None, Some(" new@x ")),
            AppendNamed::Search("new@x")
        );
        let found = [3, 8, 5].map(|uid| NonZeroU32::new(uid).unwrap());
        assert_eq!(highest_uid(found).as_deref(), Some("8"));
        assert_eq!(highest_uid([]), None);
    }

    /// A row of a listing that does not decode is no message gone: the page
    /// fails, where one read without the row would state it removed.
    #[test]
    fn a_listing_row_that_does_not_decode_fails_the_page() {
        let output = |skipped: Vec<Secret<Box<[u8]>>>| ImapCommandOutput {
            data: vec![7],
            alerts: Vec::new(),
            skipped,
            partial: Vec::new(),
        };
        let row: Box<[u8]> = Box::from(&b"* 2 FETCH (UID 8 FLAGS (a]b))"[..]);

        assert_eq!(rows_of("FETCH", output(Vec::new())).unwrap(), [7]);
        let err = rows_of("FETCH", output(vec![Secret::new(row)])).unwrap_err();
        assert!(err.to_string().contains("do not decode"), "{err:#}");
    }

    /// A message read at the `Meta` tier is named as its body would name it
    /// (pimdir STORAGE Annex A.1, vectors/summaries.json).
    ///
    /// Off its header fields, never an `ENVELOPE`: a commented `Message-ID`, a
    /// folded `Subject` and a word in an undecodable charset among them.
    #[test]
    fn a_message_fetched_alone_is_keyed_as_the_vectors_state() {
        for (uid, vector) in (1..).zip(&VECTORS) {
            let (entries, _) = entries(vec![listed(uid, 100, vector.header())]);
            vector.assert_named(entries[0].meta.as_ref().unwrap());
        }
    }

    /// A flag push names only what it changes (pimdir SYNC §4).
    ///
    /// A `+FLAGS` then a `-FLAGS`, never a replace, so a flag another client
    /// added after the listing survives.
    #[test]
    fn a_flag_the_server_added_after_the_listing_survives_a_push() {
        let seen = [Flag::from_iana(IanaFlag::Seen)];
        let flagged = [Flag::from_iana(IanaFlag::Flagged)];

        let ops = store_ops(&[], &flagged);
        assert!(matches!(ops[..], [(FlagOp::Remove, flags)] if flags == flagged));
        let ops = store_ops(&seen, &flagged);
        assert!(matches!(
            ops[..],
            [(FlagOp::Add, add), (FlagOp::Remove, remove)] if add == seen && remove == flagged
        ));
        assert!(store_ops(&[], &[]).is_empty());
    }

    /// A batched read the server refused was answered whole: its connection
    /// serves the next read, one by one.
    ///
    /// One lost, or failing with the answer left unread (its storage
    /// failing), opens again.
    #[test]
    fn a_refused_batch_keeps_its_connection_and_a_broken_one_opens_again() {
        let batch = |err: Error| err.context("Batched body fetch INBOX error");
        let refused = batch(Error::new(store_error(&["A1 NO [UNAVAILABLE] busy\r\n"])));
        let lost = batch(Error::new(store_error(&[])));
        let unread = batch(Error::new(io::Error::other("a body written twice")));

        assert!(keeps_session(&refused), "{refused:#}");
        assert!(!keeps_session(&lost), "{lost:#}");
        assert!(!keeps_session(&unread), "{unread:#}");
    }
}
