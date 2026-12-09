//! # Runtime account
//!
//! The endpoints a run connects to, with every secret already resolved.
//! [`crate::config`] says where a credential comes from, an [`Account`]
//! holds the value itself, so nothing below this module spawns a process
//! to authenticate.
//!
//! Resolution happens once per run through one shared
//! [`pimalaya_config::secret::SecretResolver`] ([`Secrets`]), not once per
//! opened connection: a command named by several endpoints runs once.
//!
//! Each endpoint resolves the [`NetView`] its connections open with: its
//! TLS and proxy tables as one profile, the deadlines of its protocol. The
//! view lives for the run, every connection's catalogue borrowing it.
//!
//! A failure is kept per endpoint ([`Account::get`] raises it) rather than
//! failing the whole resolution, a stale entry for calendars being no
//! reason to leave mail unsynced. Values are never re-read, which is exact
//! for a one-shot run; a daemon would resolve a new account.
//!
//! None of these types derive `Debug`: what they hold is exactly what must
//! not reach a log line.

use std::{
    collections::HashMap,
    sync::{
        Arc,
        atomic::{AtomicU64, Ordering},
    },
    time::{Duration, Instant, SystemTime},
};

use anyhow::{Context, Result, bail};
use io_free::run::Run;
use io_free_hosts::net::view::NetView;
#[cfg(feature = "imap")]
use io_imap::types::core::{IString, NString};
#[cfg(any(feature = "imap", feature = "smtp"))]
use io_sasl::mechanism::Sasl;
use log::debug;
use pimalaya_cli::error::CodedError;
use pimalaya_config::{
    net::{ProxyConfig, TlsConfig, profile_view},
    secret::{Secret, SecretResolver},
};
use secrecy::SecretString;
#[cfg(any(
    feature = "imap",
    feature = "smtp",
    feature = "carddav",
    feature = "caldav"
))]
use url::Url;

#[cfg(feature = "smtp")]
use crate::config::smtp::SmtpConfig;
#[cfg(any(feature = "carddav", feature = "caldav"))]
use crate::dav::client::DavKind;
#[cfg(any(
    feature = "msgraph",
    feature = "gpeople",
    feature = "gcal",
    feature = "gmail"
))]
use crate::http::READ_TIMEOUT;
#[cfg(feature = "msgraph")]
use crate::msgraph::client::{GraphKind, SeriesClips, SizeHints};
#[cfg(any(
    feature = "imap",
    feature = "smtp",
    feature = "carddav",
    feature = "caldav"
))]
use crate::{app::net::NET_TIMEOUT, server::server_url};
use crate::{
    app::{boot, net},
    config::{
        AccountConfig,
        source::{SourceBackendConfig, SourceConfig},
    },
    error::{ErrorCode, Failure},
    throttle::Throttle,
};

/// An account's endpoints, resolved once for the run.
///
/// Read by name through [`Account::get`], where a failed endpoint raises
/// its error, so one broken credential stops one source and not the whole
/// account.
pub struct Account {
    /// Every endpoint declared, keyed by the name that is its pimdir source id.
    ///
    /// A failure is kept as its rendered message: an endpoint is read once
    /// per source syncing against it, and an error carrying a cause chain
    /// cannot be handed out twice.
    endpoints: HashMap<String, Result<SourceAccount, Failure>>,
}

impl Account {
    /// Resolves every declared endpoint, spawning each secret command once.
    ///
    /// Fails only when the endpoints cannot be enumerated at all, a failed
    /// endpoint being kept for [`Account::get`] and counted in the notice,
    /// so a lost one does not read as clean. The wait is a locked agent.
    pub fn resolve(config: &AccountConfig) -> Result<Self> {
        Self::resolve_waiting(config, crate::throttle::MAX_WAIT)
    }

    /// [`Account::resolve`], each source waiting at most `max_wait` at once
    /// on a throttling provider (`sync --max-wait`).
    pub fn resolve_waiting(config: &AccountConfig, max_wait: Duration) -> Result<Self> {
        let endpoints = config.endpoints()?;
        let proxy = config.proxy.as_ref();
        let mut secrets = Secrets::new();
        let endpoints: HashMap<_, _> = endpoints
            .into_iter()
            .map(|(name, config)| {
                let resolved =
                    SourceAccount::resolve_with(&name, &config, proxy, &mut secrets, max_wait)
                        .map_err(|err| Failure::of(&err));
                (name, resolved)
            })
            .collect();

        match endpoints.values().filter(|end| end.is_err()).count() {
            0 => crate::notice::print("Resolved credentials"),
            failed => {
                crate::notice::print(format!("Resolved credentials, {failed} endpoint(s) failed"))
            }
        }

        Ok(Self { endpoints })
    }

    /// The endpoint named `name`, raising what its resolution failed with.
    pub fn get(&self, name: &str) -> Result<SourceAccount> {
        match self.endpoints.get(name) {
            Some(Ok(account)) => Ok(account.clone()),
            Some(Err(failure)) => Err(failure.to_error()),
            None => bail!("This account declares no endpoint named {name}"),
        }
    }

    /// The endpoints that gave up after being throttled this run, with
    /// until when, by name.
    pub fn throttled(&self) -> Vec<(String, SystemTime)> {
        let mut throttled: Vec<_> = self
            .endpoints
            .iter()
            .filter_map(|(name, account)| {
                let until = account.as_ref().ok()?.throttle.gave_up()?;
                Some((name.clone(), until))
            })
            .collect();
        throttled.sort();
        throttled
    }

    /// The octets each endpoint that received any received this run, by
    /// name: the bodies and the meta of its listings, not the wire's own.
    pub fn downloaded(&self) -> Vec<(String, u64)> {
        let mut downloaded: Vec<_> = self
            .endpoints
            .iter()
            .filter_map(|(name, account)| {
                let bytes = account.as_ref().ok()?.downloaded.load(Ordering::Relaxed);
                (bytes > 0).then(|| (name.clone(), bytes))
            })
            .collect();
        downloaded.sort();
        downloaded
    }

    /// The open Graph series each endpoint read from a floor later than
    /// their start, as (endpoint, collection, id, floor), sorted.
    #[cfg(feature = "msgraph")]
    pub fn clipped(&self) -> Vec<(String, String, String, String)> {
        let mut clipped: Vec<_> = self
            .endpoints
            .iter()
            .filter_map(|(name, account)| match &account.as_ref().ok()?.backend {
                SourceAccountBackend::Msgraph(msgraph) => Some((name, msgraph.clips.noted())),
                #[allow(unreachable_patterns)]
                _ => None,
            })
            .flat_map(|(name, clips)| {
                clips
                    .into_iter()
                    .map(|(collection, id, since)| (name.clone(), collection, id, since))
            })
            .collect();
        clipped.sort();
        clipped
    }
}

/// One endpoint with every secret resolved: what a connection opens from.
#[derive(Clone)]
pub struct SourceAccount {
    /// The backend to connect to, with its credential.
    pub backend: SourceAccountBackend,
    /// The send channel this endpoint declares, if any.
    #[cfg(feature = "smtp")]
    pub smtp: Option<SmtpAccount>,
    /// How the endpoint answers its provider's throttling, shared by every
    /// connection opened from it.
    pub throttle: Arc<Throttle>,
    /// The octets of bodies and meta the run received from the endpoint,
    /// counted across every connection opened from it.
    pub downloaded: Arc<AtomicU64>,
}

impl SourceAccount {
    /// Resolves one endpoint, so endpoints naming one command spawn it once.
    ///
    /// Its throttle waits at most `max_wait` at once, and paces Gmail, which
    /// meters each user by the second and the minute; other providers are
    /// followed only when they refuse. `proxy` is the account's.
    fn resolve_with(
        name: &str,
        config: &SourceConfig,
        proxy: Option<&ProxyConfig>,
        secrets: &mut Secrets,
        max_wait: Duration,
    ) -> Result<Self> {
        let backend = SourceAccountBackend::resolve(&config.backend, proxy, secrets)
            .with_context(|| format!("Resolve the credentials of {name}"))?;

        #[cfg(feature = "smtp")]
        let smtp = config
            .smtp
            .as_ref()
            .map(|smtp| SmtpAccount::resolve_with(smtp, proxy, secrets))
            .transpose()
            .with_context(|| format!("Resolve the send credentials of {name}"))?;

        #[cfg(feature = "gmail")]
        let throttle = match &backend {
            SourceAccountBackend::Gmail(gmail) => Throttle::paced_per_minute(
                name,
                crate::gmail::client::UNITS_PER_SECOND,
                gmail.run.settings.units_per_minute,
            ),
            #[allow(unreachable_patterns)]
            _ => Throttle::new(name),
        };
        #[cfg(not(feature = "gmail"))]
        let throttle = Throttle::new(name);

        Ok(Self {
            backend,
            #[cfg(feature = "smtp")]
            smtp,
            throttle: Arc::new(throttle.waiting(max_wait)),
            downloaded: Arc::new(AtomicU64::new(0)),
        })
    }
}

/// The resolved [`SourceBackendConfig`]: one variant per compiled-in
/// backend, holding exactly what its `connect` takes.
#[derive(Clone)]
pub enum SourceAccountBackend {
    #[cfg(feature = "imap")]
    Imap(ImapAccount),
    #[cfg(any(feature = "carddav", feature = "caldav"))]
    Dav(DavAccount),
    #[cfg(feature = "msgraph")]
    Msgraph(MsgraphAccount),
    #[cfg(feature = "gpeople")]
    Gpeople(GoogleAccount),
    #[cfg(feature = "gcal")]
    Gcal(GoogleAccount),
    #[cfg(feature = "gmail")]
    Gmail(GmailAccount),
    /// Keeps the type inhabited when no backend is compiled in.
    ///
    /// Never constructed: resolution refuses every backend first.
    #[cfg(not(any(
        feature = "imap",
        feature = "msgraph",
        feature = "carddav",
        feature = "caldav",
        feature = "gpeople",
        feature = "gcal",
        feature = "gmail"
    )))]
    #[allow(dead_code)]
    Unavailable,
}

impl SourceAccountBackend {
    /// Resolves a backend configuration, refusing one this build cannot
    /// open rather than letting it fail at connect.
    ///
    /// Its proxy is its own, else `account_proxy`, else the environment's,
    /// read when a connection opens.
    #[cfg_attr(
        not(any(
            feature = "imap",
            feature = "msgraph",
            feature = "carddav",
            feature = "caldav",
            feature = "gpeople",
            feature = "gcal",
            feature = "gmail"
        )),
        allow(unused_variables)
    )]
    fn resolve(
        config: &SourceBackendConfig,
        account_proxy: Option<&ProxyConfig>,
        secrets: &mut Secrets,
    ) -> Result<Self> {
        #[cfg(any(
            feature = "imap",
            feature = "msgraph",
            feature = "carddav",
            feature = "caldav",
            feature = "gpeople",
            feature = "gcal",
            feature = "gmail"
        ))]
        let net = |tls: &TlsConfig, secrets: &mut Secrets, read_timeout| {
            net_view(tls, config.proxy().or(account_proxy), secrets, read_timeout)
        };

        match config {
            #[cfg(feature = "imap")]
            SourceBackendConfig::Imap(config) => {
                let alpn = config
                    .alpn
                    .clone()
                    .unwrap_or_else(io_imap::session::default_alpn);
                let server = server_url(&config.server, "imaps")?;
                let sasl = config
                    .sasl
                    .clone()
                    .map(|sasl| {
                        let host = server.host_str().unwrap_or_default();
                        let port = server
                            .port()
                            .unwrap_or_else(|| io_imap::session::default_port(server.scheme()));
                        sasl.try_into_sasl(host, port, secrets)
                    })
                    .transpose()?;

                Ok(Self::Imap(ImapAccount {
                    server,
                    alpn,
                    starttls: config.starttls,
                    sasl,
                    net: net(&config.tls, secrets, NET_TIMEOUT)?,
                    sasl_ir: config.sasl_ir,
                    auto_id: crate::imap::client::auto_id(&config.id)?,
                }))
            }
            #[cfg(feature = "carddav")]
            SourceBackendConfig::Carddav(config) => Ok(Self::Dav(DavAccount {
                kind: DavKind::Card,
                endpoint: DavEndpoint::of(config.server.as_deref(), config.home.as_deref())?,
                alpn: config.alpn.clone(),
                auth: config.auth.clone().try_into_dav_auth(secrets)?,
                net: net(&config.tls, secrets, NET_TIMEOUT)?,
            })),
            #[cfg(feature = "caldav")]
            SourceBackendConfig::Caldav(config) => Ok(Self::Dav(DavAccount {
                kind: DavKind::Cal,
                endpoint: DavEndpoint::of(config.server.as_deref(), config.home.as_deref())?,
                alpn: config.alpn.clone(),
                auth: config.auth.clone().try_into_dav_auth(secrets)?,
                net: net(&config.tls, secrets, NET_TIMEOUT)?,
            })),
            #[cfg(feature = "msgraph")]
            SourceBackendConfig::Msgraph(config) => Ok(Self::Msgraph(MsgraphAccount {
                kind: GraphKind::Mail,
                token: secrets.resolve(&config.auth.token)?,
                user_id: config.user_id.clone(),
                alpn: config.alpn.clone(),
                sizes: SizeHints::default(),
                clips: SeriesClips::default(),
                net: net(&config.tls, secrets, READ_TIMEOUT)?,
            })),
            #[cfg(feature = "msgraph")]
            SourceBackendConfig::MsgraphContacts(config) => Ok(Self::Msgraph(MsgraphAccount {
                kind: GraphKind::Contacts,
                token: secrets.resolve(&config.auth.token)?,
                user_id: config.user_id.clone(),
                alpn: config.alpn.clone(),
                sizes: SizeHints::default(),
                clips: SeriesClips::default(),
                net: net(&config.tls, secrets, READ_TIMEOUT)?,
            })),
            #[cfg(feature = "msgraph")]
            SourceBackendConfig::MsgraphCalendar(config) => Ok(Self::Msgraph(MsgraphAccount {
                kind: GraphKind::Calendar,
                token: secrets.resolve(&config.auth.token)?,
                user_id: config.user_id.clone(),
                alpn: config.alpn.clone(),
                sizes: SizeHints::default(),
                clips: SeriesClips::default(),
                net: net(&config.tls, secrets, READ_TIMEOUT)?,
            })),
            #[cfg(feature = "gpeople")]
            SourceBackendConfig::Gpeople(config) => Ok(Self::Gpeople(GoogleAccount {
                token: secrets.resolve(&config.auth.token)?,
                alpn: config.alpn.clone(),
                net: net(&config.tls, secrets, READ_TIMEOUT)?,
                #[cfg(feature = "gcal")]
                listed: Default::default(),
            })),
            #[cfg(feature = "gcal")]
            SourceBackendConfig::Gcal(config) => Ok(Self::Gcal(GoogleAccount {
                token: secrets.resolve(&config.auth.token)?,
                alpn: config.alpn.clone(),
                net: net(&config.tls, secrets, READ_TIMEOUT)?,
                listed: Default::default(),
            })),
            #[cfg(feature = "gmail")]
            SourceBackendConfig::Gmail(config) => {
                let settings = crate::gmail::run::GmailSettings::new(
                    config.batch_size,
                    config.batches_in_flight,
                    config.units_per_minute,
                )?;
                Ok(Self::Gmail(GmailAccount {
                    token: secrets.resolve(&config.auth.token)?,
                    user_id: config.user_id.clone(),
                    alpn: config.alpn.clone(),
                    net: net(&config.tls, secrets, READ_TIMEOUT)?,
                    run: Arc::new(crate::gmail::run::GmailRun::new(settings)),
                }))
            }
            SourceBackendConfig::Jmap(_) => {
                bail!("A JMAP source parses but cannot be opened yet")
            }
            #[allow(unreachable_patterns)]
            config => Err(backend_not_built(config.feature())),
        }
    }
}

/// The failure of a source whose backend this build leaves out, coded
/// `backend-not-built` and naming the cargo feature.
///
/// Its table still loads, so one file serves every build.
fn backend_not_built(feature: &str) -> anyhow::Error {
    let message = format!(
        "This build leaves out the `{feature}` backend, rebuild with `--features {feature}`"
    );
    CodedError::new(ErrorCode::BackendNotBuilt, message).into()
}

/// A resolved IMAP endpoint: the arguments of an IMAP session open.
#[cfg(feature = "imap")]
#[derive(Clone)]
pub struct ImapAccount {
    /// The server URL, a configured bare authority already read as one.
    pub server: Url,
    /// The protocols offered through ALPN.
    pub alpn: Vec<String>,
    /// Whether a cleartext connection is upgraded through STARTTLS.
    pub starttls: bool,
    /// The credential to authenticate with, `None` if preauthenticated.
    pub sasl: Option<Sasl>,
    /// The settings its connections open with: TLS, proxy, deadlines.
    pub net: &'static NetView,
    /// Whether the SASL initial response rides the `AUTHENTICATE` command,
    /// `None` following the advertised `SASL-IR`.
    pub sasl_ir: Option<bool>,
    /// The parameters of the `ID` sent after authentication, `None` sending
    /// none.
    pub auto_id: Option<Vec<(IString<'static>, NString<'static>)>>,
}

/// A resolved DAV endpoint, `kind` telling CardDAV and CalDAV apart.
#[cfg(any(feature = "carddav", feature = "caldav"))]
#[derive(Clone)]
pub struct DavAccount {
    /// Which home set the session discovers, or is given.
    pub kind: DavKind,
    /// Where the session starts.
    pub endpoint: DavEndpoint,
    /// The protocols offered through ALPN.
    pub alpn: Vec<String>,
    /// The whole `Authorization` value every request carries, `None`
    /// sending none.
    pub auth: Option<SecretString>,
    /// The settings its connections open with: TLS, proxy, deadlines.
    pub net: &'static NetView,
}

/// Where a DAV session starts: an entry point it discovers the home set
/// from, or the home set itself.
#[cfg(any(feature = "carddav", feature = "caldav"))]
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum DavEndpoint {
    /// The DAV entry point, a configured authority already read as a URL.
    Server(Url),
    /// The home set, where the session lists its collections.
    Home(Url),
}

#[cfg(any(feature = "carddav", feature = "caldav"))]
impl DavEndpoint {
    /// The endpoint a table names: its `home` when it has one, else its
    /// `server`, read as `https://` when bare.
    pub fn of(server: Option<&str>, home: Option<&str>) -> Result<Self> {
        if let Some(home) = home {
            crate::server::ascii_host(home)?;
            let url =
                Url::parse(home).with_context(|| format!("Read the home set `{home}` as a URL"))?;
            return Ok(Self::Home(url));
        }

        match server {
            Some(server) => Ok(Self::Server(server_url(server, "https")?)),
            None => bail!("A DAV source needs `server`, or the `home` set it lists"),
        }
    }

    /// The URL the session connects to.
    pub fn url(&self) -> &Url {
        match self {
            Self::Server(url) | Self::Home(url) => url,
        }
    }
}

/// A resolved Microsoft Graph endpoint.
#[cfg(feature = "msgraph")]
#[derive(Clone)]
pub struct MsgraphAccount {
    /// Which domain the session syncs.
    pub kind: GraphKind,
    /// The OAuth 2.0 bearer token, as the configured command printed it.
    pub token: SecretString,
    /// The mailbox owner, `me` for the authenticated user.
    pub user_id: String,
    /// The protocols offered through ALPN.
    pub alpn: Vec<String>,
    /// The message sizes its listings stated, shared by its connections.
    pub sizes: SizeHints,
    /// The open series its connections read from a floor later than their
    /// start, for the run's report.
    pub clips: SeriesClips,
    /// The settings its connections open with: TLS, proxy, deadlines.
    pub net: &'static NetView,
}

/// A resolved Google endpoint, People or Calendar.
#[cfg(any(feature = "gpeople", feature = "gcal"))]
#[derive(Clone)]
pub struct GoogleAccount {
    /// The OAuth 2.0 bearer token, as the configured command printed it.
    pub token: SecretString,
    /// The protocols offered through ALPN.
    pub alpn: Vec<String>,
    /// The settings its connections open with: TLS, proxy, deadlines.
    pub net: &'static NetView,
    /// The series the Calendar listings returned whole, shared by the
    /// connections, so their bodies are read with no request.
    #[cfg(feature = "gcal")]
    pub listed: crate::gcal::client::Listed,
}

/// A resolved Gmail endpoint.
#[cfg(feature = "gmail")]
#[derive(Clone)]
pub struct GmailAccount {
    /// The OAuth 2.0 bearer token, as the configured command printed it.
    pub token: SecretString,
    /// The mailbox owner, `me` for the authenticated user.
    pub user_id: String,
    /// The protocols offered through ALPN.
    pub alpn: Vec<String>,
    /// The settings its connections open with: TLS, proxy, deadlines.
    pub net: &'static NetView,
    /// What the source's connections share for the run: its batch
    /// settings and gate, its caches, its history.
    pub run: Arc<crate::gmail::run::GmailRun>,
}

/// A resolved SMTP submission channel: the arguments of a session open.
#[cfg(feature = "smtp")]
#[derive(Clone)]
pub struct SmtpAccount {
    /// The submission server URL, a configured authority read as one.
    pub server: Url,
    /// The protocols offered through ALPN.
    pub alpn: Vec<String>,
    /// Whether a cleartext connection is upgraded through STARTTLS.
    pub starttls: bool,
    /// The credential to authenticate with, `None` for an open relay.
    pub sasl: Option<Sasl>,
    /// The settings its connections open with: TLS, proxy, deadlines.
    pub net: &'static NetView,
}

#[cfg(feature = "smtp")]
impl SmtpAccount {
    /// Resolves a send channel on its own, for the submission tests.
    #[cfg(test)]
    pub fn resolve(config: &SmtpConfig) -> Result<Self> {
        Self::resolve_with(config, None, &mut Secrets::new())
    }

    /// Resolves a send channel, spawning nothing when it shares its source's
    /// credential, through its own proxy, else `proxy`, the account's.
    fn resolve_with(
        config: &SmtpConfig,
        proxy: Option<&ProxyConfig>,
        secrets: &mut Secrets,
    ) -> Result<Self> {
        let server = server_url(&config.server, "smtps")?;
        let alpn = config
            .alpn
            .clone()
            .unwrap_or_else(io_smtp::session::transport::default_alpn);
        let sasl = config
            .sasl
            .clone()
            .map(|sasl| {
                let host = server.host_str().unwrap_or_default();
                let port = server
                    .port()
                    .unwrap_or_else(|| io_smtp::session::transport::default_port(server.scheme()));
                sasl.try_into_sasl(host, port, secrets)
            })
            .transpose()?;

        Ok(Self {
            server,
            alpn,
            starttls: config.starttls,
            sasl,
            net: net_view(
                &config.tls,
                config.proxy.as_ref().or(proxy),
                secrets,
                NET_TIMEOUT,
            )?,
        })
    }
}

#[cfg(all(
    test,
    unix,
    feature = "imap",
    feature = "smtp",
    feature = "carddav",
    feature = "caldav"
))]
mod tests {
    use std::{env::temp_dir, fs, process};

    use io_free::net::connect::NetProfile;
    use io_free_hosts::net::proxy::NetProxy;

    use super::{Account, SourceAccountBackend};
    use crate::config::AccountConfig;

    /// The reason the resolver exists: four endpoints, one entry, one read.
    #[test]
    fn one_password_command_named_by_four_endpoints_is_spawned_once() {
        let path = temp_dir().join(format!("neverest-resolve-once-{}", process::id()));
        let _ = fs::remove_file(&path);

        let command = format!("printf x >> {path}; printf s3cr3t", path = path.display());

        let config: AccountConfig = toml::from_str(&format!(
            r#"
            imap.server = "imaps://localhost"
            imap.sasl.plain.username = "user"
            imap.sasl.plain.password.command = "{command}"
            smtp.server = "smtps://localhost"
            smtp.sasl.plain.username = "user"
            smtp.sasl.plain.password.command = "{command}"
            carddav.server = "https://localhost"
            carddav.auth.basic.username = "user"
            carddav.auth.basic.password.command = "{command}"
            caldav.server = "https://localhost"
            caldav.auth.basic.username = "user"
            caldav.auth.basic.password.command = "{command}"
            "#
        ))
        .unwrap();

        Account::resolve(&config).unwrap();

        assert_eq!(fs::read(&path).unwrap(), b"x");

        fs::remove_file(&path).unwrap();
    }

    /// `sync --max-wait` reaches the throttle every connection shares.
    #[test]
    fn the_run_s_longest_wait_reaches_each_source() {
        let config: AccountConfig = toml::from_str(
            r#"
            imap.server = "imaps://localhost"
            caldav.server = "https://localhost"
            caldav.auth.basic.username = "user"
            caldav.auth.basic.password.raw = "secret"
            "#,
        )
        .unwrap();
        let wait = std::time::Duration::from_secs(7);
        let account = Account::resolve_waiting(&config, wait).unwrap();
        for source in ["imap", "caldav"] {
            assert_eq!(account.get(source).unwrap().throttle.max_wait(), wait);
        }
    }

    /// The proxy of an endpoint's connections: the backend's own, else the
    /// account's, else the environment's, read when a connection opens.
    #[test]
    fn the_closest_proxy_wins_and_none_reads_the_environment() {
        let config: AccountConfig = toml::from_str(
            r#"
            proxy.url = "http://proxy.example.org:3128"
            sources.own.imap.server = "imaps://localhost"
            sources.own.imap.proxy.url = "socks5h://127.0.0.1:1080"
            sources.inherited.imap.server = "imaps://localhost"
            "#,
        )
        .unwrap();
        let account = Account::resolve(&config).unwrap();

        let proxy = |name: &str| match account.get(name).unwrap().backend {
            SourceAccountBackend::Imap(imap) => {
                imap.net.profiles[&NetProfile::default()].proxy.clone()
            }
            _ => unreachable!("an IMAP source"),
        };

        assert!(matches!(proxy("own"), NetProxy::Socks5(server) if server.port == 1080));
        assert!(matches!(proxy("inherited"), NetProxy::Http(server) if server.port == 3128));

        let config: AccountConfig = toml::from_str(r#"imap.server = "imaps://localhost""#).unwrap();
        let account = Account::resolve(&config).unwrap();
        let SourceAccountBackend::Imap(imap) = account.get("imap").unwrap().backend else {
            unreachable!("an IMAP source");
        };
        let profile = &imap.net.profiles[&NetProfile::default()];
        assert!(matches!(profile.proxy, NetProxy::System));
    }
}

/// The secrets of a run, each command run once on the bootstrap catalogue,
/// which lends it the terminal.
pub struct Secrets {
    app: boot::App<'static>,
    /// The values resolved so far.
    pub resolver: SecretResolver,
}

impl Secrets {
    /// No secret resolved yet.
    pub fn new() -> Self {
        Self {
            app: boot::App::boot(),
            resolver: SecretResolver::new(),
        }
    }

    /// The value of `secret`, its command run unless an earlier secret
    /// named it, and logged with the time it took.
    pub fn resolve(&mut self, secret: &Secret) -> Result<SecretString> {
        let Self { app, resolver } = self;

        if let Some(value) = resolver.get(secret) {
            return Ok(value);
        }

        let start = Instant::now();
        let value = app.run(|io| resolver.resolve(io, secret))?;
        debug!("secret command resolved in {:?}", start.elapsed());

        Ok(value)
    }
}

/// The view an endpoint's connections open with: its `tls` and `proxy`
/// tables, a read waiting `read_timeout` at most.
///
/// No proxy table reads the environment's at each connection. A proxy
/// password is resolved first, and only beside a username.
#[cfg_attr(
    not(any(
        feature = "imap",
        feature = "msgraph",
        feature = "smtp",
        feature = "carddav",
        feature = "caldav",
        feature = "gpeople",
        feature = "gcal",
        feature = "gmail"
    )),
    allow(dead_code)
)]
fn net_view(
    tls: &TlsConfig,
    proxy: Option<&ProxyConfig>,
    secrets: &mut Secrets,
    read_timeout: Duration,
) -> Result<&'static NetView> {
    if let Some(ProxyConfig {
        username: Some(_),
        password: Some(password),
        ..
    }) = proxy
    {
        secrets.resolve(password)?;
    }

    let profile = profile_view(tls, proxy, &secrets.resolver)?;
    Ok(net::view(profile, read_timeout))
}

#[cfg(all(
    test,
    any(
        not(feature = "gcal"),
        not(feature = "carddav"),
        not(feature = "caldav")
    )
))]
mod build_tests {
    use pimalaya_cli::error::code_of;

    use super::Account;
    use crate::{config::AccountConfig, error::ErrorCode};

    /// Opens the source `table` of the one-table account `toml`, which the
    /// build leaves out, and checks the refusal names the feature `table`.
    fn assert_names_its_feature(toml: &str, table: &str) {
        let config: AccountConfig = toml::from_str(toml).unwrap();

        let Err(err) = Account::resolve(&config).unwrap().get(table) else {
            panic!("a {table} source opened in a build without {table}");
        };

        assert_eq!(code_of(&err), Some(ErrorCode::BackendNotBuilt));
        let message = format!("{err:#}");
        assert!(message.contains(&format!("`{table}` backend")), "{message}");
        assert!(
            message.ends_with(&format!("--features {table}`")),
            "{message}"
        );
    }

    /// A source of a backend the build leaves out loads, and opening it
    /// fails coded `backend-not-built`, naming the cargo feature.
    #[cfg(not(feature = "gcal"))]
    #[test]
    fn a_backend_left_out_of_the_build_names_its_feature() {
        assert_names_its_feature("gcal.auth.token.raw = \"token\"", "gcal");
    }

    /// Each DAV table names its own feature, not a shared `dav` one.
    #[cfg(not(feature = "carddav"))]
    #[test]
    fn a_carddav_source_left_out_names_carddav() {
        assert_names_its_feature("carddav.auth.bearer.token.raw = \"tok\"", "carddav");
    }

    #[cfg(not(feature = "caldav"))]
    #[test]
    fn a_caldav_source_left_out_names_caldav() {
        assert_names_its_feature("caldav.auth.bearer.token.raw = \"tok\"", "caldav");
    }
}

#[cfg(test)]
mod connection_tests {
    /// A DAV table's `home` is where the session starts, its `server` the
    /// entry point otherwise, and one of the two is required.
    #[cfg(any(feature = "carddav", feature = "caldav"))]
    #[test]
    fn a_dav_home_set_is_taken_over_the_server() {
        use crate::account::DavEndpoint;

        let home = "https://dav.example.org/card/user/";
        let endpoint = DavEndpoint::of(Some("dav.example.org"), Some(home)).unwrap();
        assert!(matches!(&endpoint, DavEndpoint::Home(url) if url.as_str() == home));

        let endpoint = DavEndpoint::of(Some("dav.example.org"), None).unwrap();
        let server = "https://dav.example.org/";
        assert!(matches!(&endpoint, DavEndpoint::Server(url) if url.as_str() == server));

        let err = DavEndpoint::of(None, None).unwrap_err();
        assert!(err.to_string().contains("`home`"), "{err}");
    }

    /// `id.auto` sends the fields asked for, neverest's value for a known
    /// key set to true and `NIL` otherwise; off, no `ID` is sent.
    #[cfg(feature = "imap")]
    #[test]
    fn the_imap_id_sends_the_fields_asked_for() {
        use io_imap::types::core::NString;

        use crate::{config::imap::ImapIdConfig, imap::client::auto_id};

        let off: ImapIdConfig = toml::from_str("fields.name = true").unwrap();
        assert!(auto_id(&off).unwrap().is_none());

        let config: ImapIdConfig = toml::from_str(
            "auto = true\nfields.name = true\nfields.os = true\nfields.vendor = false",
        )
        .unwrap();
        let params = auto_id(&config).unwrap().unwrap();
        let params: Vec<(String, Option<String>)> = params
            .into_iter()
            .map(|(key, value)| {
                let key = String::from_utf8_lossy(key.as_ref()).into_owned();
                let value = match value {
                    NString(Some(value)) => Some(String::from_utf8_lossy(value.as_ref()).into()),
                    NString(None) => None,
                };
                (key, value)
            })
            .collect();
        let expected = [
            (String::from("name"), Some(String::from("neverest"))),
            (String::from("os"), None),
            (String::from("vendor"), None),
        ];
        assert_eq!(params, expected);
    }
}
