//! # DAV authentication
//!
//! Turns the `auth` table of a DAV source into the `Authorization` header
//! value io-webdav sends, its secret resolved.

use anyhow::Result;
use io_http::{rfc6750::bearer::HttpAuthBearer, rfc7617::basic::HttpAuthBasic};
use pimalaya_config::secret::SecretResolver;
use secrecy::{ExposeSecret, SecretString};

use crate::config::dav::DavAuthConfig;

impl DavAuthConfig {
    /// Resolves the configured secret into the whole `Authorization` value,
    /// `None` for a source sending none.
    ///
    /// The resolver keeps an account's CardDAV and CalDAV sides, which
    /// usually name one password entry, from unlocking it twice. It runs
    /// where the account is built ([`crate::account`]), never per connection.
    pub fn try_into_dav_auth(self, resolver: &mut SecretResolver) -> Result<Option<SecretString>> {
        let value = match self {
            Self::None => return Ok(None),
            Self::Basic { username, password } => {
                let password = resolver.resolve(password)?;
                HttpAuthBasic::new(username, password.expose_secret()).to_authorization()
            }
            Self::Bearer { token } => {
                let token = resolver.resolve(token)?;
                HttpAuthBearer::new(token.expose_secret()).to_authorization()
            }
        };

        Ok(Some(SecretString::from(value)))
    }
}
