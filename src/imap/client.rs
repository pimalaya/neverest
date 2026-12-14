//! # IMAP client
//!
//! Wrapper around neverest's [`ImapHost`], opened once per connection by the
//! sync engine and reached from the sibling `backend` adapter through the
//! [`Deref`]/[`DerefMut`] passthrough. Construction takes the already-resolved
//! connect arguments, so this module stays config-agnostic.

use std::{
    num::NonZeroU32,
    ops::{Deref, DerefMut},
};

use anyhow::{Result, anyhow};
use io_imap::{
    client::ImapRun,
    rfc3501::select::ImapMailboxSelectData,
    send::ImapCommandOutput,
    session::ImapSessionOpenOptions,
    types::{
        IntoStatic,
        core::{Atom, IString, NString, Vec1},
        extensions::enable::CapabilityEnable,
        mailbox::Mailbox,
        response::Capability,
    },
};
use log::{debug, warn};

use crate::{
    account::ImapAccount,
    config::imap::ImapIdConfig,
    imap::{
        host::ImapHost,
        write::{MovePlan, move_plan},
    },
};

/// Live IMAP client wrapping the io-imap session on its own host.
///
/// It keeps the server capabilities so the sync can pick QRESYNC/CONDSTORE
/// enumeration, and ENABLEs QRESYNC on connect: RFC 7162 requires ENABLE
/// before the QRESYNC SELECT parameter.
pub struct ImapClient {
    inner: ImapHost,
    capabilities: Vec<Capability<'static>>,
    /// The mailbox currently SELECTed on this connection.
    ///
    /// A run of fetches on one mailbox then re-SELECTs once rather than per
    /// command. Every select path records it here, so a cached skip is always
    /// correct.
    selected: Option<String>,
    /// The UIDs a round still has to list, kept from the search its first
    /// page made so a later page of this run searches nothing.
    pub(crate) round: Option<RoundUids>,
    /// Whether the server refused to search the messages with no `Date`
    /// (iCloud answers `NO [UNAVAILABLE]`), so the connection asks no more.
    pub(crate) undated_refused: bool,
    /// Whether the server enabled QRESYNC, its `ENABLED` naming it: what an
    /// incremental `SELECT` and the delta heads stand on.
    qresync: bool,
    /// What the connection opened from, kept to open it again.
    opening: ImapAccount,
}

/// The UIDs left to list in a round of one mailbox, newest first.
#[derive(Debug)]
pub(crate) struct RoundUids {
    /// The mailbox the round lists.
    pub mailbox: String,
    /// The `UIDVALIDITY` the UIDs belong to.
    pub uid_validity: u32,
    /// The scope the search narrowed to, as `(since, until)`.
    pub scope: (Option<String>, Option<String>),
    /// The UIDs left, highest first.
    pub left: Vec<u32>,
}

impl ImapClient {
    /// Opens the IMAP connection: proxy, TCP/TLS, greeting, SASL, `ID`.
    ///
    /// QRESYNC counts only once `ENABLED` names it: iCloud advertises it,
    /// answers a bare OK, then reports no change. Debug builds drop it under
    /// `NEVEREST_IMAP_NO_QRESYNC`, for band-head tests.
    pub fn open(account: &ImapAccount) -> Result<Self> {
        let opening = account.clone();
        let opts = ImapSessionOpenOptions {
            starttls: account.starttls,
            auto_id: account.auto_id.clone(),
            sasl_ir: account.sasl_ir,
            alpn: account.alpn.clone(),
            ..Default::default()
        };
        let (inner, mut capabilities) = ImapHost::connect(
            &account.server,
            account.net.clone(),
            account.sasl.clone(),
            opts,
        )?;
        if cfg!(debug_assertions) && std::env::var_os("NEVEREST_IMAP_NO_QRESYNC").is_some() {
            capabilities.retain(|capability| *capability != Capability::QResync);
        }
        let mut client = Self {
            inner,
            capabilities,
            selected: None,
            round: None,
            undated_refused: false,
            qresync: false,
            opening,
        };
        if client.capabilities.contains(&Capability::QResync) {
            let condstore = CapabilityEnable::CondStore;
            let qresync = CapabilityEnable::from(
                Atom::try_from("QRESYNC").expect("`QRESYNC` is a valid IMAP atom"),
            );
            let caps = Vec1::try_from(vec![condstore, qresync]).expect("two is non-empty");
            let enabled = client
                .inner
                .command(|app, session| app.imap_extension_enable(session, caps))?
                .unwrap_or_default();
            client.qresync = qresync_enabled(&enabled);
            if !client.qresync {
                debug!("the server advertises QRESYNC and did not enable it");
            }
        }
        Ok(client)
    }

    /// Reopens the connection as it first opened, nothing selected.
    ///
    /// The UIDs a round has left are kept, and what the server refused to
    /// search.
    pub fn reconnect(&mut self) -> Result<()> {
        let mut fresh = Self::open(&self.opening)?;
        fresh.round = self.round.take();
        fresh.undated_refused = self.undated_refused;
        *self = fresh;

        Ok(())
    }

    /// Whether QRESYNC is on for the session: the server advertised it and
    /// its `ENABLED` named it (RFC 7162 §3.2.3, RFC 5161).
    pub fn supports_qresync(&self) -> bool {
        self.qresync
    }

    /// Whether the server takes `UID EXPUNGE`: it advertises UIDPLUS
    /// (RFC 4315) or IMAP4rev2 (RFC 9051, where the command is built in).
    pub fn supports_uid_expunge(&self) -> bool {
        supports_uid_expunge(&self.capabilities)
    }

    /// How the server moves a UID set to another mailbox.
    pub fn move_plan(&self) -> MovePlan {
        move_plan(&self.capabilities)
    }

    /// A QRESYNC `SELECT (QRESYNC (uid_validity highest_mod_seq))`: the server
    /// returns only what changed since `highest_mod_seq` plus vanished UIDs.
    pub fn select_delta(
        &mut self,
        mailbox: Mailbox<'static>,
        uid_validity: NonZeroU32,
        highest_mod_seq: u64,
    ) -> Result<ImapCommandOutput<ImapMailboxSelectData>> {
        let capabilities = &self.capabilities;
        let selected = self.inner.command(|app, session| {
            app.imap_mailbox_select_qresync(
                session,
                mailbox,
                uid_validity,
                highest_mod_seq,
                capabilities,
            )
        });

        Ok(selected?)
    }

    /// Records `mailbox` as the connection's current selection, after every
    /// successful select of it.
    pub fn mark_selected(&mut self, mailbox: &str) {
        self.selected = Some(mailbox.to_string());
    }

    /// Whether `mailbox` is the connection's current selection.
    pub fn is_selected(&self, mailbox: &str) -> bool {
        self.selected.as_deref() == Some(mailbox)
    }

    /// Lightweight liveness check: issues an IMAP `NOOP` round-trip.
    #[allow(dead_code)]
    pub fn ping(&mut self) -> Result<()> {
        self.inner.command(|app, session| app.imap_noop(session))?;
        Ok(())
    }
}

/// Whether `capabilities` carry `UID EXPUNGE` (UIDPLUS or IMAP4rev2).
///
/// imap-types names no IMAP4rev2 variant, so the atom is matched
/// case-insensitively (RFC 9051 §7.2.2).
pub(crate) fn supports_uid_expunge(capabilities: &[Capability<'_>]) -> bool {
    capabilities.iter().any(|capability| {
        *capability == Capability::UidPlus
            || capability.to_string().eq_ignore_ascii_case("IMAP4rev2")
    })
}

/// Whether the `ENABLED` answer of an `ENABLE` names QRESYNC (RFC 5161,
/// RFC 7162 §3.2.3): a server advertising it may still enable nothing.
fn qresync_enabled(enabled: &[CapabilityEnable<'_>]) -> bool {
    enabled
        .iter()
        .any(|cap| cap.to_string().eq_ignore_ascii_case("QRESYNC"))
}

/// Whether `capabilities` carry `UID MOVE` (MOVE or IMAP4rev2).
///
/// imap-types names no IMAP4rev2 variant, so the atom is matched
/// case-insensitively (RFC 9051 §7.2.2).
pub(crate) fn supports_move(capabilities: &[Capability<'_>]) -> bool {
    capabilities.iter().any(|capability| {
        *capability == Capability::Move || capability.to_string().eq_ignore_ascii_case("IMAP4rev2")
    })
}

impl Deref for ImapClient {
    type Target = ImapHost;

    fn deref(&self) -> &Self::Target {
        &self.inner
    }
}

impl DerefMut for ImapClient {
    fn deref_mut(&mut self) -> &mut Self::Target {
        &mut self.inner
    }
}

/// The parameters the automatic `ID` (RFC 2971) of `config` sends, `None`
/// when `auto` is off.
///
/// A key set to `true` takes neverest's canned value, or `NIL` with a
/// warning when there is none; one set to `false` sends `NIL`.
pub fn auto_id(config: &ImapIdConfig) -> Result<Option<Vec<(IString<'static>, NString<'static>)>>> {
    if !config.auto {
        return Ok(None);
    }

    let mut params = Vec::with_capacity(config.fields.len());
    for (key, &canned) in &config.fields {
        let ikey = IString::try_from(key.clone())
            .map_err(|err| anyhow!("Invalid IMAP ID parameter key `{key}`: {err}"))?
            .into_static();

        let value = match canned.then(|| canned_id_value(key)).flatten() {
            Some(value) => NString::try_from(value)
                .map_err(|err| anyhow!("Invalid IMAP ID value `{value}` for `{key}`: {err}"))?
                .into_static(),
            None => {
                if canned {
                    warn!("imap.id.fields.{key} = true: no canned value defined, sending NIL");
                }
                NString::NIL
            }
        };

        params.push((ikey, value));
    }

    Ok(Some(params))
}

/// Neverest's value for a well-known `ID` key.
fn canned_id_value(key: &str) -> Option<&'static str> {
    match key {
        "name" => Some(env!("CARGO_PKG_NAME")),
        "version" => Some(env!("CARGO_PKG_VERSION")),
        "vendor" => Some("Pimalaya"),
        "support-url" => Some("https://github.com/pimalaya/neverest"),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use crate::imap::client::*;

    fn caps(atoms: &[&'static str]) -> Vec<Capability<'static>> {
        atoms
            .iter()
            .map(|atom| Capability::from(Atom::try_from(*atom).unwrap()))
            .collect()
    }

    #[test]
    fn uid_expunge_needs_uidplus_or_imap4rev2() {
        assert!(supports_uid_expunge(&caps(&["IMAP4rev1", "UIDPLUS"])));
        assert!(supports_uid_expunge(&caps(&["IMAP4rev2"])));
        assert!(supports_uid_expunge(&caps(&["imap4rev2"])));
        assert!(!supports_uid_expunge(&caps(&["IMAP4rev1", "MOVE", "IDLE"])));
    }

    #[test]
    fn uid_move_needs_move_or_imap4rev2() {
        assert!(supports_move(&caps(&["IMAP4rev1", "MOVE"])));
        assert!(supports_move(&caps(&["IMAP4rev1", "move"])));
        assert!(supports_move(&caps(&["IMAP4rev2"])));
        assert!(supports_move(&caps(&["imap4rev2"])));
        assert!(!supports_move(&caps(&["IMAP4rev1", "UIDPLUS", "IDLE"])));
    }

    /// QRESYNC counts only once the `ENABLED` answer names it.
    ///
    /// A server advertising it and enabling nothing (iCloud answers `ENABLE`
    /// a bare `OK`) reports no change to a QRESYNC `SELECT`, so the delta
    /// lists the mailbox again.
    #[test]
    fn a_delta_lists_an_arrival_where_qresync_is_not_enabled() {
        let qresync = CapabilityEnable::from(Atom::try_from("QRESYNC").unwrap());

        assert!(!qresync_enabled(&[]));
        assert!(!qresync_enabled(&[CapabilityEnable::CondStore]));
        assert!(qresync_enabled(&[CapabilityEnable::CondStore, qresync]));
    }
}
