//! # IMAP client
//!
//! Wrapper around neverest's [`ImapHost`], opened once per connection by the
//! sync engine and reached from the sibling `backend` adapter through the
//! [`Deref`]/[`DerefMut`] passthrough. Construction takes the already-resolved
//! connect arguments, so this module stays config-agnostic.

use std::{
    collections::BTreeMap,
    ops::{Deref, DerefMut},
    sync::{Arc, Mutex},
};

use anyhow::{Result, anyhow};
use io_imap::{
    client::error::ImapClientError,
    pim::ImapPimConfig,
    session::{ImapSessionOpenError, ImapSessionOpenOptions, ImapSessionTransport},
    types::{
        IntoStatic,
        core::{IString, NString},
        response::Capability,
    },
};
use io_pim::sasl::PimSasl;
use io_sasl::mechanism::Sasl;
use log::warn;
use pimalaya_config::secret::Secret;
use secrecy::SecretString;

use crate::{
    account::ImapAccount,
    config::imap::ImapIdConfig,
    imap::{
        host::ImapHost,
        write::{MovePlan, move_plan},
    },
};

/// Live IMAP client over io-imap's binding on neverest's own host.
///
/// It keeps what the server stated when the connection opened, so the sync
/// picks its listings and its writes even once the connection is lost.
pub struct ImapClient {
    inner: ImapHost,
    capabilities: Vec<Capability<'static>>,
    /// Whether the server enabled QRESYNC, its `ENABLED` naming it: what an
    /// incremental `SELECT` and the delta heads stand on.
    qresync: bool,
    /// The `UIDVALIDITY` each mailbox was listed under, one map for the
    /// connections of a pool.
    pub(super) listed: Arc<Mutex<BTreeMap<String, u32>>>,
    /// The `UIDVALIDITY` the mailbox selected stated, `None` when it stated
    /// none or a listing selected it.
    pub(super) validity: Option<u32>,
}

impl ImapClient {
    /// Opens the IMAP connection: proxy, TCP/TLS, greeting, SASL, `ID`,
    /// `ENABLE`.
    ///
    /// QRESYNC counts only once `ENABLED` names it: iCloud advertises it,
    /// answers a bare OK, then reports no change. Debug builds drop it under
    /// `NEVEREST_IMAP_NO_QRESYNC`, for band-head tests.
    pub fn open(account: &ImapAccount) -> Result<Self> {
        let dropped =
            cfg!(debug_assertions) && std::env::var_os("NEVEREST_IMAP_NO_QRESYNC").is_some();
        let (sasl, secret) = match &account.sasl {
            Some(sasl) => {
                let (sasl, secret) = split_sasl(sasl)?;
                (Some(sasl), secret)
            }
            None => (None, None),
        };
        let config = ImapPimConfig {
            transport: ImapSessionTransport::from_url(&account.server)
                .map_err(ImapClientError::from)?,
            session: ImapSessionOpenOptions {
                starttls: account.starttls,
                auto_id: account.auto_id.clone(),
                sasl_ir: account.sasl_ir,
                alpn: account.alpn.clone(),
                qresync: !dropped,
                ..Default::default()
            },
            sasl,
            sort_fallback: None,
        };

        let inner = ImapHost::connect(config, account.net.clone(), secret.map(Secret::Raw))?;
        let mut client = Self {
            inner,
            capabilities: Vec::new(),
            qresync: false,
            listed: Default::default(),
            validity: None,
        };
        client.stated();
        Ok(client)
    }

    /// Reopens the connection as it first opened, nothing selected.
    pub fn reconnect(&mut self) -> Result<()> {
        self.inner.reopen()?;
        self.stated();
        Ok(())
    }

    /// Shares the listings of `primary`, the connection of the pool they run
    /// on.
    pub fn follow(&mut self, primary: &Self) {
        self.listed = Arc::clone(&primary.listed);
    }

    /// Reads what the server stated when the connection opened.
    fn stated(&mut self) {
        if let Some(session) = self.inner.live() {
            self.capabilities = session.capability.clone();
            self.qresync = session.qresync;
        }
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
}

/// The mechanism and the password or token of `sasl`, which io-pim keeps
/// apart.
fn split_sasl(sasl: &Sasl) -> Result<(PimSasl, Option<SecretString>)> {
    Ok(match sasl {
        Sasl::Anonymous(creds) => (PimSasl::Anonymous(creds.message.clone()), None),
        Sasl::Login(creds) => {
            let sasl = PimSasl::Login(creds.username.clone());
            (sasl, Some(creds.password.clone()))
        }
        Sasl::Plain(creds) => {
            let sasl = PimSasl::Plain {
                authzid: creds.authzid.clone(),
                authcid: creds.authcid.clone(),
            };
            (sasl, Some(creds.passwd.clone()))
        }
        Sasl::Oauthbearer(creds) => {
            let sasl = PimSasl::Oauthbearer(creds.username.clone());
            (sasl, Some(creds.token.clone()))
        }
        Sasl::Xoauth2(creds) => {
            let sasl = PimSasl::Xoauth2(creds.username.clone());
            (sasl, Some(creds.token.clone()))
        }
        Sasl::ScramSha256(creds) => {
            let sasl = PimSasl::ScramSha256(creds.username.clone());
            (sasl, Some(creds.password.clone()))
        }
        sasl => {
            let mechanism = ImapSessionOpenError::UnsupportedMechanism(sasl.mechanism());
            return Err(ImapClientError::from(mechanism).into());
        }
    })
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
    use io_imap::types::core::Atom;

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
}
