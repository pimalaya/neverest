//! # IMAP client
//!
//! Wrapper around [`io_imap::client::ImapClientStd`], opened once by the sync
//! engine and reached from the sibling `backend` adapter through the
//! [`Deref`]/[`DerefMut`] passthrough. Construction takes the already-resolved
//! connect arguments, so this module stays config-agnostic.

use std::{
    num::NonZeroU32,
    ops::{Deref, DerefMut},
};

use anyhow::{Result, anyhow, bail};
use io_imap::{
    client::{ImapClient as _, ImapClientStd as Inner, ImapClientStdConnectOptions},
    rfc3501::select::ImapMailboxSelectData,
    send::ImapOutput,
    session::ImapSessionOpenOptions,
    types::{
        IntoStatic,
        core::{Atom, IString, NString, Vec1},
        extensions::enable::CapabilityEnable,
        mailbox::Mailbox,
        response::Capability,
    },
};
#[cfg(test)]
use io_sasl::mechanism::Sasl;
use log::{debug, warn};
#[cfg(test)]
use pimalaya_stream::{proxy::Proxy, tls::Tls};
#[cfg(test)]
use url::Url;

use crate::{account::ImapAccount, config::imap::ImapIdConfig};

/// Live IMAP client wrapping the io-imap session.
///
/// It keeps the server capabilities so the sync can pick QRESYNC/CONDSTORE
/// enumeration, and ENABLEs QRESYNC on connect: RFC 7162 requires ENABLE
/// before the QRESYNC SELECT parameter.
pub struct ImapClient {
    inner: Inner,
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
    /// How many UIDs one window of a round's `UID SEARCH` covers.
    pub(crate) search_window: NonZeroU32,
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
    /// Opens a direct IMAP connection to `server`, with no `ID` and the
    /// advertised `SASL-IR`: what a test server needs.
    #[cfg(test)]
    pub fn connect(server: &Url, tls: &Tls, starttls: bool, sasl: Option<Sasl>) -> Result<Self> {
        Self::open(&ImapAccount {
            server: server.clone(),
            tls: tls.clone(),
            starttls,
            sasl,
            proxy: Proxy::None,
            sasl_ir: None,
            auto_id: None,
            search_window: NonZeroU32::new(SEARCH_WINDOW).expect("a non-zero default"),
        })
    }

    /// Opens the IMAP connection: proxy, TCP/TLS, greeting, SASL, `ID`.
    ///
    /// QRESYNC counts only once `ENABLED` names it: iCloud advertises it,
    /// answers a bare OK, then reports no change. Debug builds drop it under
    /// `NEVEREST_IMAP_NO_QRESYNC`, for band-head tests.
    pub fn open(account: &ImapAccount) -> Result<Self> {
        let opening = account.clone();
        let opts = ImapClientStdConnectOptions {
            tls: account.tls.clone(),
            proxy: account.proxy.clone(),
            sasl: account.sasl.clone(),
            session: ImapSessionOpenOptions {
                starttls: account.starttls,
                auto_id: account.auto_id.clone(),
                sasl_ir: account.sasl_ir,
                ..Default::default()
            },
        };
        let (inner, mut capabilities) = Inner::connect(&account.server, opts)?;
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
            search_window: account.search_window,
        };
        if client.capabilities.contains(&Capability::QResync) {
            let condstore = CapabilityEnable::CondStore;
            let qresync = CapabilityEnable::from(
                Atom::try_from("QRESYNC").expect("`QRESYNC` is a valid IMAP atom"),
            );
            let caps = Vec1::try_from(vec![condstore, qresync]).expect("two is non-empty");
            let enabled = client.inner.enable(caps)?.unwrap_or_default();
            client.qresync = enabled
                .iter()
                .any(|cap| cap.to_string().eq_ignore_ascii_case("QRESYNC"));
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

    /// Whether the server takes `UID MOVE`: it advertises MOVE (RFC 6851) or
    /// IMAP4rev2 (RFC 9051, where the command is built in).
    pub fn supports_move(&self) -> bool {
        supports_move(&self.capabilities)
    }

    /// A QRESYNC `SELECT (QRESYNC (uid_validity highest_mod_seq))`: the server
    /// returns only what changed since `highest_mod_seq` plus vanished UIDs.
    pub fn select_delta(
        &mut self,
        mailbox: Mailbox<'static>,
        uid_validity: NonZeroU32,
        highest_mod_seq: u64,
    ) -> Result<ImapOutput<ImapMailboxSelectData>> {
        Ok(self
            .inner
            .select_qresync(mailbox, uid_validity, highest_mod_seq, &self.capabilities)?)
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
        self.inner.noop()?;
        Ok(())
    }
}

/// Whether `capabilities` carry `UID EXPUNGE` (UIDPLUS or IMAP4rev2).
///
/// imap-types names no IMAP4rev2 variant, so the atom is matched
/// case-insensitively (RFC 9051 §7.2.2).
fn supports_uid_expunge(capabilities: &[Capability<'_>]) -> bool {
    capabilities.iter().any(|capability| {
        *capability == Capability::UidPlus
            || capability.to_string().eq_ignore_ascii_case("IMAP4rev2")
    })
}

/// Whether `capabilities` carry `UID MOVE` (MOVE or IMAP4rev2).
///
/// imap-types names no IMAP4rev2 variant, so the atom is matched
/// case-insensitively (RFC 9051 §7.2.2).
fn supports_move(capabilities: &[Capability<'_>]) -> bool {
    capabilities.iter().any(|capability| {
        *capability == Capability::Move || capability.to_string().eq_ignore_ascii_case("IMAP4rev2")
    })
}

impl Deref for ImapClient {
    type Target = Inner;

    fn deref(&self) -> &Self::Target {
        &self.inner
    }
}

impl DerefMut for ImapClient {
    fn deref_mut(&mut self) -> &mut Self::Target {
        &mut self.inner
    }
}

/// How many UIDs one window of a round's `UID SEARCH` covers by default.
pub const SEARCH_WINDOW: u32 = 5_000;

/// The window `imap.search-window` names, its default where absent.
///
/// Zero and above 65,535 are refused: the window rides a `UID SEARCH`
/// sequence set, which a `u32` UID bounds.
pub fn search_window(configured: Option<u32>) -> Result<NonZeroU32> {
    let window = configured.unwrap_or(SEARCH_WINDOW);
    if window == 0 || window > u16::MAX as u32 {
        bail!("imap.search-window is from 1 to 65,535, not {window}");
    }
    Ok(NonZeroU32::new(window).expect("checked above"))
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
    use super::*;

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

    #[test]
    fn a_search_window_is_defaulted_and_bounded() {
        assert_eq!(search_window(None).unwrap().get(), SEARCH_WINDOW);
        assert_eq!(search_window(Some(1)).unwrap().get(), 1);
        assert_eq!(search_window(Some(65_535)).unwrap().get(), 65_535);
        assert!(search_window(Some(0)).is_err());
        assert!(search_window(Some(65_536)).is_err());
    }
}
