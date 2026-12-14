//! # IMAP adapter
//!
//! Thin glue over [`ImapClient`], which already wraps io_imap's high-level
//! session. The only real work is converting between the shared
//! [`crate::collection`] and [`crate::flag`] types and io_imap's wire types.

use std::{
    collections::{BTreeMap, BTreeSet},
    io::{Read, Write},
    num::NonZeroU32,
    ops::RangeInclusive,
};

use anyhow::{Context, Result, anyhow, bail};
use chrono::DateTime;
use io_free::run::Run;
use io_imap::{
    client::{ImapRun, error::ImapClientError},
    rfc3501::{
        append::ImapMessageAppendOptions,
        copy::ImapCopyUid,
        fetch::ImapMessageFetchOptions,
        search::ImapMessageSearchOptions,
        select::{ImapMailboxSelectData, ImapMailboxSelectOptions},
        store::ImapMessageStoreOptions,
    },
    send::ImapCommandOutput,
    types::{
        core::{AString, Atom, QuotedChar, Vec1},
        datetime::NaiveDate as ImapDate,
        fetch::{MacroOrMessageDataItemNames, MessageDataItem, MessageDataItemName, Section},
        flag::{Flag as ImapFlag, FlagFetch, FlagNameAttribute, StoreType},
        mailbox::{ListMailbox, Mailbox as ImapMailbox},
        response::{Code, StatusKind},
        search::SearchKey,
        sequence::SequenceSet,
        status::{StatusDataItem, StatusDataItemName},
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
        client::{ImapClient, RoundUids},
        write::{MovePlan, imap_delete_message, imap_move_fallback},
    },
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
    /// A delta is a QRESYNC `SELECT` from the checkpoint, else a round's first
    /// page; a round lists newest first, [`PAGE_SIZE`] UIDs a page. A
    /// `UIDVALIDITY` the store did not bind under answers [`Listed::Rekey`].
    pub fn enumerate(
        &mut self,
        mailbox: &str,
        request: &PimdirEnumerate,
        held: Held<'_>,
    ) -> Result<Listed> {
        match &request.listing {
            PimdirListing::Head(PimdirHead::Delta(checkpoint)) => {
                self.delta_head(mailbox, &checkpoint.0, &held)
            }
            PimdirListing::Head(PimdirHead::Band { since }) => {
                self.band_head(mailbox, since, &held)
            }
            PimdirListing::Delta(checkpoint) => {
                self.delta_page(mailbox, &checkpoint.0, &request.scope, &held)
            }
            PimdirListing::Round { cursor, band } => self.round_page(
                mailbox,
                cursor.as_ref().map(|cursor| cursor.0.as_slice()),
                *band,
                &request.scope,
                &held,
            ),
        }
    }

    /// What changed since `checkpoint`, or a round's first page when the
    /// server cannot say; a rekey when the `UIDVALIDITY` moved.
    fn delta_page(
        &mut self,
        mailbox: &str,
        checkpoint: &[u8],
        scope: &PimdirScope,
        held: &Held<'_>,
    ) -> Result<Listed> {
        let Some(position) = qresync_position(checkpoint, self.supports_qresync()) else {
            return self.round_page(mailbox, None, false, scope, held);
        };
        match self.qresync_delta(mailbox, position, held)? {
            Some(page) => Ok(Listed::Page(page)),
            None => {
                debug!("UIDVALIDITY of {mailbox} moved, naming a rekey");
                Ok(Listed::Rekey)
            }
        }
    }

    /// The delta head of an open round: what changed since `checkpoint`,
    /// answered as a delta and never as a round (pimdir SYNC §4).
    ///
    /// A server without QRESYNC, or a checkpoint with no modseq to list
    /// from, lists none. A checkpoint whose `UIDVALIDITY` moved names a
    /// rekey, as a delta meeting it does (pimdir SYNC §4).
    fn delta_head(&mut self, mailbox: &str, checkpoint: &[u8], held: &Held<'_>) -> Result<Listed> {
        let Some(position) = qresync_position(checkpoint, self.supports_qresync()) else {
            return Ok(Listed::NoHead);
        };
        match self.qresync_delta(mailbox, position, held)? {
            Some(page) => Ok(Listed::Page(page)),
            None => {
                debug!("UIDVALIDITY of {mailbox} moved under the round, naming a rekey");
                Ok(Listed::Rekey)
            }
        }
    }

    /// The QRESYNC delta from `(UIDVALIDITY, modseq)`, `None` when the
    /// `UIDVALIDITY` moved.
    ///
    /// It answers the messages changed, the meta of the ones the store does not
    /// bind (all of them under a head's newer `UIDVALIDITY`), the UIDs vanished
    /// and the server's checkpoint now.
    fn qresync_delta(
        &mut self,
        mailbox: &str,
        (validity, modseq): (NonZeroU32, u64),
        held: &Held<'_>,
    ) -> Result<Option<Enumeration>> {
        let mbox = parse_mailbox(mailbox)?;
        let data = data_of("SELECT", self.select_delta(mbox, validity, modseq)?);
        self.mark_selected(mailbox);
        if delta_moved(data.uid_validity, validity) {
            return Ok(None);
        }
        let uid_validity = validity.get();
        let highest_mod_seq = data.highest_mod_seq.unwrap_or(modseq);

        let changed: Vec<Spine> = data
            .changed
            .iter()
            .filter_map(|fetch| spine(&fetch.items.clone().into_inner()))
            .collect();
        let vanished = held_vanished(&data.vanished_earlier, held);

        let trusted = trusts(held, uid_validity);
        let unheld: Vec<u32> = changed
            .iter()
            .filter(|row| !(trusted && held.holds(&row.uid.to_string())))
            .map(|row| row.uid)
            .collect();
        let (metas, bytes) = self.fetch_metas(&unheld)?;
        let items = entries(changed, metas);

        let mut page = Enumeration::delta(
            items,
            vanished,
            encode_checkpoint(uid_validity, highest_mod_seq),
        );
        page.bytes = bytes;
        Ok(Some(page))
    }

    /// The band head of an open round (pimdir SYNC §4).
    ///
    /// Every message `UID SEARCH SINCE` dates from `since` less two days, read
    /// as a page reads it, stating no removal nor checkpoint; a message moved
    /// in waits for the last page. An instant it cannot read lists none.
    fn band_head(&mut self, mailbox: &str, since: &str, held: &Held<'_>) -> Result<Listed> {
        let Some(day) = imap_day(since, -2) else {
            debug!("no band head of {mailbox} from {since}, not an RFC 3339 instant");
            return Ok(Listed::NoHead);
        };

        let mbox = parse_mailbox(mailbox)?;
        let select = data_of(
            "SELECT",
            self.command(|app, s| {
                app.imap_mailbox_select(s, mbox, ImapMailboxSelectOptions::default())
            })?,
        );
        self.mark_selected(mailbox);
        let uid_validity = select.uid_validity.map(|v| v.get()).unwrap_or(0);
        if renumbered(held, uid_validity) {
            debug!("UIDVALIDITY of {mailbox} moved under the round, naming a rekey");
            return Ok(Listed::Rekey);
        }

        let uids: Vec<u32> = if states_empty(&select) {
            Vec::new()
        } else {
            let found = self.command(|app, s| {
                app.imap_message_search(
                    s,
                    Vec1::from(SearchKey::Since(day)),
                    ImapMessageSearchOptions { uid: true },
                )
            })?;
            rows_of("SEARCH", found)?
                .into_iter()
                .map(NonZeroU32::get)
                .collect()
        };

        let (items, bytes) = self.list_uids(&uids, uid_validity, held)?;
        Ok(Listed::Page(Enumeration {
            items,
            bytes,
            ..Default::default()
        }))
    }

    /// One page of a round over `scope`, from its start or from `cursor`.
    ///
    /// `EXISTS` may be left out, so only `EXISTS 0` states it empty. A cursor
    /// under an old `UIDVALIDITY` restarts the round; the last page lists again
    /// the arrivals above its top UID, every UID if narrowed.
    fn round_page(
        &mut self,
        mailbox: &str,
        cursor: Option<&[u8]>,
        band: bool,
        scope: &PimdirScope,
        held: &Held<'_>,
    ) -> Result<Listed> {
        let cursor = match cursor {
            None => None,
            Some(bytes) => match decode_cursor(bytes) {
                Some(cursor) => Some(cursor),
                None => return Ok(Listed::CursorRejected),
            },
        };

        let mbox = parse_mailbox(mailbox)?;
        let select = data_of(
            "SELECT",
            self.command(|app, s| {
                app.imap_mailbox_select(s, mbox, ImapMailboxSelectOptions::default())
            })?,
        );
        self.mark_selected(mailbox);
        let uid_validity = select.uid_validity.map(|v| v.get()).unwrap_or(0);
        let highest_mod_seq = select.highest_mod_seq.unwrap_or(0);
        let empty = states_empty(&select);

        let cursor = match round_start(cursor, held, uid_validity) {
            RoundStart::From(cursor) => cursor,
            RoundStart::Rekey => {
                debug!("UIDVALIDITY of {mailbox} moved, naming a rekey");
                return Ok(Listed::Rekey);
            }
            RoundStart::Restart => {
                debug!("UIDVALIDITY of {mailbox} moved under the round, restarting it");
                return Ok(Listed::CursorRejected);
            }
        };

        let key = (scope.since.clone(), scope.until.clone());
        let below = cursor.map(|cursor| cursor.lowest);
        let cached = self.round.take().filter(|round| {
            round.mailbox == mailbox
                && round.uid_validity == uid_validity
                && round.scope == key
                && below.is_some()
        });
        let mut left = match cached {
            Some(round) => round
                .left
                .into_iter()
                .filter(|uid| below.is_none_or(|below| *uid < below))
                .collect(),
            None => self.search_round(scope, None, below, empty)?,
        };
        let top = match cursor {
            Some(cursor) => cursor.top,
            None => left.first().copied().unwrap_or(0),
        };

        let rest = left.split_off(left.len().min(PAGE_SIZE));
        let mut page_uids = left;
        let next = rest.first().and(page_uids.last()).map(|lowest| {
            encode_cursor(RoundCursor {
                uid_validity,
                lowest: *lowest,
                top,
            })
        });
        if !rest.is_empty() {
            self.round = Some(RoundUids {
                mailbox: mailbox.to_owned(),
                uid_validity,
                scope: key,
                left: rest,
            });
        }

        if next.is_none() && cursor.is_some() {
            page_uids.extend(self.search_round(scope, Some(top), None, empty)?);
            page_uids.sort_unstable_by(|a, b| b.cmp(a));
            page_uids.dedup();
        }

        let (items, bytes) = self.list_uids(&page_uids, uid_validity, held)?;

        let narrowed = narrows(scope);
        let enumerated = match enumerates(scope, next.is_none()) {
            true => Some(self.search_all(empty)?),
            false => None,
        };

        let first = cursor.is_none();
        Ok(Listed::Page(Enumeration {
            items,
            vanished: Vec::new(),
            complete: true,
            cursor: next,
            checkpoint: (first && !band).then(|| encode_checkpoint(uid_validity, highest_mod_seq)),
            bytes,
            narrowed,
            enumerated,
            truncated: false,
            errored: Vec::new(),
        }))
    }

    /// Every UID of the selected mailbox, by `UID SEARCH ALL`, as handles.
    /// None when the `SELECT` stated it `empty`.
    fn search_all(&mut self, empty: bool) -> Result<Vec<String>> {
        if empty {
            return Ok(Vec::new());
        }

        let found = self.command(|app, s| {
            app.imap_message_search(
                s,
                Vec1::from(SearchKey::All),
                ImapMessageSearchOptions { uid: true },
            )
        })?;
        let uids = rows_of("SEARCH", found)?;
        Ok(uids.into_iter().map(|uid| uid.get().to_string()).collect())
    }

    /// What a UID set names, read now, and the header octets read.
    ///
    /// The flags of what the store binds under this `UIDVALIDITY`, the meta of
    /// the rest; a UID gone is answered nothing (RFC 9051 §6.4.9), so a page
    /// never lists a message a head stated removed.
    fn list_uids(
        &mut self,
        uids: &[u32],
        uid_validity: u32,
        held: &Held<'_>,
    ) -> Result<(Vec<EnumEntry>, u64)> {
        let trusted = trusts(held, uid_validity);
        let (heldset, unheld): (Vec<u32>, Vec<u32>) = uids
            .iter()
            .partition(|uid| trusted && held.holds(&uid.to_string()));

        let mut rows = self.fetch_spines(&heldset)?;
        let (metas, bytes) = self.fetch_metas(&unheld)?;
        rows.extend(metas.iter().map(|(uid, meta)| Spine {
            uid: *uid,
            flags: meta.flags.clone(),
        }));
        Ok((entries(rows, metas), bytes))
    }

    /// The UIDs of a round, highest first, above `above` and below `below`,
    /// none when the `SELECT` stated the mailbox `empty`.
    ///
    /// A scope narrows by `SENTSINCE`/`SENTBEFORE` with a day's margin, plus a
    /// search for the undated, never asked again once refused (iCloud). `n:*`
    /// matches the top UID even below `n` (RFC 9051 §9), hence the filter.
    fn search_round(
        &mut self,
        scope: &PimdirScope,
        above: Option<u32>,
        below: Option<u32>,
        empty: bool,
    ) -> Result<Vec<u32>> {
        if empty {
            return Ok(Vec::new());
        }

        let mut criteria = Vec::new();
        if let Some(below) = below {
            if below <= 1 {
                return Ok(Vec::new());
            }
            let range: SequenceSet = format!("1:{}", below - 1)
                .as_str()
                .try_into()
                .map_err(|_| anyhow!("Invalid IMAP UID range below {below}"))?;
            criteria.push(SearchKey::Uid(range));
        }
        if let Some(above) = above.filter(|above| *above > 0) {
            let Some(from) = above.checked_add(1) else {
                return Ok(Vec::new());
            };
            let range: SequenceSet = format!("{from}:*")
                .as_str()
                .try_into()
                .map_err(|_| anyhow!("Invalid IMAP UID range above {above}"))?;
            criteria.push(SearchKey::Uid(range));
        }
        let ranges = criteria.clone();
        if let Some(day) = scope.since.as_deref().and_then(|since| imap_day(since, -1)) {
            criteria.push(SearchKey::SentSince(day));
        }
        if let Some(day) = scope.until.as_deref().and_then(|until| imap_day(until, 2)) {
            criteria.push(SearchKey::SentBefore(day));
        }
        let narrowed = criteria.len() > ranges.len();
        if criteria.is_empty() {
            criteria.push(SearchKey::All);
        }
        let criteria = Vec1::try_from(criteria).map_err(|_| anyhow!("Empty IMAP search"))?;

        let found = self.command(|app, s| {
            app.imap_message_search(s, criteria, ImapMessageSearchOptions { uid: true })
        })?;
        let mut uids = rows_of("SEARCH", found)?;

        if narrowed && let Some(undated) = undated_criteria(ranges, self.undated_refused) {
            match self.command(|app, s| {
                app.imap_message_search(s, undated, ImapMessageSearchOptions { uid: true })
            }) {
                Ok(found) => uids.extend(rows_of("SEARCH", found)?),
                Err(err) if refuses_undated(&err) => {
                    warn!(
                        "the server refused to search the messages with no Date ({err}), listing the dated ones"
                    );
                    self.undated_refused = true;
                }
                Err(err) => return Err(err.into()),
            }
        }

        let mut uids: Vec<u32> = uids
            .into_iter()
            .map(NonZeroU32::get)
            .filter(|uid| above.is_none_or(|above| *uid > above))
            .collect();
        uids.sort_unstable_by(|a, b| b.cmp(a));
        uids.dedup();
        Ok(uids)
    }

    /// The flags of a UID set, by `UID FETCH (UID FLAGS)`.
    fn fetch_spines(&mut self, uids: &[u32]) -> Result<Vec<Spine>> {
        let mut rows = Vec::with_capacity(uids.len());
        for chunk in uids.chunks(PAGE_SIZE) {
            let Some(set) = uid_set(chunk)? else {
                continue;
            };
            let fetched = self.command(|app, s| {
                app.imap_message_fetch(
                    s,
                    set,
                    uid_flag_names(),
                    ImapMessageFetchOptions {
                        uid: true,
                        ..Default::default()
                    },
                )
            })?;
            rows.extend(
                rows_of("FETCH", fetched)?
                    .into_values()
                    .filter_map(|items| spine(&items.into_inner())),
            );
        }
        Ok(rows)
    }

    /// What names each of a UID set, by one header-fields `UID FETCH` a page.
    ///
    /// It reads Annex A's fields and `Content-Type` for the attachment mark, no
    /// `BODYSTRUCTURE`, and answers the metas by UID and the header octets
    /// read.
    fn fetch_metas(&mut self, uids: &[u32]) -> Result<(BTreeMap<u32, Meta>, u64)> {
        let mut metas = BTreeMap::new();
        let mut bytes = 0;
        for chunk in uids.chunks(PAGE_SIZE) {
            let Some(set) = uid_set(chunk)? else {
                continue;
            };
            let names = meta_names()?;
            let fetched = self.command(|app, s| {
                app.imap_message_fetch(
                    s,
                    set,
                    names,
                    ImapMessageFetchOptions {
                        uid: true,
                        ..Default::default()
                    },
                )
            })?;
            for items in rows_of("FETCH", fetched)?.into_values() {
                let Some((uid, meta, read)) = meta_from(items.into_inner()) else {
                    continue;
                };
                bytes += read;
                metas.insert(uid, meta);
            }
        }
        Ok((metas, bytes))
    }

    /// SELECTs `mailbox` unless it is already selected, so a run of fetches on
    /// one mailbox pays a single SELECT.
    fn select_cached(&mut self, mailbox: &str) -> Result<()> {
        if self.is_selected(mailbox) {
            return Ok(());
        }
        let mbox = parse_mailbox(mailbox)?;
        let select = self.command(|app, s| {
            app.imap_mailbox_select(s, mbox, ImapMailboxSelectOptions::default())
        })?;
        data_of("SELECT", select);
        self.mark_selected(mailbox);
        Ok(())
    }

    /// What names each of a UID set, read off the header fields
    /// ([`meta_names`]).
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
        let uids = uids
            .iter()
            .map(|uid| {
                uid.parse::<NonZeroU32>()
                    .map(NonZeroU32::get)
                    .map_err(|_| anyhow!("Invalid message UID {uid}"))
            })
            .collect::<Result<Vec<u32>>>()?;

        self.select_cached(mailbox)?;
        let (metas, _) = self.fetch_metas(&uids)?;

        Ok(metas
            .into_iter()
            .map(|(uid, meta)| (uid.to_string(), meta.derivation))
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

        self.select_cached(mailbox)?;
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
        mut open: impl FnMut(&str) -> std::io::Result<S>,
        mut done: impl FnMut(&str, Option<&str>, S) -> std::io::Result<()>,
    ) -> Result<Vec<String>> {
        let sequence_set = parse_uids(ids)?;
        self.select_cached(mailbox)?;
        let mut answered = BTreeSet::new();
        self.fetch_bodies_stream(
            sequence_set,
            true,
            |uid| open(&uid.to_string()),
            |uid, sink| {
                answered.insert(uid);
                done(&uid.to_string(), None, sink)
            },
        )
        .with_context(|| format!("Batched body fetch {mailbox} error"))?;
        Ok(ids
            .iter()
            .filter(|id| id.parse::<u32>().is_ok_and(|uid| !answered.contains(&uid)))
            .map(|id| id.to_string())
            .collect())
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
        let uid: NonZeroU32 = id.parse().map_err(|_| anyhow!("Invalid IMAP UID {id}"))?;

        self.select_cached(mailbox)?;
        let mut sink = Counted { sink, octets: 0 };
        self.fetch_body_stream(uid, true, &mut sink)?;
        if sink.octets == 0 {
            return Err(anyhow::Error::new(Gone(format!("UID {id} in {mailbox}"))));
        }
        Ok(())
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
            self.select_cached(from)?;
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
            self.select_cached(mailbox)?;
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

/// The header fields a listing reads to name a message (pimdir STORAGE
/// Annex A.1), `Content-Type` for the attachment mark without the body.
const META_FIELDS: [&str; 9] = [
    "Date",
    "From",
    "To",
    "Cc",
    "Bcc",
    "Subject",
    "Message-ID",
    "In-Reply-To",
    "Content-Type",
];

/// One listed message: its UID and its flags.
struct Spine {
    uid: u32,
    flags: BTreeSet<Flag>,
}

/// What names one listed message, with its flags.
struct Meta {
    flags: BTreeSet<Flag>,
    derivation: PimdirDerivation,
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

/// The lean FETCH item set for enumeration: UID + FLAGS only (no ENVELOPE).
fn uid_flag_names() -> MacroOrMessageDataItemNames<'static> {
    MacroOrMessageDataItemNames::MessageDataItemNames(vec![
        MessageDataItemName::Uid,
        MessageDataItemName::Flags,
    ])
}

/// The FETCH item set naming a message: UID, FLAGS, RFC822.SIZE and the
/// [`META_FIELDS`], peeked so `\Seen` stays as it is.
fn meta_names() -> Result<MacroOrMessageDataItemNames<'static>> {
    let fields = META_FIELDS
        .iter()
        .map(|field| AString::try_from(*field).map_err(|_| anyhow!("Invalid IMAP field {field}")))
        .collect::<Result<Vec<_>>>()?;
    let fields = Vec1::try_from(fields).map_err(|_| anyhow!("Empty IMAP header field list"))?;

    Ok(MacroOrMessageDataItemNames::MessageDataItemNames(vec![
        MessageDataItemName::Uid,
        MessageDataItemName::Flags,
        MessageDataItemName::Rfc822Size,
        MessageDataItemName::BodyExt {
            section: Some(Section::HeaderFields(None, fields)),
            partial: None,
            peek: true,
        },
    ]))
}

/// The UID and flags of one FETCH row; `None` without a UID.
fn spine(items: &[MessageDataItem<'static>]) -> Option<Spine> {
    let mut uid = None;
    let mut flags = BTreeSet::new();
    for item in items {
        match item {
            MessageDataItem::Uid(u) => uid = Some(u.get()),
            MessageDataItem::Flags(fs) => {
                flags = fs.iter().cloned().filter_map(flag_from_fetch).collect();
            }
            _ => {}
        }
    }
    Some(Spine { uid: uid?, flags })
}

/// What one FETCH row of [`meta_names`] names, with the header octets it
/// carried; `None` without a UID.
///
/// The header block is read the way io-pimdir reads a whole message, so a
/// message named here and later hydrated derives the same key and summary.
fn meta_from(items: Vec<MessageDataItem<'static>>) -> Option<(u32, Meta, u64)> {
    let mut uid = None;
    let mut flags = BTreeSet::new();
    let mut size = None;
    let mut header = Vec::new();

    for item in items {
        match item {
            MessageDataItem::Uid(u) => uid = Some(u.get()),
            MessageDataItem::Flags(fs) => {
                flags = fs.into_iter().filter_map(flag_from_fetch).collect();
            }
            MessageDataItem::Rfc822Size(n) => size = Some(u64::from(n)),
            MessageDataItem::BodyExt { data, .. } => {
                if let Some(bytes) = data.into_option() {
                    header = bytes.into_owned();
                }
            }
            _ => {}
        }
    }

    let read = header.len() as u64;
    let derivation = mail::derive_meta(&header, size.filter(|size| *size > 0), None);
    Some((uid?, Meta { flags, derivation }, read))
}

/// The entries of listed rows, each named by its meta when one was read.
fn entries(rows: Vec<Spine>, mut metas: BTreeMap<u32, Meta>) -> Vec<EnumEntry> {
    rows.into_iter()
        .map(|row| EnumEntry {
            id: row.uid.to_string(),
            flags: row.flags,
            revision: None,
            meta: metas.remove(&row.uid).map(|meta| meta.derivation),
        })
        .collect()
}

/// A UID set from UIDs, `None` when empty.
fn uid_set(uids: &[u32]) -> Result<Option<SequenceSet>> {
    let uids: Vec<NonZeroU32> = uids
        .iter()
        .filter_map(|uid| NonZeroU32::new(*uid))
        .collect();
    if uids.is_empty() {
        return Ok(None);
    }
    SequenceSet::try_from(uids)
        .map(Some)
        .map_err(|_| anyhow!("Invalid UID set"))
}

/// Whether a round's search over `scope` is narrowed by a date filter
/// (`SENTSINCE` or `SENTBEFORE`), as [`ImapClient::search_round`] builds it.
fn narrows(scope: &PimdirScope) -> bool {
    let since = scope.since.as_deref().and_then(|at| imap_day(at, -1));
    let until = scope.until.as_deref().and_then(|at| imap_day(at, 2));
    since.is_some() || until.is_some()
}

/// The day an RFC 3339 instant falls on in UTC, moved by `shift` days, as
/// an IMAP search date.
fn imap_day(instant: &str, shift: i64) -> Option<ImapDate> {
    let day = DateTime::parse_from_rfc3339(instant)
        .ok()?
        .to_utc()
        .date_naive();
    let day = day.checked_add_signed(chrono::Duration::days(shift))?;
    ImapDate::try_from(day).ok()
}

/// Where a round stands: the `UIDVALIDITY` it lists under, the lowest UID
/// listed, and the highest UID found at opening, above which all arrived.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
struct RoundCursor {
    uid_validity: u32,
    lowest: u32,
    top: u32,
}

/// Encodes a round's resume cursor: little-endian, 4 bytes each of the
/// `UIDVALIDITY`, the lowest UID listed and the highest UID found.
fn encode_cursor(cursor: RoundCursor) -> Vec<u8> {
    let mut bytes = Vec::with_capacity(12);
    bytes.extend_from_slice(&cursor.uid_validity.to_le_bytes());
    bytes.extend_from_slice(&cursor.lowest.to_le_bytes());
    bytes.extend_from_slice(&cursor.top.to_le_bytes());
    bytes
}

/// Decodes a round's resume cursor; `None` for bytes that are not one.
///
/// A cursor written before it carried the highest UID found reads it as 0:
/// the round's last page then lists its whole scope again, which keeps
/// whatever arrived since, at the price of one pass over the flags.
fn decode_cursor(bytes: &[u8]) -> Option<RoundCursor> {
    let word = |at: usize| Some(u32::from_le_bytes(bytes.get(at..at + 4)?.try_into().ok()?));
    match bytes.len() {
        8 | 12 => Some(RoundCursor {
            uid_validity: word(0)?,
            lowest: word(4)?,
            top: if bytes.len() == 12 { word(8)? } else { 0 },
        }),
        _ => None,
    }
}

/// The `(UIDVALIDITY, modseq)` a QRESYNC `SELECT` lists from.
///
/// `None` without QRESYNC, for bytes that are no checkpoint, or for one with no
/// `UIDVALIDITY` or modseq (a mailbox without `CONDSTORE`).
fn qresync_position(checkpoint: &[u8], qresync: bool) -> Option<(NonZeroU32, u64)> {
    let (validity, modseq) = decode_checkpoint(checkpoint)?;
    let validity = NonZeroU32::new(validity)?;
    (qresync && modseq > 0).then_some((validity, modseq))
}

/// The handles the store binds among the `VANISHED (EARLIER)` UID ranges.
///
/// A handle the store does not bind names nothing to remove; the ranges, which
/// may overlap, are never expanded: a server may announce `1:4294967295`.
fn held_vanished(ranges: &[RangeInclusive<NonZeroU32>], held: &Held<'_>) -> Vec<String> {
    let uids: BTreeMap<u32, &String> = held
        .handles
        .iter()
        .filter_map(|handle| Some((handle.parse().ok()?, handle)))
        .collect();

    let vanished: BTreeSet<&String> = ranges
        .iter()
        .flat_map(|range| uids.range(range.start().get()..=range.end().get()))
        .map(|(_, handle)| *handle)
        .collect();

    vanished.into_iter().cloned().collect()
}

/// Whether the store's handles name what `uid_validity` numbers.
///
/// They do only under the `UIDVALIDITY` its checkpoint was made under.
fn trusts(held: &Held<'_>, uid_validity: u32) -> bool {
    held.checkpoint
        .and_then(checkpoint_uid_validity)
        .is_some_and(|validity| validity == uid_validity)
}

/// Whether the store bound its handles under another `UIDVALIDITY`.
///
/// Every one of them is then void (pimdir SYNC §4, §8). A store holding no
/// checkpoint, a rekey's own listing among them, bound none it could tell.
fn renumbered(held: &Held<'_>, uid_validity: u32) -> bool {
    held.checkpoint
        .and_then(checkpoint_uid_validity)
        .is_some_and(|validity| validity != uid_validity)
}

/// Whether a QRESYNC `SELECT` asked under `asked` met a moved `UIDVALIDITY`.
///
/// The server stated another one (RFC 7162 §3.2.5.2); one stating none stays
/// under `asked`.
fn delta_moved(stated: Option<NonZeroU32>, asked: NonZeroU32) -> bool {
    stated.is_some_and(|stated| stated != asked)
}

/// How a round under `uid_validity` goes on from its cursor.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum RoundStart {
    /// The store bound its handles under another `UIDVALIDITY`.
    Rekey,
    /// The cursor stands under another `UIDVALIDITY`: the round restarts.
    Restart,
    /// The round goes on from the cursor, or starts without one.
    From(Option<RoundCursor>),
}

/// How a round of a mailbox now under `uid_validity` goes on from `cursor`.
///
/// A rekey first (pimdir SYNC §4), then a cursor of another `UIDVALIDITY`
/// restarting the round.
fn round_start(cursor: Option<RoundCursor>, held: &Held<'_>, uid_validity: u32) -> RoundStart {
    if renumbered(held, uid_validity) {
        return RoundStart::Rekey;
    }

    match cursor {
        Some(cursor) if cursor.uid_validity != uid_validity => RoundStart::Restart,
        cursor => RoundStart::From(cursor),
    }
}

/// Whether a `SELECT` states its mailbox empty: only `EXISTS 0` does, a
/// server may leave `EXISTS` out.
fn states_empty(select: &ImapMailboxSelectData) -> bool {
    select.exists == Some(0)
}

/// Whether a round over `scope` hands every UID on its page: its last one,
/// when a date filter narrowed it (pimdir SYNC §4, §5).
fn enumerates(scope: &PimdirScope, last_page: bool) -> bool {
    narrows(scope) && last_page
}

/// The search for the messages with no `Date` within `ranges`, `None` once
/// the server `refused` it on the connection.
fn undated_criteria(
    ranges: Vec<SearchKey<'static>>,
    refused: bool,
) -> Option<Vec1<SearchKey<'static>>> {
    if refused {
        return None;
    }

    let field = AString::try_from("Date").expect("`Date` is a valid IMAP string");
    let empty = AString::try_from("").expect("an empty string is a valid IMAP string");
    let mut undated = ranges;
    undated.push(SearchKey::Not(Box::new(SearchKey::Header(field, empty))));
    Some(Vec1::try_from(undated).expect("the undated search holds one key"))
}

/// Whether the server refused the undated search, answering it with a
/// status rather than losing the connection: it is not asked again.
fn refuses_undated(err: &ImapClientError) -> bool {
    err.status().is_some()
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

fn flag_from_fetch(fetch: FlagFetch<'_>) -> Option<Flag> {
    let FlagFetch::Flag(flag) = fetch else {
        return None;
    };
    Some(Flag::from_raw(flag.to_string()))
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

/// A sink counting the octets written through it.
struct Counted<W> {
    sink: W,
    octets: u64,
}

impl<W: Write> Write for Counted<W> {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        let n = self.sink.write(buf)?;
        self.octets += n as u64;
        Ok(n)
    }

    fn flush(&mut self) -> std::io::Result<()> {
        self.sink.flush()
    }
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

/// Encodes an IMAP sync cursor `(UIDVALIDITY, HIGHESTMODSEQ)` into checkpoint
/// bytes: little-endian, a 4-byte uidvalidity then an 8-byte modseq.
pub(crate) fn encode_checkpoint(uid_validity: u32, highest_mod_seq: u64) -> Vec<u8> {
    let mut bytes = Vec::with_capacity(12);
    bytes.extend_from_slice(&uid_validity.to_le_bytes());
    bytes.extend_from_slice(&highest_mod_seq.to_le_bytes());
    bytes
}

/// Decodes an IMAP sync cursor; `None` for absent or malformed bytes (a
/// non-CONDSTORE checkpoint has `modseq = 0`, which forces a full enumerate).
pub(crate) fn decode_checkpoint(bytes: &[u8]) -> Option<(u32, u64)> {
    if bytes.len() != 12 {
        return None;
    }
    let uid_validity = u32::from_le_bytes(bytes[0..4].try_into().ok()?);
    let highest_mod_seq = u64::from_le_bytes(bytes[4..12].try_into().ok()?);
    Some((uid_validity, highest_mod_seq))
}

/// The backend UIDVALIDITY an IMAP checkpoint carries, `None` when the bytes
/// are not an IMAP cursor.
///
/// The driver compares it before and after a pull to detect a handle-space
/// change, which rebuilds the collection and bumps its generation.
pub(crate) fn checkpoint_uid_validity(bytes: &[u8]) -> Option<u32> {
    decode_checkpoint(bytes).map(|(uid_validity, _)| uid_validity)
}

#[cfg(test)]
mod tests {
    use std::{
        collections::{HashSet, VecDeque},
        future::Future,
        io,
        pin::pin,
    };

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
        types::{
            core::{Literal, NString},
            secret::Secret,
        },
    };
    use io_net::{NetAnswer, NetOutput, NetYield};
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

    /// A store checkpoint under `UIDVALIDITY` 1.
    fn stored() -> Vec<u8> {
        encode_checkpoint(1, 5)
    }

    /// A round cursor under `uid_validity`.
    fn cursor(uid_validity: u32) -> RoundCursor {
        RoundCursor {
            uid_validity,
            lowest: 3,
            top: 5,
        }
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

    #[test]
    fn checkpoint_round_trips_and_rejects_garbage() {
        let bytes = encode_checkpoint(1_774_329_954, 5035);
        assert_eq!(decode_checkpoint(&bytes), Some((1_774_329_954, 5035)));
        assert_eq!(checkpoint_uid_validity(&bytes), Some(1_774_329_954));
        assert_eq!(decode_checkpoint(&[]), None);
        assert_eq!(decode_checkpoint(&[0; 8]), None);
        assert_eq!(checkpoint_uid_validity(&[0; 3]), None);
        assert_eq!(decode_checkpoint(&encode_checkpoint(42, 0)), Some((42, 0)));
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

    /// One FETCH row of [`meta_names`]: UID, flags, size and header block.
    fn meta_row(uid: u32, size: u32, header: impl AsRef<[u8]>) -> Vec<MessageDataItem<'static>> {
        let literal = Literal::try_from(header.as_ref().to_vec()).unwrap();
        vec![
            MessageDataItem::Uid(NonZeroU32::new(uid).unwrap()),
            MessageDataItem::Flags(vec![FlagFetch::Flag(ImapFlag::Seen)]),
            MessageDataItem::Rfc822Size(size),
            MessageDataItem::BodyExt {
                section: None,
                origin: None,
                data: NString::from(literal),
            },
        ]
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
        let (uid, meta, read) = meta_from(meta_row(42, 9_000, mixed)).unwrap();

        assert_eq!(uid, 42);
        assert_eq!(read, mixed.len() as u64, "the header octets are counted");
        assert!(meta.flags.contains(&Flag::from_iana(IanaFlag::Seen)));
        assert_eq!(meta.derivation.link_id.as_str(), "a@example.org");
        let named = summary(&meta.derivation);
        assert_eq!(named.date.as_deref(), Some("2020-01-01T09:00:00Z"));
        assert_eq!(meta.derivation.sort_key.as_str(), "2020-01-01T09:00:00Z");
        assert_eq!(named.size, Some(9_000));
        assert_eq!(named.attachment, Some(true));
        assert_eq!(named.sender.as_deref(), Some("alice@example.org"));

        let plain = "Message-ID: <b@example.org>\r\nContent-Type: text/plain\r\n\r\n";
        let (_, meta, _) = meta_from(meta_row(43, 10, plain)).unwrap();
        let named = summary(&meta.derivation);
        assert_eq!(named.attachment, Some(false));
        assert_eq!(named.date, None, "no Date header, no date");
    }

    /// A row the server answered without a UID names nothing.
    #[test]
    fn a_row_without_a_uid_is_skipped() {
        let mut row = meta_row(1, 1, "Subject: x\r\n\r\n");
        row.remove(0);
        assert!(meta_from(row).is_none());
    }

    /// The resume cursor carries the `UIDVALIDITY`, the lowest UID listed and
    /// the highest UID the round found.
    ///
    /// One written before the last reads it as 0; anything else is no cursor.
    #[test]
    fn a_round_cursor_round_trips_and_rejects_garbage() {
        let cursor = RoundCursor {
            uid_validity: 1_774_329_954,
            lowest: 501,
            top: 1_100,
        };
        assert_eq!(decode_cursor(&encode_cursor(cursor)), Some(cursor));

        let mut legacy = Vec::new();
        legacy.extend_from_slice(&1_774_329_954u32.to_le_bytes());
        legacy.extend_from_slice(&501u32.to_le_bytes());
        assert_eq!(
            decode_cursor(&legacy),
            Some(RoundCursor { top: 0, ..cursor }),
            "a cursor from before lists the whole scope again on its last page"
        );

        assert_eq!(decode_cursor(&[]), None);
        assert_eq!(decode_cursor(&[0; 5]), None);
        assert_eq!(decode_cursor(&[0; 16]), None);
    }

    /// A delta lists from a checkpoint only where QRESYNC can: the server
    /// offers it, and the checkpoint names a `UIDVALIDITY` and a modseq.
    #[test]
    fn a_qresync_position_needs_the_server_and_a_modseq() {
        let checkpoint = encode_checkpoint(7, 42);
        assert_eq!(
            qresync_position(&checkpoint, true),
            Some((NonZeroU32::new(7).unwrap(), 42))
        );
        assert_eq!(qresync_position(&checkpoint, false), None, "no QRESYNC");
        assert_eq!(
            qresync_position(&encode_checkpoint(7, 0), true),
            None,
            "a mailbox without CONDSTORE"
        );
        assert_eq!(qresync_position(&encode_checkpoint(0, 42), true), None);
        assert_eq!(qresync_position(&[1, 2, 3], true), None);
    }

    /// A `VANISHED (EARLIER)` set spanning every UID names only what the
    /// store binds, each handle once however the ranges overlap.
    #[test]
    fn vanished_ranges_name_the_held_handles_only() {
        let handles = HashSet::from(["3", "9", "12", "x"].map(str::to_owned));
        let held = Held {
            handles: &handles,
            checkpoint: None,
            coverage: None,
        };
        let range = |start, end| NonZeroU32::new(start).unwrap()..=NonZeroU32::new(end).unwrap();

        assert_eq!(
            held_vanished(&[range(1, u32::MAX), range(2, 9)], &held),
            ["12", "3", "9"]
        );
        assert_eq!(held_vanished(&[range(4, 8)], &held), Vec::<String>::new());
    }

    /// The store's handles are trusted only under its checkpoint's
    /// `UIDVALIDITY`.
    ///
    /// A round or a head under a newer one reads every message's meta anew.
    #[test]
    fn handles_are_trusted_under_the_store_s_uidvalidity_only() {
        let handles = std::collections::HashSet::from(["3".to_owned()]);
        let checkpoint = encode_checkpoint(7, 42);
        let held = |checkpoint| Held {
            handles: &handles,
            checkpoint,
            coverage: None,
        };

        assert!(trusts(&held(Some(&checkpoint)), 7));
        assert!(!trusts(&held(Some(&checkpoint)), 8));
        assert!(!trusts(&held(None), 7), "a first round binds nothing yet");
    }

    /// A band head reaches two days below the round's opening, by the
    /// server's own days.
    #[test]
    fn a_band_head_reaches_two_days_below_the_round_s_opening() {
        let day = imap_day("2026-10-13T09:30:00Z", -2).unwrap();
        assert_eq!(day.as_ref().to_string(), "2026-10-11");
    }

    /// `SENTSINCE` and `SENTBEFORE` compare dates in the server's own zone.
    ///
    /// So the search reaches a day below the floor and two above the ceiling,
    /// the `Date` deciding afterwards.
    #[test]
    fn a_scope_narrows_the_search_with_a_day_of_margin() {
        let since = imap_day("2026-10-01T00:00:00Z", -1).unwrap();
        assert_eq!(since.as_ref().to_string(), "2026-09-30");
        let before = imap_day("2026-10-01T23:30:00+02:00", 2).unwrap();
        assert_eq!(before.as_ref().to_string(), "2026-10-03");
        assert!(imap_day("last week", -1).is_none());
    }

    /// Listed rows keep their flags, and each takes the meta read for it.
    #[test]
    fn listed_rows_take_their_meta_by_uid() {
        let (uid, meta, _) = meta_from(meta_row(9, 1, "Message-ID: <c@x>\r\n\r\n")).unwrap();
        let rows = vec![
            Spine {
                uid: 8,
                flags: BTreeSet::new(),
            },
            Spine {
                uid,
                flags: meta.flags.clone(),
            },
        ];
        let entries = entries(rows, BTreeMap::from([(uid, meta)]));

        assert_eq!(entries[0].id, "8");
        assert!(entries[0].meta.is_none(), "a bound message reads no meta");
        assert_eq!(entries[1].id, "9");
        assert_eq!(
            entries[1].meta.as_ref().map(|meta| meta.link_id.as_str()),
            Some("c@x")
        );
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

    /// Every listing meeting a moved `UIDVALIDITY` names a rekey (pimdir SYNC
    /// §4), never answering a round of the new UIDs.
    ///
    /// A QRESYNC delta reads it off its `SELECT`, a head, a first and a
    /// resumed page off the store's checkpoint.
    #[test]
    fn a_moved_uidvalidity_names_a_rekey_on_every_listing() {
        let (one, two) = (NonZeroU32::new(1).unwrap(), NonZeroU32::new(2).unwrap());
        let stored = stored();
        let handles = HashSet::from([String::from("1")]);
        let held = Held {
            handles: &handles,
            checkpoint: Some(&stored),
            coverage: None,
        };

        assert!(delta_moved(Some(two), one), "qresync delta");
        assert!(!delta_moved(Some(one), one));
        assert!(!delta_moved(None, one), "none stated stays as asked");
        assert!(renumbered(&held, 2), "band head");
        assert_eq!(round_start(None, &held, 2), RoundStart::Rekey, "first page");
        assert_eq!(
            round_start(Some(cursor(1)), &held, 2),
            RoundStart::Rekey,
            "resumed page"
        );
    }

    /// A round whose cursor predates a rekey the store already made restarts.
    ///
    /// A rekey's own round, the store holding no checkpoint for it, lists the
    /// new UIDs.
    #[test]
    fn a_rekeyed_store_lists_the_new_uids() {
        let rekeyed = encode_checkpoint(2, 9);
        let handles = HashSet::from([String::from("1")]);
        let held = |checkpoint| Held {
            handles: &handles,
            checkpoint,
            coverage: None,
        };

        assert_eq!(
            round_start(Some(cursor(1)), &held(Some(&rekeyed)), 2),
            RoundStart::Restart
        );
        assert_eq!(
            round_start(Some(cursor(2)), &held(Some(&rekeyed)), 2),
            RoundStart::From(Some(cursor(2)))
        );
        assert_eq!(
            round_start(None, &held(Some(&rekeyed)), 2),
            RoundStart::From(None)
        );
        assert_eq!(round_start(None, &held(None), 2), RoundStart::From(None));
    }

    /// A `SELECT` that states no `EXISTS` says nothing of the mailbox's
    /// size: read as empty, a complete round would delete every message.
    #[test]
    fn a_select_without_exists_is_searched() {
        let select = |exists| ImapMailboxSelectData {
            exists,
            ..Default::default()
        };

        assert!(!states_empty(&select(None)));
        assert!(!states_empty(&select(Some(1))));
        assert!(states_empty(&select(Some(0))));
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

    /// A round a scope narrows hands every UID on its last page, a band
    /// round too (pimdir SYNC §4, §5).
    ///
    /// So a delete in the band is found (pimdir vectors 160, 161). A
    /// whole-mailbox round hands none, its own search being `ALL`.
    #[test]
    fn a_narrowed_round_hands_every_uid_on_its_last_page() {
        let scoped = PimdirScope::since("2026-09-01T00:00:00Z");
        let band = PimdirScope {
            since: Some(String::from("2026-06-01T00:00:00Z")),
            until: Some(String::from("2026-09-01T00:00:00Z")),
        };

        assert!(enumerates(&scoped, true));
        assert!(!enumerates(&scoped, false), "a page before the last");
        assert!(enumerates(&band, true));
        assert!(!enumerates(&PimdirScope::unbounded(), true));
        assert!(!narrows(&PimdirScope::unbounded()));
    }

    /// A server refusing the undated search is asked it no more on the
    /// connection; one losing the connection fails the round.
    ///
    /// iCloud refuses it `NO [UNAVAILABLE] Unexpected exception`.
    #[test]
    fn a_round_goes_on_when_the_undated_search_is_refused() {
        let refused = store_error(&["A1 NO [UNAVAILABLE] Unexpected exception\r\n"]);
        let lost = store_error(&[]);
        assert!(refuses_undated(&refused), "{refused}");
        assert!(!refuses_undated(&lost), "{lost}");

        let ranges = vec![SearchKey::Uid(SequenceSet::try_from("1:4").unwrap())];
        assert!(undated_criteria(ranges.clone(), true).is_none());
        let undated = undated_criteria(ranges, false).unwrap();
        assert_eq!(
            search_line(undated),
            "A1 UID SEARCH UID 1:4 NOT HEADER Date \"\""
        );
    }

    /// A message read at the `Meta` tier is named as its body would name it
    /// (pimdir STORAGE Annex A.1, vectors/summaries.json).
    ///
    /// Off its header fields, never an `ENVELOPE`: a commented `Message-ID`, a
    /// folded `Subject` and a word in an undecodable charset among them.
    #[test]
    fn a_message_fetched_alone_is_keyed_as_the_vectors_state() {
        for (uid, vector) in (1..).zip(&VECTORS) {
            let (_, meta, _) = meta_from(meta_row(uid, 100, vector.header())).unwrap();
            vector.assert_named(&meta.derivation);
        }

        let MacroOrMessageDataItemNames::MessageDataItemNames(names) = meta_names().unwrap() else {
            panic!("named items");
        };
        assert!(!names.contains(&MessageDataItemName::Envelope));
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
