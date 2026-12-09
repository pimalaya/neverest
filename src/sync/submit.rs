//! # The submit intent
//!
//! A queued submission carried by the pimdir action queue, and the send channel
//! it leaves through.
//!
//! Submission is the one mail-specific concept left in an otherwise
//! kind-neutral engine, confined here. It is not a store concept: `submit` is
//! an action kind neverest defines, and an owner draining the same queue
//! without the capability skips the row rather than parking it.
//!
//! A producer enqueues a `submit` row whose payload is the `v: 1` envelope
//! io-pimdir types as [`PimdirSubmit`], and whose body it stages before the
//! enqueue, so the row pins it and GC cannot sweep it in between. The anchor
//! collection is the producer's choice, every collection's queue being scanned.
//!
//! ```json
//! {"from":"a@x.org","object":"<hash>","rcpts":["b@y.org","c@y.org"],
//!  "subject":"hi","v":1}
//! ```
//!
//! Submission is at-most-once: a message handed over whole with no verdict
//! back is *unconfirmed*, parked under [`UNCONFIRMED`] (pimdir STORAGE §15.2)
//! and never sent again by any run, since a second send may deliver it twice.
//!
//! The run marks the intent it hands over ([`InFlight`]) before the first
//! byte leaves, so the next run parks as unconfirmed one a killed run left
//! mid-send. Only a person, through the producer, sends one again.
//!
//! A build with no send channel skips the intents, leaving them pending rather
//! than parked, since another build can perform them.

#[cfg(feature = "smtp")]
use std::net::Ipv4Addr;
use std::{
    fs, io,
    path::{Path, PathBuf},
};

#[cfg(feature = "smtp")]
#[cfg(feature = "smtp")]
use crate::account::SmtpAccount;
#[cfg(feature = "smtp")]
use crate::error::ErrorCode;
use crate::error::Failure;
#[cfg(feature = "gmail")]
use crate::gmail::client::{GmailClient, SendRawFailure};
#[cfg(feature = "msgraph")]
use crate::msgraph::client::{GraphClient, SendMimeFailure};
#[cfg(feature = "smtp")]
use crate::smtp::SmtpHost;
use crate::sync::{local, states_unknown_version};
#[cfg(feature = "smtp")]
use anyhow::Context;
use anyhow::{Result, anyhow};
#[cfg(feature = "gmail")]
use io_gmail::v1::send::GmailSendError;
#[cfg(any(feature = "smtp", feature = "msgraph", feature = "gmail"))]
use io_pimdir::client::blobs::PimdirBlobs;
use io_pimdir::{
    client::PimdirStore,
    codec::{PimdirAction, UNCONFIRMED},
    intent::PimdirSubmit,
    object::PimdirHash,
};
#[cfg(feature = "smtp")]
use io_smtp::{
    client::{SmtpRun, error::SmtpClientError},
    message::{SmtpMessageSendError, SmtpMessageSendOptions},
    rfc5321::{
        data::SmtpDataError,
        ehlo_domain::SmtpEhloDomain,
        mailbox::SmtpMailbox,
        path::{SmtpForwardPath, SmtpReversePath},
    },
    send::{SmtpCommandError, SmtpCommandFailure, SmtpCommandSendError},
    session::{SmtpSessionOpenOptions, error::SmtpSessionOpenError},
};

/// The queue action kind neverest defines for a submission.
///
/// pimdir knows nothing about it: it carries the kind and the payload, and an
/// owner that cannot perform it skips the row.
pub const SUBMIT: &str = "submit";

/// The file of the store's local/ naming the intent a run is handing over.
const IN_FLIGHT: &str = "submitting";

/// The file of the store's local/ naming the calendar intent a run is
/// performing.
const INVITING: &str = "inviting";

/// The label io-smtp names a failed `RCPT TO` with.
#[cfg(feature = "smtp")]
const RCPT_TO: &str = "RCPT TO";

/// One pending `submit` row, as read from the queue.
///
/// The payload stays raw so a malformed one can be parked with its reason
/// rather than hiding the whole intent.
#[cfg_attr(
    not(any(feature = "smtp", feature = "msgraph", feature = "gmail")),
    allow(dead_code)
)]
#[derive(Clone, Debug)]
pub struct SubmitIntent {
    /// The queue row's append id, the handle for acknowledging or parking it.
    pub id: i64,
    /// The collection the producer anchored the intent on.
    pub collection: String,
    /// The pinned body blob.
    pub object: Option<PimdirHash>,
    /// The raw versioned JSON payload.
    pub payload: String,
}

#[cfg_attr(
    not(any(feature = "smtp", feature = "msgraph", feature = "gmail")),
    allow(dead_code)
)]
impl SubmitIntent {
    /// The decoded envelope, read by io-pimdir's [`PimdirSubmit`].
    ///
    /// A payload that does not decode is a permanent failure: no later run
    /// decodes it better. Graph reads the addresses from the MIME body, yet
    /// decodes the payload all the same so a broken one parks.
    pub fn envelope(&self) -> Result<PimdirSubmit, SubmitFailure> {
        PimdirSubmit::from_payload(&self.payload)
            .map_err(|err| SubmitFailure::permanent(anyhow!("Malformed submit payload: {err}")))
    }

    /// The collection the producer asked the sent copy filed in, best
    /// effort.
    pub fn copy(&self) -> Option<String> {
        self.decoded()
            .and_then(|submit| submit.copy)
            .map(|copy| copy.0)
    }

    /// The source the producer named to perform it, best effort.
    pub fn source(&self) -> Option<String> {
        self.decoded().map(|submit| submit.source)
    }

    /// The subject for the report, best effort.
    ///
    /// An intent whose payload is too broken to decode still has to be
    /// reportable.
    pub fn subject(&self) -> Option<String> {
        self.decoded().and_then(|submit| submit.subject)
    }

    /// The decoded payload, or `None` for a broken one.
    fn decoded(&self) -> Option<PimdirSubmit> {
        PimdirSubmit::from_payload(&self.payload).ok()
    }
}

/// How a failed submission is dispositioned.
///
/// The distinction is why submission sits in the queue: a transient failure
/// keeps the intent, a permanent one stops re-sending but stays queryable,
/// and an unconfirmed one stops it too, the message having perhaps left.
#[cfg_attr(
    not(any(feature = "smtp", feature = "msgraph", feature = "gmail")),
    allow(dead_code)
)]
#[derive(Debug)]
pub enum SubmitFailure {
    /// Retry: certainly not delivered, the row stays pending for the next
    /// run (a dropped link before the message went whole, a 4xx).
    Transient(anyhow::Error),
    /// Park: no run does better; the row keeps its error (5xx, bad payload).
    Permanent(anyhow::Error),
    /// Park, never resend: the message went whole with no verdict, or a
    /// gateway error came after the work was done. It may have been sent.
    Unconfirmed(anyhow::Error),
}

#[cfg_attr(
    not(any(feature = "smtp", feature = "msgraph", feature = "gmail")),
    allow(dead_code)
)]
impl SubmitFailure {
    /// A permanent failure from any error.
    pub fn permanent(err: anyhow::Error) -> Self {
        Self::Permanent(err)
    }

    /// Whether this failure parks the row.
    pub fn parks(&self) -> bool {
        matches!(self, Self::Permanent(_) | Self::Unconfirmed(_))
    }

    /// Whether the message may have been delivered despite the failure.
    pub fn unconfirmed(&self) -> bool {
        matches!(self, Self::Unconfirmed(_))
    }

    /// The underlying error, for the log.
    pub fn error(&self) -> &anyhow::Error {
        match self {
            Self::Transient(err) | Self::Permanent(err) | Self::Unconfirmed(err) => err,
        }
    }

    /// What the store records: the error, behind [`unconfirmed_detail`]'s
    /// words for an unconfirmed one, which it parks under [`UNCONFIRMED`].
    pub fn detail(&self) -> String {
        match self {
            Self::Unconfirmed(err) => unconfirmed_detail(&format!("{err:#}")),
            Self::Transient(err) | Self::Permanent(err) => format!("{err:#}"),
        }
    }

    /// The error the report shows, as the row reads once parked: an
    /// unconfirmed one begins with [`UNCONFIRMED`].
    pub fn reason(&self) -> String {
        match self {
            Self::Unconfirmed(_) => unconfirmed_reason(&self.detail()),
            Self::Transient(_) | Self::Permanent(_) => self.detail(),
        }
    }

    /// The failure the report shows, coded: its causes joined to its
    /// message read as [`reason`](Self::reason) does.
    pub fn failure(&self) -> Failure {
        let mut failure = Failure::of(self.error());
        if let Self::Unconfirmed(_) = self {
            failure.error = unconfirmed_reason(&unconfirmed_detail(&failure.error));
        }
        failure
    }
}

/// What an unconfirmed submission records after the reserved prefix, `why`
/// saying what left its outcome unknown.
pub fn unconfirmed_detail(why: &str) -> String {
    format!("the message may have been delivered, so it is never sent again on its own: {why}")
}

/// The error of a row parked unconfirmed with `detail`, as a producer
/// reads it: the reserved prefix, which the store writes, then the detail.
pub fn unconfirmed_reason(detail: &str) -> String {
    format!("{UNCONFIRMED}{detail}")
}

/// What a failure tells about the message, before it is wrapped with its
/// error: the classifiers' pure half.
#[cfg_attr(
    not(any(feature = "smtp", feature = "msgraph", feature = "gmail")),
    allow(dead_code)
)]
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Disposition {
    /// Certainly not delivered, worth trying again.
    Transient,
    /// Certainly not delivered, nothing taken until a sending limit lifts.
    Limited,
    /// Refused for good.
    Permanent,
    /// Maybe delivered.
    Unconfirmed,
}

#[cfg_attr(
    not(any(feature = "smtp", feature = "msgraph", feature = "gmail")),
    allow(dead_code)
)]
impl Disposition {
    fn with(self, err: anyhow::Error) -> SubmitFailure {
        match self {
            Self::Transient | Self::Limited => SubmitFailure::Transient(err),
            Self::Permanent => SubmitFailure::Permanent(err),
            Self::Unconfirmed => SubmitFailure::Unconfirmed(err),
        }
    }
}

/// An SMTP failure by its reply (RFC 5321 §4.2.1), `None` when no reply
/// came, and whether the data's final `.` had been written whole.
///
/// A 5yz reply refuses for good unless it names a sending limit, a 4yz asks
/// for later: a verdict either way. With no reply, a failure before the final
/// `.` leaves a transaction the server discards; after it, maybe taken.
#[cfg_attr(not(feature = "smtp"), allow(dead_code))]
pub fn smtp_disposition(reply: Option<(u16, &str)>, handed_over: bool) -> Disposition {
    match reply {
        Some((code, text)) if (500..600).contains(&code) && names_a_sending_limit(text) => {
            Disposition::Limited
        }
        Some((code, _)) if (500..600).contains(&code) => Disposition::Permanent,
        Some(_) => Disposition::Transient,
        None if handed_over => Disposition::Unconfirmed,
        None => Disposition::Transient,
    }
}

/// Enhanced status codes (RFC 3463) meaning a sending rate or quota alone.
#[cfg_attr(not(feature = "smtp"), allow(dead_code))]
const SENDING_LIMIT_CODES: &[&str] = &["5.4.5", "5.1.90", "5.7.232", "5.7.233", "5.7.236"];

/// Wording of a sending rate or quota refusal under an ambiguous code.
#[cfg_attr(not(feature = "smtp"), allow(dead_code))]
const SENDING_LIMIT_WORDS: &[&str] = &[
    "submissionquotaexceeded",
    "submission quota",
    "sending limit exceeded",
    "rate limited",
    "daily limit for message recipients",
];

/// Whether a 5yz reply text names a sending rate or quota.
#[cfg_attr(not(feature = "smtp"), allow(dead_code))]
fn names_a_sending_limit(text: &str) -> bool {
    let code = text.split_ascii_whitespace().next().unwrap_or_default();
    let text = text.to_ascii_lowercase();
    SENDING_LIMIT_CODES.contains(&code) || SENDING_LIMIT_WORDS.iter().any(|w| text.contains(w))
}

/// A Graph `sendMail` failure by its HTTP status, `None` when no answer was
/// read, and whether the request had gone whole with no answer yet.
///
/// 401 (an expired token), 408 and 429 refuse it unprocessed, for later;
/// 500, 502, 503 and 504 may come from a gateway after the work was done;
/// any other 4xx refuses it, any other status leaves it for later.
#[cfg_attr(not(feature = "msgraph"), allow(dead_code))]
pub fn graph_disposition(status: Option<u16>, unanswered: bool) -> Disposition {
    match status {
        Some(401 | 408 | 429) => Disposition::Transient,
        Some(400 | 403 | 404 | 413 | 422) => Disposition::Permanent,
        Some(500 | 502 | 503 | 504) => Disposition::Unconfirmed,
        Some(status) if (400..500).contains(&status) => Disposition::Permanent,
        Some(_) => Disposition::Transient,
        None if unanswered => Disposition::Unconfirmed,
        None => Disposition::Transient,
    }
}

/// A Gmail `messages.send` failure by its HTTP status, `None` when no answer
/// was read, and whether the request may have been taken by then.
///
/// As [`graph_disposition`], but a 403 waits: a token without the send
/// scope or a domain policy is the user's to fix, Gmail's rate limits being
/// retried before they reach here and then read as 429.
#[cfg_attr(not(feature = "gmail"), allow(dead_code))]
pub fn gmail_disposition(status: Option<u16>, taken: bool) -> Disposition {
    match status {
        Some(403) => Disposition::Transient,
        status => graph_disposition(status, taken),
    }
}

/// Every pending `submit` intent in the store, in queue order.
///
/// The drain skips kinds pimdir does not define (read back as
/// [`PimdirAction::Unknown`]), so this reads exactly what it left; one of an
/// unknown version stays pending and untouched (pimdir STORAGE §15.3).
pub fn pending(store: &PimdirStore) -> Result<Vec<SubmitIntent>> {
    let rows = store
        .list_pending_actions()
        .map_err(|err| anyhow!("Cannot read the queue: {err}"))?;

    let mut intents = Vec::new();
    for row in rows {
        let PimdirAction::Unknown {
            kind,
            payload,
            object_hash,
        } = row.action
        else {
            continue;
        };
        if kind != SUBMIT {
            continue;
        }
        if states_unknown_version(&kind, &payload) {
            continue;
        }
        intents.push(SubmitIntent {
            id: row.id,
            collection: row.collection,
            object: object_hash,
            payload,
        });
    }
    Ok(intents)
}

/// The mark of the intent a run is handing over, a file of the store's
/// local/ (pimdir STORAGE §3).
///
/// Written durably before the first byte leaves and removed once the outcome
/// is stored, so the next run parks as unconfirmed an intent a killed run
/// left. Neverest's own, outside the pimdir format; one intent at a time.
#[derive(Clone, Debug)]
pub struct InFlight {
    /// The store directory, whose local/ holds the mark.
    dir: PathBuf,
    path: PathBuf,
}

impl InFlight {
    /// The mark of the store at `dir`.
    pub fn new(dir: &Path) -> Self {
        Self {
            dir: dir.to_path_buf(),
            path: local::path(dir).join(IN_FLIGHT),
        }
    }

    /// The mark of the calendar intent being performed in the store at
    /// `dir`, apart from a submission's.
    pub fn inviting(dir: &Path) -> Self {
        Self {
            dir: dir.to_path_buf(),
            path: local::path(dir).join(INVITING),
        }
    }

    /// The intent an earlier run was handing over when it stopped, if it
    /// left one.
    pub fn left(&self) -> Option<i64> {
        let raw = fs::read_to_string(&self.path).ok()?;
        raw.trim().parse().ok()
    }

    /// Marks `id` as being handed over, durably: written aside, synced,
    /// then renamed into place, so a mark is either whole or absent.
    pub fn begin(&self, id: i64) -> io::Result<()> {
        local::ensure(&self.dir)?;
        let staged = self.path.with_extension("new");
        let mut file = local::create(&staged)?;
        io::Write::write_all(&mut file, format!("{id}\n").as_bytes())?;
        file.sync_all()?;
        fs::rename(&staged, &self.path)
    }

    /// Clears the mark once the outcome of the intent is recorded.
    pub fn end(&self) -> io::Result<()> {
        match fs::remove_file(&self.path) {
            Err(err) if err.kind() == io::ErrorKind::NotFound => Ok(()),
            other => other,
        }
    }
}

/// The send channel a submission leaves through, resolved per account.
///
/// Its links are the send-capable backends compiled in; a build with none of
/// them has no channel type at all and can only leave intents pending.
#[cfg(any(feature = "smtp", feature = "msgraph", feature = "gmail"))]
pub struct SendChannel<'a> {
    link: Link<'a>,
    /// Why the session cannot carry another message, once it cannot.
    lost: Option<String>,
    /// Why the provider takes no other message this run, once it said so.
    held: Option<String>,
}

#[cfg(any(feature = "smtp", feature = "msgraph", feature = "gmail"))]
enum Link<'a> {
    /// A fresh SMTP session, quit once every intent has been attempted.
    #[cfg(feature = "smtp")]
    Smtp(Box<SmtpHost>),
    /// The live Graph session: sendMail with the raw MIME body, filed in Sent.
    #[cfg(feature = "msgraph")]
    Graph(&'a mut GraphClient),
    /// The live Gmail session: `messages.send` with the raw MIME body, filed
    /// in SENT.
    #[cfg(feature = "gmail")]
    Gmail(&'a mut GmailClient),
    /// Ties the lifetime down when the Graph and Gmail variants are compiled
    /// out.
    #[cfg(not(any(feature = "msgraph", feature = "gmail")))]
    #[allow(dead_code)]
    Unused(core::marker::PhantomData<&'a ()>),
}

#[cfg(any(feature = "smtp", feature = "msgraph", feature = "gmail"))]
impl<'a> SendChannel<'a> {
    /// A channel over an open SMTP submission session.
    #[cfg(feature = "smtp")]
    pub fn smtp(client: SmtpHost) -> Self {
        Self {
            link: Link::Smtp(Box::new(client)),
            lost: None,
            held: None,
        }
    }

    /// A channel through a Graph mail session's `sendMail`.
    #[cfg(feature = "msgraph")]
    pub fn graph(client: &'a mut GraphClient) -> Self {
        Self {
            link: Link::Graph(client),
            lost: None,
            held: None,
        }
    }

    /// A channel through a Gmail session's `messages.send`.
    #[cfg(feature = "gmail")]
    pub fn gmail(client: &'a mut GmailClient) -> Self {
        Self {
            link: Link::Gmail(client),
            lost: None,
            held: None,
        }
    }

    /// Why the channel carries no further message: a failure broke it or a
    /// sending limit holds it, the intents behind left for the next run.
    pub fn stopped(&self) -> Option<&str> {
        self.lost.as_deref().or(self.held.as_deref())
    }

    /// Files the sent message `id` in `collection` by labelling it, which
    /// Gmail's `messages.send` alone can; any other link answers an error.
    #[cfg_attr(not(feature = "gmail"), allow(unused_variables))]
    pub fn label(&mut self, id: &str, collection: &str) -> Result<()> {
        match &mut self.link {
            #[cfg(feature = "gmail")]
            Link::Gmail(client) => client.label_message(id, collection),
            #[allow(unreachable_patterns)]
            _ => Err(anyhow!("This channel labels no sent message")),
        }
    }

    /// Closes the channel once the run's intents are attempted.
    ///
    /// The SMTP session is ours; a Graph session belongs to its side. A
    /// failed `QUIT` after accepted messages fails none of them.
    pub fn close(&mut self) {
        #[cfg(feature = "smtp")]
        if let Link::Smtp(client) = &mut self.link
            && self.lost.is_none()
        {
            let _ = client.app.smtp_quit(&mut client.session);
        }
    }
}

/// Why the SMTP channel did not open.
#[cfg(feature = "smtp")]
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum OpenFailure {
    /// The server could not be reached, or the session broke before its
    /// credentials were answered: the endpoint is unreached.
    Unreached,
    /// The server answered and refused the credentials, or the account
    /// asks for a mechanism this build cannot speak.
    Refused,
}

/// Classifies a failure of [`connect_smtp`].
///
/// Only a refusal the server stated is [`OpenFailure::Refused`]: an
/// authentication exchange cut short by the network is the network's.
#[cfg(feature = "smtp")]
pub fn open_failure(err: &anyhow::Error) -> OpenFailure {
    let Some(SmtpClientError::SessionOpen(open)) = err.downcast_ref::<SmtpClientError>() else {
        return OpenFailure::Unreached;
    };
    match open {
        SmtpSessionOpenError::UnsupportedMechanism(_) => return OpenFailure::Refused,
        SmtpSessionOpenError::AuthAnonymous(_)
        | SmtpSessionOpenError::AuthLogin(_)
        | SmtpSessionOpenError::AuthPlain(_)
        | SmtpSessionOpenError::AuthOauthbearer(_)
        | SmtpSessionOpenError::AuthXoauth2(_)
        | SmtpSessionOpenError::AuthScramSha256(_) => {}
        _ => return OpenFailure::Unreached,
    }
    let refusal: &(dyn std::error::Error + 'static) = open;
    let cut = std::iter::successors(Some(refusal), |err| err.source())
        .any(|err| err.is::<SmtpCommandSendError>() || err.is::<io::Error>());
    match cut {
        true => OpenFailure::Unreached,
        false => OpenFailure::Refused,
    }
}

/// Connects the SMTP submission session, upgrading and authenticating.
///
/// It takes the resolved [`SmtpAccount`] rather than its configuration, so a
/// channel sharing its source's password entry costs no second unlock. A URL
/// with no scheme takes `smtps://`, the implicit TLS RFC 8314 §3.3 asks for.
#[cfg(feature = "smtp")]
pub fn connect_smtp(account: &SmtpAccount) -> Result<SmtpHost> {
    let opts = SmtpSessionOpenOptions {
        starttls: account.starttls,
        alpn: account.alpn.clone(),
        ..Default::default()
    };

    let (client, _capabilities) = SmtpHost::connect(
        &account.server,
        account.net.clone(),
        ehlo_domain(),
        account.sasl.clone(),
        opts,
    )
    .context("Cannot connect to the SMTP submission server")?;

    Ok(client)
}

/// The EHLO identity: the loopback address literal of RFC 5321 §4.1.3.
///
/// A desktop behind a NAT has no resolvable domain name, and a bare
/// `localhost` is not one either: a server entitled to check (§4.1.4) refuses
/// it, Stalwart answering `550 5.5.0 Invalid EHLO domain`.
#[cfg(feature = "smtp")]
fn ehlo_domain() -> SmtpEhloDomain<'static> {
    Ipv4Addr::LOCALHOST.into()
}

/// One message read out of its intent, ready to hand over.
///
/// Read once its envelope decodes and its body is found, so every failure
/// before the network is told apart from the send's own.
#[cfg(any(feature = "smtp", feature = "msgraph", feature = "gmail"))]
pub struct Outgoing {
    #[cfg_attr(not(feature = "smtp"), allow(dead_code))]
    submit: PimdirSubmit,
    bytes: Vec<u8>,
}

/// Reads the envelope and the pinned body of one intent, the one message
/// held in memory at a time.
#[cfg(any(feature = "smtp", feature = "msgraph", feature = "gmail"))]
pub fn prepare(blobs: &PimdirBlobs, intent: &SubmitIntent) -> Result<Outgoing, SubmitFailure> {
    let submit = intent.envelope()?;
    let hash = intent
        .object
        .as_ref()
        .ok_or_else(|| SubmitFailure::permanent(anyhow!("Submit intent has no stored body")))?;
    let bytes = blobs
        .get(hash)
        .map_err(|err| SubmitFailure::Transient(anyhow!("Cannot read the queued blob: {err}")))?
        .ok_or_else(|| SubmitFailure::permanent(anyhow!("The queued body is missing")))?;
    Ok(Outgoing { submit, bytes })
}

/// Hands one message over through `channel`, never logging its content,
/// answering the id Gmail gives it (no other provider says one).
///
/// A failure leaving the session unusable (no reply, or a 421 closing it,
/// RFC 5321 §4.2.2) or a sending-limit refusal
/// [`stops`](SendChannel::stopped) the channel, which then attempts nothing.
#[cfg(any(feature = "smtp", feature = "msgraph", feature = "gmail"))]
pub fn deliver(
    channel: &mut SendChannel<'_>,
    outgoing: Outgoing,
) -> Result<Option<String>, SubmitFailure> {
    if let Some(why) = channel.stopped() {
        return Err(SubmitFailure::Transient(anyhow!("Not attempted, {why}")));
    }

    #[cfg_attr(not(feature = "smtp"), allow(unused_variables))]
    let Outgoing { submit, bytes } = outgoing;
    match &mut channel.link {
        #[cfg(feature = "smtp")]
        Link::Smtp(client) => {
            let reverse = reverse_path(&submit.from).map_err(SubmitFailure::permanent)?;
            let forwards = submit
                .rcpts
                .iter()
                .map(|rcpt| Ok(SmtpForwardPath(smtp_mailbox(rcpt)?)))
                .collect::<Result<Vec<_>>>()
                .map_err(SubmitFailure::permanent)?;

            let opts = SmtpMessageSendOptions::default();
            let session = &mut client.session;
            let sent = client
                .app
                .smtp_message_send(session, reverse, forwards, &bytes, opts);
            let Err(error) = sent else {
                return Ok(None);
            };
            let reply = reply_of(&error);
            let reset_failed = matches!(
                error,
                SmtpClientError::MessageSend(SmtpMessageSendError::ResetFailed { .. })
            );
            let usable = reply.is_some_and(|(code, _)| code != 421) && !reset_failed;
            let disposition = smtp_disposition(reply, handed_over(&error));
            let error = anyhow!(error).context("SMTP submission error");
            let failure = disposition.with(error);
            let error = format!("{:#}", failure.error());
            if !usable {
                channel.lost = Some(format!("the send channel broke: {error}"));
            } else if disposition == Disposition::Limited {
                channel.held = Some(format!("a sending limit holds the channel: {error}"));
            }
            Err(failure)
        }
        #[cfg(feature = "msgraph")]
        Link::Graph(client) => {
            let Err(SendMimeFailure { error, unanswered }) = client.send_mime(&bytes) else {
                return Ok(None);
            };
            let status = error.status();
            let error = anyhow!(error).context("Graph sendMail error");
            let failure = graph_disposition(status, unanswered).with(error);
            if status.is_none() {
                channel.lost = Some(format!("the send channel broke: {:#}", failure.error()));
            }
            Err(failure)
        }
        #[cfg(feature = "gmail")]
        Link::Gmail(client) => {
            let failure = match client.send_raw(&bytes) {
                Ok(id) => return Ok(Some(id)),
                Err(failure) => failure,
            };
            let (status, taken) = gmail_verdict(&failure);
            let error = anyhow!(failure.error).context("Gmail send error");
            let failure = gmail_disposition(status, taken).with(error);
            if status.is_none() {
                channel.lost = Some(format!("the send channel broke: {:#}", failure.error()));
            }
            Err(failure)
        }
        #[cfg(not(any(feature = "msgraph", feature = "gmail")))]
        Link::Unused(_) => unreachable!("the placeholder link is never constructed"),
    }
}

/// What a failed Gmail send says: the status Gmail answered, `None` when it
/// read none, and whether the request may have been taken by then.
///
/// As a Graph send: a request that did not go whole (refused, never
/// connected, a write that failed) was not taken; one that went whole and
/// read no answer whole may have been.
#[cfg(feature = "gmail")]
fn gmail_verdict(failure: &SendRawFailure) -> (Option<u16>, bool) {
    match &failure.error {
        GmailSendError::Api(api) => (Some(api.status), false),
        _ => (None, failure.unanswered),
    }
}

/// Whether a failed submission wrote the data's final `.` and read no reply
/// to it: the server may have taken the message (RFC 5321 §4.1.1.4).
#[cfg(feature = "smtp")]
fn handed_over(err: &SmtpClientError) -> bool {
    matches!(
        err,
        SmtpClientError::MessageSend(SmtpMessageSendError::Data(SmtpDataError::Unconfirmed(_)))
            | SmtpClientError::Data(SmtpDataError::Unconfirmed(_))
    )
}

/// The code of an SMTP refusal in an error chain: `quota-exceeded` for a 5yz
/// naming a sending limit, `recipient-refused` for another refused `RCPT TO`.
#[cfg(feature = "smtp")]
pub(crate) fn refusal_code(cause: &(dyn std::error::Error + 'static)) -> Option<ErrorCode> {
    let err = cause.downcast_ref::<SmtpClientError>()?;
    let (code, text) = reply_of(err)?;

    if (500..600).contains(&code) && names_a_sending_limit(text) {
        return Some(ErrorCode::QuotaExceeded);
    }

    let refused_rcpt = match err {
        SmtpClientError::Command(command) => command.command == RCPT_TO,
        SmtpClientError::MessageSend(send) => {
            matches!(aborted(send), SmtpMessageSendError::RcptTo { .. })
        }
        _ => false,
    };

    refused_rcpt.then_some(ErrorCode::RecipientRefused)
}

/// The failure that aborted a submission, whatever its `RSET` did after.
#[cfg(feature = "smtp")]
fn aborted(send: &SmtpMessageSendError) -> &SmtpMessageSendError {
    match send {
        SmtpMessageSendError::ResetFailed { failure, .. } => aborted(failure),
        send => send,
    }
}

/// The reply code and text an SMTP failure carries, `None` when no reply
/// came.
#[cfg(feature = "smtp")]
fn reply_of(err: &SmtpClientError) -> Option<(u16, &str)> {
    let send = match err {
        SmtpClientError::MessageSend(send) => aborted(send),
        SmtpClientError::Command(command) => return rejected(command),
        SmtpClientError::Data(
            SmtpDataError::CommandRejected { code, message }
            | SmtpDataError::BodyRejected { code, message },
        ) => return Some((*code, message)),
        _ => return None,
    };
    match send {
        SmtpMessageSendError::MailFrom(command)
        | SmtpMessageSendError::RcptTo { error: command, .. } => rejected(command),
        SmtpMessageSendError::Data(
            SmtpDataError::CommandRejected { code, message }
            | SmtpDataError::BodyRejected { code, message },
        ) => Some((*code, message)),
        _ => None,
    }
}

/// The reply code and text of a command the server rejected.
#[cfg(feature = "smtp")]
fn rejected(err: &SmtpCommandError) -> Option<(u16, &str)> {
    match &err.failure {
        SmtpCommandFailure::Rejected { code, message } => Some((*code, message)),
        SmtpCommandFailure::Send(_) => None,
    }
}

/// The MAIL FROM reverse path, the null path for an empty sender (bounces).
#[cfg(feature = "smtp")]
fn reverse_path(from: &str) -> Result<SmtpReversePath<'_>> {
    if from.is_empty() {
        return Ok(SmtpReversePath::Null);
    }
    Ok(SmtpReversePath::SmtpMailbox(smtp_mailbox(from)?))
}

/// Reads an envelope address as the mailbox a command line takes.
#[cfg(feature = "smtp")]
fn smtp_mailbox(addr: &str) -> Result<SmtpMailbox<'_>> {
    SmtpMailbox::try_from(addr).with_context(|| format!("Invalid envelope address {addr}"))
}

#[cfg(test)]
mod dispositions {
    use super::*;

    #[test]
    fn an_smtp_reply_decides_and_only_silence_after_the_dot_is_unconfirmed() {
        let refused = Some((554, "rejected"));
        assert_eq!(smtp_disposition(refused, false), Disposition::Permanent);
        let refused = Some((550, "5.1.1 User unknown"));
        assert_eq!(smtp_disposition(refused, true), Disposition::Permanent);
        let deferred = Some((451, "4.3.0 try later"));
        assert_eq!(smtp_disposition(deferred, false), Disposition::Transient);
        assert_eq!(
            smtp_disposition(Some((452, "mailbox full")), true),
            Disposition::Transient,
            "a 4yz after the data is a verdict: not taken"
        );
        assert_eq!(smtp_disposition(None, false), Disposition::Transient);
        assert_eq!(smtp_disposition(None, true), Disposition::Unconfirmed);
    }

    #[test]
    fn a_5yz_refusing_for_a_sending_limit_holds_the_message() {
        for text in [
            "5.4.5 Daily user sending limit exceeded.",
            "5.1.90 Your message can't be sent because you've reached your daily limit",
            "5.2.0 STOREDRV.Submission.Exception:SubmissionQuotaExceededException",
            "5.2.2 Submission quota exceeded",
            "5.7.1 Daily SMTP relay sending limit exceeded for this customer.",
            "5.7.1 This email has been rate limited.",
            "Daily user sending limit exceeded",
        ] {
            let reply = Some((550, text));
            assert_eq!(
                smtp_disposition(reply, true),
                Disposition::Limited,
                "{text}"
            );
        }
        assert!(!Disposition::Limited.with(anyhow!("550")).parks());

        for text in [
            "5.4.50 Unknown",
            "5.2.2 mailbox full; STOREDRV.Submission.Exception:QuotaExceededException",
            "5.1.8 Access denied, bad outbound sender",
            "5.7.1 Delivery not authorized",
        ] {
            let reply = Some((550, text));
            assert_eq!(
                smtp_disposition(reply, true),
                Disposition::Permanent,
                "{text}"
            );
        }
    }

    #[test]
    fn a_graph_status_decides_and_silence_after_the_request_is_unconfirmed() {
        for status in [400, 403, 404, 413, 422, 409] {
            assert_eq!(
                graph_disposition(Some(status), true),
                Disposition::Permanent,
                "{status}"
            );
        }
        for status in [401, 408, 429] {
            assert_eq!(
                graph_disposition(Some(status), true),
                Disposition::Transient,
                "{status}"
            );
        }
        for status in [500, 502, 503, 504] {
            assert_eq!(
                graph_disposition(Some(status), false),
                Disposition::Unconfirmed,
                "{status}"
            );
        }
        assert_eq!(graph_disposition(Some(507), false), Disposition::Transient);
        assert_eq!(graph_disposition(None, true), Disposition::Unconfirmed);
        assert_eq!(graph_disposition(None, false), Disposition::Transient);
    }

    /// A Gmail send is judged as a Graph one, but a 403 (a token without the
    /// send scope, a domain policy) waits for the user rather than parking.
    #[test]
    fn a_gmail_send_failure_is_judged_by_its_status() {
        for (status, taken, disposition) in [
            (Some(403), false, Disposition::Transient),
            (Some(429), false, Disposition::Transient),
            (Some(400), false, Disposition::Permanent),
            (Some(413), false, Disposition::Permanent),
            (Some(500), false, Disposition::Unconfirmed),
            (None, true, Disposition::Unconfirmed),
            (None, false, Disposition::Transient),
        ] {
            assert_eq!(
                gmail_disposition(status, taken),
                disposition,
                "{status:?} {taken}"
            );
        }
    }

    /// A Gmail send whose connection could not be opened was not taken.
    ///
    /// One that went whole and lost its answer may have been; a status
    /// answers, whatever the exchange.
    #[cfg(feature = "gmail")]
    #[test]
    fn a_gmail_send_lost_before_its_connection_was_not_taken() {
        use io_free::net::NetError;
        use io_gmail::v1::send::GmailApiError;
        use io_http::coroutine::HttpSendError;

        let send = |err| GmailSendError::Send(err);
        let api = GmailApiError {
            status: 500,
            ..Default::default()
        };
        let cases = [
            (
                send(HttpSendError::Connect(NetError::TimedOut)),
                false,
                None,
                false,
            ),
            (
                send(HttpSendError::Net(NetError::TimedOut)),
                true,
                None,
                true,
            ),
            (GmailSendError::Api(Box::new(api)), false, Some(500), false),
        ];
        for (error, unanswered, status, taken) in cases {
            let failure = SendRawFailure { error, unanswered };
            assert_eq!(gmail_verdict(&failure), (status, taken), "{failure:?}");
        }
    }

    /// The store writes the prefix itself, so the detail it is handed has none.
    #[test]
    fn an_unconfirmed_failure_reads_under_the_reserved_prefix() {
        let failure = Disposition::Unconfirmed.with(anyhow!("Reached unexpected EOF"));
        assert!(failure.parks());
        assert!(failure.unconfirmed());
        let reason = failure.reason();
        assert!(reason.starts_with("unconfirmed: "), "{reason}");
        assert!(reason.ends_with("Reached unexpected EOF"), "{reason}");
        assert_eq!(unconfirmed_reason(&failure.detail()), reason);
        assert!(!failure.detail().starts_with(UNCONFIRMED));

        let refused = Disposition::Permanent.with(anyhow!("554 no"));
        assert!(refused.parks() && !refused.unconfirmed());
        assert_eq!(refused.reason(), "554 no");
        let later = Disposition::Transient.with(anyhow!("451 later"));
        assert!(!later.parks() && !later.unconfirmed());
    }

    /// The mark is the owner's own state: a file of the store's local/,
    /// nothing of it beside the store's files (pimdir STORAGE §3).
    #[test]
    fn the_in_flight_mark_survives_until_cleared() {
        let dir = tempfile::tempdir().unwrap();
        let mark = InFlight::new(dir.path());
        assert_eq!(mark.left(), None);

        mark.begin(42).unwrap();
        assert_eq!(mark.left(), Some(42));
        assert_eq!(
            fs::read_to_string(dir.path().join("local").join("submitting")).unwrap(),
            "42\n"
        );
        assert!(!dir.path().join("submitting").exists());
        mark.begin(43).unwrap();
        assert_eq!(InFlight::new(dir.path()).left(), Some(43));

        mark.end().unwrap();
        assert_eq!(mark.left(), None);
        mark.end().expect("clearing no mark is fine");
    }
}

#[cfg(all(test, feature = "smtp"))]
mod tests {
    use std::{
        io::{BufRead, BufReader, Read, Write as _},
        net::TcpListener,
        sync::mpsc,
        thread,
    };

    use io_pimdir::client::blobs::{PimdirBlobStage, PimdirBlobs};

    use super::*;
    use crate::config::smtp::SmtpConfig;

    /// What the sink captured: the envelope command lines and the DATA payload.
    struct Captured {
        commands: Vec<String>,
        data: Vec<u8>,
    }

    /// How the sink answers.
    #[derive(Clone, Copy)]
    enum Sink {
        /// Takes every message.
        Accept,
        /// Answers the DATA command with this reply line.
        RejectData(&'static str),
        /// Answers the end of the data with this reply line.
        RejectBody(&'static str),
        /// Reads the whole data, then closes the connection unanswered.
        HangUpAfterData,
        /// Closes the connection on the DATA command, before the data.
        HangUpOnData,
        /// Answers every RCPT TO with this reply line, then closes the
        /// connection on the RSET.
        RejectRcptThenHangUp(&'static str),
    }

    /// A minimal scripted SMTP sink on a random local port.
    ///
    /// One thread accepts one session, answers the canonical submission
    /// dialogue as `sink` says and captures the envelope and message bytes.
    fn spawn_smtp_sink(sink: Sink) -> (u16, mpsc::Receiver<Captured>) {
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind sink");
        let port = listener.local_addr().expect("sink addr").port();
        let (tx, rx) = mpsc::channel();

        thread::spawn(move || {
            let (stream, _) = listener.accept().expect("accept");
            let mut reader = BufReader::new(stream.try_clone().expect("clone"));
            let mut stream = stream;
            let mut captured = Captured {
                commands: Vec::new(),
                data: Vec::new(),
            };

            stream.write_all(b"220 sink\r\n").expect("greet");
            loop {
                let mut line = String::new();
                if reader.read_line(&mut line).unwrap_or(0) == 0 {
                    break;
                }
                let upper = line.to_ascii_uppercase();
                if upper.starts_with("EHLO") {
                    stream.write_all(b"250 sink\r\n").expect("ehlo");
                } else if upper.starts_with("DATA") {
                    match sink {
                        Sink::RejectData(reply) => {
                            stream.write_all(reply.as_bytes()).expect("reject");
                            continue;
                        }
                        Sink::HangUpOnData => break,
                        _ => {}
                    }
                    stream.write_all(b"354 go\r\n").expect("go");
                    loop {
                        let mut data_line = Vec::new();
                        let mut byte = [0u8; 1];
                        loop {
                            if reader.read_exact(&mut byte).is_err() {
                                break;
                            }
                            data_line.push(byte[0]);
                            if byte[0] == b'\n' {
                                break;
                            }
                        }
                        if data_line == b".\r\n" || data_line.is_empty() {
                            break;
                        }
                        captured.data.extend_from_slice(&data_line);
                    }
                    match sink {
                        Sink::HangUpAfterData => break,
                        Sink::RejectBody(reply) => {
                            stream.write_all(reply.as_bytes()).expect("reject body")
                        }
                        _ => stream.write_all(b"250 queued\r\n").expect("queued"),
                    }
                } else if upper.starts_with("QUIT") {
                    let _ = stream.write_all(b"221 bye\r\n");
                    break;
                } else if let Sink::RejectRcptThenHangUp(reply) = sink
                    && (upper.starts_with("RCPT") || upper.starts_with("RSET"))
                {
                    captured.commands.push(line.trim_end().to_owned());
                    if upper.starts_with("RSET") {
                        break;
                    }
                    stream.write_all(reply.as_bytes()).expect("reject rcpt");
                } else {
                    captured.commands.push(line.trim_end().to_owned());
                    stream.write_all(b"250 OK\r\n").expect("ok");
                }
            }
            let _ = tx.send(captured);
        });

        (port, rx)
    }

    /// Stages a body and returns the intent pinning it, from `a@x.org` to
    /// `rcpts`, under himalaya's payload ([`PimdirSubmit::to_action`]).
    fn stage_intent(stage: &PimdirBlobStage, id: i64, rcpts: &[&str], body: &[u8]) -> SubmitIntent {
        let object = stage.stage_body(body).expect("stage body");
        let submit = PimdirSubmit {
            source: String::from("imap"),
            from: String::from("a@x.org"),
            rcpts: rcpts.iter().map(ToString::to_string).collect(),
            subject: Some(String::from("hi")),
            copy: None,
        };
        let PimdirAction::Unknown {
            payload,
            object_hash,
            ..
        } = submit.to_action(object.hash).expect("submit action")
        else {
            unreachable!("a submit is an intent");
        };
        SubmitIntent {
            id,
            collection: String::from("Sent"),
            object: object_hash,
            payload,
        }
    }

    fn smtp_account(port: u16) -> SmtpAccount {
        let config: SmtpConfig = toml::from_str(&format!(
            "server = \"smtp://127.0.0.1:{port}\"\nstarttls = false\n"
        ))
        .unwrap();
        SmtpAccount::resolve(&config).expect("resolve sink")
    }

    fn channel_to(port: u16) -> SendChannel<'static> {
        SendChannel::smtp(connect_smtp(&smtp_account(port)).expect("connect sink"))
    }

    fn send_one(
        channel: &mut SendChannel<'_>,
        blobs: &PimdirBlobs,
        intent: &SubmitIntent,
    ) -> Result<(), SubmitFailure> {
        deliver(channel, prepare(blobs, intent)?).map(|_| ())
    }

    #[test]
    fn an_intent_sends_its_pinned_body_through_the_envelope_it_carries() {
        let dir = tempfile::tempdir().unwrap();
        let stage = PimdirStore::open(dir.path()).unwrap().blob_stage();
        let blobs = stage.blobs();
        let body = b"Subject: hi\r\n\r\nhello".to_vec();
        let intent = stage_intent(&stage, 1, &["b@y.org", "c@y.org"], &body);
        assert_eq!(intent.subject().as_deref(), Some("hi"));

        let (port, captured) = spawn_smtp_sink(Sink::Accept);
        let mut channel = channel_to(port);
        send_one(&mut channel, blobs, &intent).expect("send");
        channel.close();

        let captured = captured.recv().expect("captured session");
        assert_eq!(
            captured.commands,
            [
                "MAIL FROM:<a@x.org>",
                "RCPT TO:<b@y.org>",
                "RCPT TO:<c@y.org>",
            ]
        );
        assert_eq!(captured.data, [body.as_slice(), b"\r\n"].concat());
    }

    #[test]
    fn a_bcc_recipient_is_in_the_envelope_but_not_in_the_transmitted_body() {
        let dir = tempfile::tempdir().unwrap();
        let stage = PimdirStore::open(dir.path()).unwrap().blob_stage();
        let blobs = stage.blobs();
        let body = b"To: b@y.org\r\nBcc: c@y.org\r\nSubject: hi\r\n\r\nhello".to_vec();
        let intent = stage_intent(&stage, 1, &["b@y.org", "c@y.org"], &body);

        let (port, captured) = spawn_smtp_sink(Sink::Accept);
        let mut channel = channel_to(port);
        send_one(&mut channel, blobs, &intent).expect("send");
        channel.close();

        let captured = captured.recv().expect("captured session");
        assert!(
            captured
                .commands
                .contains(&String::from("RCPT TO:<c@y.org>"))
        );
        assert_eq!(
            captured.data,
            b"To: b@y.org\r\nSubject: hi\r\n\r\nhello\r\n".as_slice()
        );
    }

    #[test]
    fn a_5xx_rejection_parks_the_intent_and_a_4xx_one_keeps_it() {
        let dir = tempfile::tempdir().unwrap();
        let stage = PimdirStore::open(dir.path()).unwrap().blob_stage();
        let blobs = stage.blobs();

        let intent = stage_intent(&stage, 1, &["b@y.org"], b"body");
        let (port, _) = spawn_smtp_sink(Sink::RejectData("554 rejected\r\n"));
        let mut channel = channel_to(port);
        let failure = send_one(&mut channel, blobs, &intent).expect_err("rejected");
        assert!(failure.parks(), "5xx must park: {}", failure.error());
        assert!(!failure.unconfirmed());
        assert!(
            channel.stopped().is_none(),
            "a reply leaves the session usable"
        );

        let intent = stage_intent(&stage, 2, &["b@y.org"], b"body");
        let (port, _) = spawn_smtp_sink(Sink::RejectData("451 try later\r\n"));
        let mut channel = channel_to(port);
        let failure = send_one(&mut channel, blobs, &intent).expect_err("deferred");
        assert!(!failure.parks(), "4xx must retry: {}", failure.error());
        assert!(!failure.unconfirmed());
    }

    /// A refused body ends its transaction, so no `RSET` follows it.
    #[test]
    fn a_refusal_for_a_sending_limit_stops_the_channel() {
        let dir = tempfile::tempdir().unwrap();
        let stage = PimdirStore::open(dir.path()).unwrap().blob_stage();
        let blobs = stage.blobs();

        let intent = stage_intent(&stage, 1, &["b@y.org"], b"body");
        let reply = "550 5.4.5 Daily user sending limit exceeded\r\n";
        let (port, captured) = spawn_smtp_sink(Sink::RejectBody(reply));
        let mut channel = channel_to(port);
        let failure = send_one(&mut channel, blobs, &intent).expect_err("limited");
        assert!(!failure.parks(), "{failure:?}");
        assert!(channel.stopped().is_some());

        let next = stage_intent(&stage, 2, &["b@y.org"], b"other");
        let failure = send_one(&mut channel, blobs, &next).expect_err("not attempted");
        assert!(!failure.parks(), "{failure:?}");
        channel.close();

        let captured = captured.recv().unwrap();
        assert_eq!(captured.data, b"body\r\n", "the second never left");
        assert_eq!(
            captured.commands,
            ["MAIL FROM:<a@x.org>", "RCPT TO:<b@y.org>"]
        );
    }

    #[test]
    fn a_reply_to_the_data_is_a_verdict_not_an_unknown_outcome() {
        let dir = tempfile::tempdir().unwrap();
        let stage = PimdirStore::open(dir.path()).unwrap().blob_stage();
        let blobs = stage.blobs();

        let intent = stage_intent(&stage, 1, &["b@y.org"], b"body");
        let (port, _) = spawn_smtp_sink(Sink::RejectBody("452 mailbox full\r\n"));
        let mut channel = channel_to(port);
        let failure = send_one(&mut channel, blobs, &intent).expect_err("deferred");
        assert!(
            matches!(failure, SubmitFailure::Transient(_)),
            "{failure:?}"
        );

        let intent = stage_intent(&stage, 2, &["b@y.org"], b"body");
        let (port, _) = spawn_smtp_sink(Sink::RejectBody("552 too large\r\n"));
        let mut channel = channel_to(port);
        let failure = send_one(&mut channel, blobs, &intent).expect_err("refused");
        assert!(
            matches!(failure, SubmitFailure::Permanent(_)),
            "{failure:?}"
        );
    }

    #[test]
    fn a_hang_up_after_the_dot_is_unconfirmed_and_before_it_is_not() {
        let dir = tempfile::tempdir().unwrap();
        let stage = PimdirStore::open(dir.path()).unwrap().blob_stage();
        let blobs = stage.blobs();

        let intent = stage_intent(&stage, 1, &["b@y.org"], b"body");
        let (port, captured) = spawn_smtp_sink(Sink::HangUpAfterData);
        let mut channel = channel_to(port);
        let failure = send_one(&mut channel, blobs, &intent).expect_err("no verdict");
        assert!(failure.unconfirmed(), "{failure:?}");
        assert!(failure.parks());
        assert!(channel.stopped().is_some(), "the session is gone");
        assert_eq!(captured.recv().unwrap().data, b"body\r\n");

        let next = stage_intent(&stage, 2, &["b@y.org"], b"body");
        let failure = send_one(&mut channel, blobs, &next).expect_err("not attempted");
        assert!(
            matches!(failure, SubmitFailure::Transient(_)),
            "{failure:?}"
        );
        channel.close();

        let intent = stage_intent(&stage, 3, &["b@y.org"], b"body");
        let (port, _) = spawn_smtp_sink(Sink::HangUpOnData);
        let mut channel = channel_to(port);
        let failure = send_one(&mut channel, blobs, &intent).expect_err("cut before data");
        assert!(
            matches!(failure, SubmitFailure::Transient(_)),
            "{failure:?}"
        );
        assert!(channel.stopped().is_some());
    }

    #[test]
    fn a_refusal_resets_the_transaction_for_the_next_message() {
        let dir = tempfile::tempdir().unwrap();
        let stage = PimdirStore::open(dir.path()).unwrap().blob_stage();
        let blobs = stage.blobs();

        let intent = stage_intent(&stage, 1, &["b@y.org"], b"body");
        let (port, captured) = spawn_smtp_sink(Sink::RejectData("554 rejected\r\n"));
        let mut channel = channel_to(port);
        send_one(&mut channel, blobs, &intent).expect_err("rejected");
        channel.close();

        let captured = captured.recv().unwrap();
        assert_eq!(captured.commands.last().map(String::as_str), Some("RSET"));
        let resets = captured.commands.iter().filter(|line| *line == "RSET");
        assert_eq!(resets.count(), 1, "{:?}", captured.commands);
    }

    /// A 421 says the server closes the connection (RFC 5321 §4.2.2): no
    /// further message is attempted on it.
    #[test]
    fn a_server_closing_on_a_refusal_loses_the_channel() {
        let dir = tempfile::tempdir().unwrap();
        let stage = PimdirStore::open(dir.path()).unwrap().blob_stage();
        let blobs = stage.blobs();

        let intent = stage_intent(&stage, 1, &["b@y.org"], b"body");
        let (port, captured) = spawn_smtp_sink(Sink::RejectData("421 shutting down\r\n"));
        let mut channel = channel_to(port);
        let failure = send_one(&mut channel, blobs, &intent).expect_err("closing");
        assert!(
            matches!(failure, SubmitFailure::Transient(_)),
            "{failure:?}"
        );
        assert!(channel.stopped().is_some(), "the session is closing");
        drop(channel);

        let captured = captured.recv().unwrap();
        assert!(!captured.commands.iter().any(|line| line == "RSET"));
    }

    /// A refusal whose `RSET` met a hang-up keeps its verdict and its code.
    ///
    /// A refused recipient parks, a sending limit stays queued, and the
    /// channel is lost either way.
    #[test]
    fn a_refusal_whose_reset_hangs_up_keeps_its_verdict() {
        let cases = [
            (
                "550 5.1.1 no such user\r\n",
                ErrorCode::RecipientRefused,
                true,
            ),
            (
                "550 5.4.5 daily sending quota exceeded\r\n",
                ErrorCode::QuotaExceeded,
                false,
            ),
        ];

        for (reply, code, parks) in cases {
            let dir = tempfile::tempdir().unwrap();
            let stage = PimdirStore::open(dir.path()).unwrap().blob_stage();
            let blobs = stage.blobs();

            let intent = stage_intent(&stage, 1, &["b@y.org"], b"body");
            let (port, _captured) = spawn_smtp_sink(Sink::RejectRcptThenHangUp(reply));
            let mut channel = channel_to(port);
            let failure = send_one(&mut channel, blobs, &intent).expect_err("refused");

            let coded = failure.error().chain().find_map(refusal_code);
            assert_eq!(coded, Some(code), "{failure:?}");
            assert_eq!(failure.parks(), parks, "{failure:?}");
            assert!(channel.stopped().is_some(), "the reset lost the session");
        }
    }

    /// Whether the exchange answered `replies`, then closed, had handed its
    /// message over when it failed.
    ///
    /// A loopback server greets, takes the EHLO, then answers each command,
    /// or the data's final `.`, with the next reply, and closes once none is
    /// left.
    fn handed_over(replies: &[&'static str]) -> bool {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let mut replies: std::collections::VecDeque<_> = replies.iter().copied().collect();

        thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            let mut reader = BufReader::new(stream.try_clone().unwrap());
            stream.write_all(b"220 sink\r\n").unwrap();
            let mut in_data = false;
            let mut line = String::new();
            while reader.read_line(&mut line).unwrap_or(0) > 0 {
                let ehlo = line.starts_with("EHLO");
                let ended = line == ".\r\n";
                if in_data && !ended {
                    line.clear();
                    continue;
                }
                let reply = match ehlo {
                    true => Some("250 sink\r\n"),
                    false => replies.pop_front(),
                };
                let Some(reply) = reply else {
                    return;
                };
                in_data = reply.starts_with("354");
                stream.write_all(reply.as_bytes()).unwrap();
                line.clear();
            }
        });

        let mut client = connect_smtp(&smtp_account(port)).expect("connect sink");
        let reverse = reverse_path("a@x.org").unwrap();
        let forwards = vec![SmtpForwardPath(smtp_mailbox("b@y.org").unwrap())];
        let opts = SmtpMessageSendOptions::default();
        let err = client
            .app
            .smtp_message_send(&mut client.session, reverse, forwards, b"body", opts)
            .expect_err("the connection is closed");

        super::handed_over(&err)
    }

    /// The `RSET` after a refused `DATA` is written where the data would be:
    /// a connection lost under it handed nothing over.
    ///
    /// Parking the message as perhaps delivered would lose it.
    #[test]
    fn a_reset_cut_short_after_a_refused_data_command_handed_nothing_over() {
        let accepted = ["250 ok\r\n", "250 ok\r\n", "354 go\r\n"];
        assert!(handed_over(&accepted), "the data left whole");

        let refused = ["250 ok\r\n", "250 ok\r\n", "554 no\r\n"];
        assert!(!handed_over(&refused), "only the reset left");
    }

    #[test]
    fn an_undecodable_or_bodyless_intent_parks_instead_of_looping() {
        let dir = tempfile::tempdir().unwrap();
        let stage = PimdirStore::open(dir.path()).unwrap().blob_stage();
        let blobs = stage.blobs();

        let with_payload = |id, payload: &str| SubmitIntent {
            payload: payload.to_owned(),
            ..stage_intent(&stage, id, &["b@y.org"], b"body")
        };

        let broken = with_payload(1, "not json");
        assert!(broken.envelope().expect_err("malformed").parks());
        assert!(broken.subject().is_none());
        let future = with_payload(2, r#"{"v":9,"from":"a@x.org"}"#);
        assert!(future.envelope().expect_err("v9").parks());

        let bodyless = SubmitIntent {
            object: None,
            ..stage_intent(&stage, 3, &["b@y.org"], b"body")
        };
        let failure = prepare(blobs, &bodyless).err().expect("no body to send");
        assert!(failure.parks() && !failure.unconfirmed());
    }

    /// The payload himalaya wrote before io-pimdir typed it, its keys in
    /// declaration order, reads as the one it writes now, its keys sorted.
    #[test]
    fn a_payload_reads_alike_whatever_its_key_order() {
        let dir = tempfile::tempdir().unwrap();
        let stage = PimdirStore::open(dir.path()).unwrap().blob_stage();
        let object = stage.stage_body(b"Subject: hi\r\n\r\nhello").unwrap();

        let declared = String::from(
            r#"{"v":1,"from":"a@x.org","rcpts":["b@y.org"],"subject":"hi","source":"smtp","copy":"Sent"}"#,
        );
        let sorted = String::from(
            r#"{"copy":"Sent","from":"a@x.org","rcpts":["b@y.org"],"source":"smtp","subject":"hi","v":1}"#,
        );

        let read = |payload: String| {
            let intent = SubmitIntent {
                id: 1,
                collection: String::from("Sent"),
                object: Some(object.hash.clone()),
                payload,
            };
            prepare(stage.blobs(), &intent).expect("a sendable intent");
            (
                intent.envelope().expect("an envelope"),
                intent.source(),
                intent.copy(),
                intent.subject(),
            )
        };

        let now = read(sorted);
        assert_eq!(read(declared), now);

        let (envelope, source, copy, subject) = now;
        assert_eq!(envelope.from, "a@x.org");
        assert_eq!(envelope.rcpts, ["b@y.org"]);
        assert_eq!(
            (source.as_deref(), copy.as_deref(), subject.as_deref()),
            (Some("smtp"), Some("Sent"), Some("hi"))
        );
    }

    /// A payload naming a body, as written before the message became the
    /// row's body alone (pimdir STORAGE Annex B.2), parks as malformed.
    ///
    /// The payload and the row could name two messages.
    #[test]
    fn a_payload_naming_a_body_parks() {
        let dir = tempfile::tempdir().unwrap();
        let stage = PimdirStore::open(dir.path()).unwrap().blob_stage();
        let intent = stage_intent(&stage, 1, &["b@y.org"], b"Subject: hi\r\n\r\nhello");
        let hash = intent.object.clone().expect("a pinned body");

        let intent = SubmitIntent {
            payload: intent.payload.replacen(
                '{',
                &format!(r#"{{"object":"{}","#, hash.as_str()),
                1,
            ),
            ..intent
        };
        let failure = prepare(stage.blobs(), &intent).err().expect("no send");
        assert!(failure.parks() && !failure.unconfirmed(), "{failure:?}");
    }

    /// A line break in an address is refused: it would add a command.
    #[test]
    fn envelope_addresses_map_to_smtp_paths() {
        assert!(matches!(reverse_path("").unwrap(), SmtpReversePath::Null));

        let SmtpReversePath::SmtpMailbox(mailbox) = reverse_path("a@example.org").unwrap() else {
            panic!("expected a mailbox path");
        };
        assert_eq!(mailbox.local_part.as_ref(), "a");
        assert!(smtp_mailbox("no-domain").is_err());
        assert!(smtp_mailbox("a@x.org>\r\nRCPT TO:<c@z.org").is_err());
    }

    #[test]
    fn a_closed_port_is_unreached() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        drop(listener);
        let err = connect_smtp(&smtp_account(port)).expect_err("nothing listens");
        assert_eq!(open_failure(&err), OpenFailure::Unreached, "{err:#}");
    }

    /// A server answering `AUTH` with `reply`, then closing.
    fn spawn_auth_sink(reply: &'static str) -> u16 {
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind sink");
        let port = listener.local_addr().expect("sink addr").port();
        thread::spawn(move || {
            let (stream, _) = listener.accept().expect("accept");
            let mut reader = BufReader::new(stream.try_clone().expect("clone"));
            let mut stream = stream;
            stream.write_all(b"220 sink\r\n").unwrap();
            loop {
                let mut line = String::new();
                if reader.read_line(&mut line).unwrap_or(0) == 0 {
                    break;
                }
                let upper = line.to_ascii_uppercase();
                if upper.starts_with("EHLO") {
                    stream.write_all(b"250-sink\r\n250 AUTH PLAIN\r\n").unwrap();
                } else if upper.starts_with("AUTH") {
                    let _ = stream.write_all(reply.as_bytes());
                    break;
                } else {
                    stream.write_all(b"250 OK\r\n").unwrap();
                }
            }
        });
        port
    }

    fn authenticated_account(port: u16) -> SmtpAccount {
        let config: SmtpConfig = toml::from_str(&format!(
            "server = \"smtp://127.0.0.1:{port}\"\n\
             starttls = false\n\
             sasl.plain.username = \"user\"\n\
             sasl.plain.password.raw = \"secret\"\n"
        ))
        .unwrap();
        SmtpAccount::resolve(&config).expect("resolve sink")
    }

    /// A server gone mid-authentication answered nothing: it is unreached.
    #[test]
    fn refused_credentials_are_not_an_unreached_server() {
        let port = spawn_auth_sink("535 5.7.8 authentication failed\r\n");
        let err = connect_smtp(&authenticated_account(port)).expect_err("credentials refused");
        assert_eq!(open_failure(&err), OpenFailure::Refused, "{err:#}");

        let port = spawn_auth_sink("");
        let err = connect_smtp(&authenticated_account(port)).expect_err("session cut");
        assert_eq!(open_failure(&err), OpenFailure::Unreached, "{err:#}");
    }
}
