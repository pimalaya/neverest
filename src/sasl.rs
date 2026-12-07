//! # SASL
//!
//! Turns the `sasl` tables into the runtime [`Sasl`] credentials IMAP and
//! SMTP authenticate with, and draws the SCRAM client nonce of each
//! connection.

use anyhow::Result;
use io_sasl::{
    login::SaslLoginCreds, mechanism::Sasl, rfc4505::anonymous::SaslAnonymousCreds,
    rfc4616::plain::SaslPlainCreds, rfc5801::SaslGs2ChannelBinding, rfc5802::SaslScramCreds,
    rfc7628::oauthbearer::SaslOauthbearerCreds, xoauth2::SaslXoauth2Creds,
};
use pimalaya_config::secret::SecretResolver;
use rand::{RngExt, distr::Alphanumeric, rng};

use crate::config::sasl::SaslConfig;

impl SaslConfig {
    /// Resolves the SASL config into a runtime [`Sasl`].
    ///
    /// `host` and `port` come from the live server URL and only OAUTHBEARER
    /// uses them, in the GS2 header. The resolver keeps an account's IMAP
    /// and SMTP tables, which usually name one entry, from unlocking twice.
    pub fn try_into_sasl(
        self,
        host: impl ToString,
        port: u16,
        resolver: &mut SecretResolver,
    ) -> Result<Sasl> {
        Ok(match self {
            SaslConfig::Anonymous(c) => Sasl::Anonymous(SaslAnonymousCreds { message: c.message }),
            SaslConfig::Login(c) => Sasl::Login(SaslLoginCreds {
                username: c.username,
                password: resolver.resolve(c.password)?,
            }),
            SaslConfig::Plain(c) => Sasl::Plain(SaslPlainCreds {
                authzid: c.authzid,
                authcid: c.authcid,
                passwd: resolver.resolve(c.passwd)?,
            }),
            SaslConfig::Oauthbearer(c) => Sasl::Oauthbearer(SaslOauthbearerCreds {
                username: c.username,
                host: host.to_string(),
                port,
                token: resolver.resolve(c.token)?,
            }),
            SaslConfig::Xoauth2(c) => Sasl::Xoauth2(SaslXoauth2Creds {
                username: c.username,
                token: resolver.resolve(c.token)?,
            }),
            SaslConfig::ScramSha256(c) => Sasl::ScramSha256(SaslScramCreds {
                username: c.username,
                password: resolver.resolve(c.password)?,
                nonce: Vec::new(),
                channel_binding: SaslGs2ChannelBinding::Unsupported,
            }),
        })
    }
}

/// `sasl` with a SCRAM-SHA-256 client nonce of its own when it carries none.
///
/// 24 alphanumeric octets, printable ASCII without a comma (RFC 5802), drawn
/// where each connection opens: an account resolved once opens several.
pub fn with_client_nonce(sasl: Sasl) -> Sasl {
    match sasl {
        Sasl::ScramSha256(creds) if creds.nonce.is_empty() => {
            let nonce = rng().sample_iter(Alphanumeric).take(24).collect();
            Sasl::ScramSha256(SaslScramCreds { nonce, ..creds })
        }
        sasl => sasl,
    }
}

#[cfg(test)]
mod tests {
    use io_sasl::{mechanism::Sasl, rfc5801::SaslGs2ChannelBinding, rfc5802::SaslScramCreds};
    use secrecy::SecretString;

    use crate::sasl::with_client_nonce;

    fn scram(nonce: &[u8]) -> Sasl {
        Sasl::ScramSha256(SaslScramCreds {
            username: String::from("u"),
            password: SecretString::from("p"),
            nonce: nonce.to_vec(),
            channel_binding: SaslGs2ChannelBinding::Unsupported,
        })
    }

    fn nonce(sasl: Sasl) -> Vec<u8> {
        match sasl {
            Sasl::ScramSha256(creds) => creds.nonce,
            sasl => panic!("{sasl:?}"),
        }
    }

    /// Two connections of one account each draw a nonce of their own,
    /// printable and without a comma (RFC 5802 section 5.1).
    #[test]
    fn each_connection_draws_its_own_nonce() {
        let first = nonce(with_client_nonce(scram(b"")));
        let second = nonce(with_client_nonce(scram(b"")));

        assert_eq!(first.len(), 24);
        assert!(first.iter().all(u8::is_ascii_alphanumeric), "{first:?}");
        assert_ne!(first, second);
    }

    /// A nonce the credentials carry is kept.
    #[test]
    fn a_given_nonce_is_kept() {
        assert_eq!(nonce(with_client_nonce(scram(b"given"))), b"given");
    }
}
