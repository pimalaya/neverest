//! # Live suite helpers
//!
//! What the live suites share: tokens minted from the environment, a
//! [`Replica`] (one neverest client with its own store) and the round trip
//! every mutable-content backend runs ([`round_trip`]).
//!
//! Two replicas of one account are two clients of one server. What one
//! pushes, the other pulls through its delta round, so a single server
//! proves the pull and the push plumbing with no vendor call but the setup
//! and the cleanup of a throwaway collection.
//!
//! Google tokens are minted from a service account key with domain-wide
//! delegation, inline in `GOOGLE_SERVICE_ACCOUNT_KEY` or at the path
//! `GOOGLE_SERVICE_ACCOUNT_KEY_FILE`, acting as
//! `GOOGLE_SERVICE_ACCOUNT_SUBJECT` (`google@pimalaya.org` by default).
//!
//! Microsoft tokens are app-only, minted from `MSGRAPH_TENANT_ID`,
//! `MSGRAPH_CLIENT_ID` and `MSGRAPH_CLIENT_SECRET`, acting on
//! `MSGRAPH_USER_ID` (`microsoft@pimalaya.onmicrosoft.com` by default).

#![allow(dead_code)]

use std::{
    borrow::Cow,
    collections::{BTreeMap, BTreeSet},
    env, fs,
    io::Read,
    panic::{self, AssertUnwindSafe},
    path::{Path, PathBuf},
    process::Command,
    sync::Arc,
    thread,
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

use io_free::net::connect::NetProfile;
use io_free_hosts::net::{
    proxy::NetProxy,
    view::{NetProfileView, NetView},
};
use io_oauth::{
    client::{Oauth20Run, Oauth20Session},
    rfc6749::client_credentials::*,
    rfc7523::{
        assertion::{Oauth20JwtBearerClaims, Oauth20JwtBearerKey},
        auth_grant::Oauth20JwtBearerGrantRequestParams,
    },
};
use io_pimdir::{
    client::{
        PimdirError, PimdirStore,
        blobs::PimdirBlobs,
        producer::{PimdirPendingAction, PimdirProducer},
        reader::{PimdirItem, PimdirReader},
    },
    codec::PimdirAction,
    collection::PimdirCollectionId,
    intent::PimdirSubmit,
    placement::PimdirFlags,
    summary::PimdirSummary,
};
use secrecy::{ExposeSecret, SecretString};
use serde::Deserialize;
use tempfile::TempDir;
use url::Url;

/// The Pimalaya Workspace user the service account acts as by default.
pub const GOOGLE_SUBJECT: &str = "google@pimalaya.org";

/// The Pimalaya test mailbox an app-only Graph token acts on by default.
const MSGRAPH_USER: &str = "microsoft@pimalaya.onmicrosoft.com";

/// The scope of an app-only Graph token: every permission the app holds.
const MSGRAPH_SCOPE: &str = "https://graph.microsoft.com/.default";

/// The account name every replica's configuration declares.
const ACCOUNT: &str = "live";

/// The environment variable the configured token command prints.
pub const TOKEN_VAR: &str = "NEVEREST_LIVE_TOKEN";

/// How long a change may take to show on the other replica.
const SETTLE: Duration = Duration::from_secs(90);

/// How many times one run a provider throttled is waited out and run again.
const THROTTLED_RUNS: u32 = 3;

/// The longest wait for a throttled source: Google's per-minute quotas lift
/// within a minute or two, a longer stated wait is a quota no test outlasts.
const THROTTLED_WAIT: Duration = Duration::from_secs(150);

io_free::app! {
    net: io_free_hosts::net::std;
    env: io_free_hosts::env::std;
    time: io_free_hosts::time::std;
}

/// The configuration a catalogue is built from: its view, shared with the
/// net module.
struct Shared(Arc<NetView>);

impl AsRef<Arc<NetView>> for Shared {
    fn as_ref(&self) -> &Arc<NetView> {
        &self.0
    }
}

/// A vendor library's session over a catalogue of its own, for a suite's
/// setup and cleanup.
pub struct Live<S> {
    /// The catalogue the commands run on.
    pub app: App<'static>,
    /// The library's session.
    pub session: S,
}

impl<S> Live<S> {
    /// `session` connecting through `proxy`.
    pub fn new(session: S, proxy: NetProxy) -> Self {
        let profile = NetProfileView {
            proxy,
            ..Default::default()
        };
        let view = NetView {
            profiles: BTreeMap::from([(NetProfile::default(), profile)]),
            ..Default::default()
        };

        let app = App::new(&Shared(Arc::new(view)));
        Self { app, session }
    }

    /// Runs `command` on the catalogue and the session, consuming both.
    pub fn call<T>(mut self, command: impl FnOnce(&mut App<'static>, &mut S) -> T) -> T {
        command(&mut self.app, &mut self.session)
    }
}

/// The wait until the last `throttled` source of a `--json` report may send.
///
/// A second more; `None` when the report names none or one that waits longer
/// than [`THROTTLED_WAIT`].
fn throttled_wait(report: &str) -> Option<Duration> {
    fn untils<'a>(value: &'a serde_json::Value, found: &mut Vec<&'a str>) {
        match value {
            serde_json::Value::Object(map) => {
                if let Some(serde_json::Value::Array(sources)) = map.get("throttled") {
                    found.extend(sources.iter().filter_map(|s| s.get("until")?.as_str()));
                }
                map.values().for_each(|v| untils(v, found));
            }
            serde_json::Value::Array(items) => items.iter().for_each(|v| untils(v, found)),
            _ => {}
        }
    }

    let report: serde_json::Value = serde_json::from_str(report).ok()?;
    let mut found = Vec::new();
    untils(&report, &mut found);

    let until = found
        .iter()
        .filter_map(|until| chrono::DateTime::parse_from_rfc3339(until).ok())
        .max()?;
    let wait = (until.with_timezone(&chrono::Utc) - chrono::Utc::now())
        .to_std()
        .unwrap_or_default()
        + Duration::from_secs(1);

    (wait <= THROTTLED_WAIT).then_some(wait)
}

/// A name no earlier run used, for every resource a run creates.
pub fn tag() -> String {
    let millis = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_millis();

    format!("neverest-live-{millis}")
}

/// One neverest client of the live account, with its own store.
pub struct Replica {
    dir: TempDir,
    token: String,
    backend: String,
}

impl Replica {
    /// Writes an account holding one `backend` source, plus `extra` TOML
    /// lines, its token read from the environment of each run.
    ///
    /// `backend` is the source the sugar names: a Graph domain's is the
    /// table and the domain (`msgraph-contact`), written as that domain of
    /// the one `msgraph` table.
    pub fn open(backend: &str, extra: &str, token: &str) -> Self {
        let (table, domain) = match backend {
            "msgraph-mail" => ("msgraph", "msgraph.mail = true\n"),
            "msgraph-contact" => ("msgraph", "msgraph.contact = true\n"),
            "msgraph-calendar" => ("msgraph", "msgraph.calendar = true\n"),
            backend => (backend, ""),
        };
        let lines =
            format!("{table}.auth.token.command = \"printenv {TOKEN_VAR}\"\n{domain}{extra}");
        Self::with_config(backend, &lines, token)
    }

    /// Writes an account of the TOML `lines` declaring one `backend` source,
    /// whose token command prints [`TOKEN_VAR`].
    pub fn with_config(backend: &str, lines: &str, token: &str) -> Self {
        let dir = tempfile::tempdir().unwrap();

        let config = format!("[accounts.{ACCOUNT}]\n{lines}\n");
        fs::write(dir.path().join("config.toml"), config).unwrap();

        let replica = Self {
            dir,
            token: token.to_owned(),
            backend: backend.to_owned(),
        };
        replica.run(&["init", "-a", ACCOUNT], &[0]);
        replica
    }

    /// Checks the account, answering its entry of the JSON report.
    pub fn check(&self) -> serde_json::Value {
        let (_, out) = self.run(&["--json", "check", "-a", ACCOUNT], &[0]);
        let checked: serde_json::Value = serde_json::from_str(&out).expect("one JSON document");
        checked["accounts"][0].clone()
    }

    /// The pimdir source id of the backend's source, which a frontend
    /// names in the payload of an intent it queues.
    pub fn source(&self) -> String {
        format!("{ACCOUNT}/{}", self.backend)
    }

    /// The store collection id of the backend's collection `key`, under
    /// the account's source id.
    pub fn collection(&self, key: &str) -> String {
        format!("{ACCOUNT}/{}/{key}", self.backend)
    }

    /// Syncs the account narrowed to the collection `key`, which must
    /// succeed with nothing left to decide, and answers its report.
    pub fn sync(&self, key: &str) -> String {
        let (_, result) = self.run(&["sync", "-a", ACCOUNT, "-m", key, "--json"], &[0]);
        json_report(&result).to_string()
    }

    /// Syncs the collection `key` from `since` (a date), answering its report.
    ///
    /// The run must succeed with nothing left to decide.
    pub fn sync_since(&self, key: &str, since: &str) -> String {
        let (_, result) = self.run(
            &["sync", "-a", ACCOUNT, "-m", key, "--since", since, "--json"],
            &[0],
        );
        json_report(&result).to_string()
    }

    /// Syncs the account narrowed to the collections `keys` in one run,
    /// which must end on one of `codes`, returning the code it ended on.
    pub fn sync_keys(&self, keys: &[&str], codes: &[i32]) -> i32 {
        let mut args = vec!["sync", "-a", ACCOUNT, "--json"];
        for key in keys {
            args.extend(["-m", key]);
        }
        self.run(&args, codes).0
    }

    /// Runs neverest on the account, which must end on one of `codes`.
    fn run(&self, args: &[&str], codes: &[i32]) -> (i32, String) {
        let (code, stdout, _) = self.run_waiting(args, codes);
        (code, stdout)
    }

    /// Runs neverest as [`run`](Self::run), waiting out a throttling provider.
    ///
    /// A throttled run ends incomplete (4) naming when it may send again; the
    /// test reruns then, [`THROTTLED_RUNS`] times at most, as a supervisor
    /// would (Google's per-minute quotas). Any other incomplete run fails.
    fn run_waiting(&self, args: &[&str], codes: &[i32]) -> (i32, String, Duration) {
        let mut waited = Duration::ZERO;
        let mut reruns = 0;

        loop {
            let output = Command::new(env!("CARGO_BIN_EXE_neverest"))
                .arg("-c")
                .arg(self.dir.path().join("config.toml"))
                .args(args)
                .env("XDG_STATE_HOME", self.dir.path())
                .env(TOKEN_VAR, &self.token)
                .output()
                .expect("spawn neverest");

            let code = output.status.code().unwrap_or(-1);
            let stdout = String::from_utf8_lossy(&output.stdout).into_owned();
            let result = stdout.lines().last().unwrap_or_default().to_owned();

            if code == 4
                && !codes.contains(&4)
                && reruns < THROTTLED_RUNS
                && let Some(wait) = throttled_wait(&result)
            {
                eprintln!(
                    "`neverest {}` throttled, running it again in {}s",
                    args.join(" "),
                    wait.as_secs()
                );
                thread::sleep(wait);
                waited += wait;
                reruns += 1;
                continue;
            }

            assert!(
                codes.contains(&code),
                "`neverest {}` ended on {code}:\n--- stdout ---\n{stdout}\n--- stderr ---\n{}",
                args.join(" "),
                String::from_utf8_lossy(&output.stderr),
            );

            return (code, result, waited);
        }
    }

    /// Syncs until a run ends settled and `check` holds on the store.
    ///
    /// A provider acks a write before every read reflects it and may touch an
    /// item itself (Exchange bumps a new event's change key), parking a push
    /// until the next run; a throttled wait moves the deadline as far.
    pub fn sync_until(&self, key: &str, what: &str, check: impl FnMut(&Self) -> bool) {
        self.sync_until_with(key, what, &[], check);
    }

    /// Syncs as [`sync_until`](Self::sync_until) a collection losing its last
    /// member.
    ///
    /// A round listing it empty parks the absence (pimdir SYNC §5), so each
    /// run confirms it with `--accept-absences`, as the person emptying it.
    pub fn sync_until_emptied(&self, key: &str, what: &str, check: impl FnMut(&Self) -> bool) {
        self.sync_until_with(key, what, &["--accept-absences"], check);
    }

    fn sync_until_with(
        &self,
        key: &str,
        what: &str,
        extra: &[&str],
        mut check: impl FnMut(&Self) -> bool,
    ) {
        let mut deadline = Instant::now() + SETTLE;
        let mut args = vec!["sync", "-a", ACCOUNT, "-m", key, "--json"];
        args.extend(extra);

        loop {
            let (code, report, waited) = self.run_waiting(&args, &[0, 3]);
            deadline += waited;
            if code == 0 && check(self) {
                return;
            }
            if Instant::now() > deadline {
                panic!("timed out waiting until {what}; the last run ended on {code}:\n{report}");
            }
            thread::sleep(Duration::from_secs(3));
        }
    }

    /// The store directory.
    pub fn store(&self) -> PathBuf {
        self.dir.path().join("neverest")
    }

    /// The live item of `key` whose link id contains `tag`.
    pub fn item(&self, key: &str, tag: &str) -> Option<PimdirItem> {
        PimdirReader::open(self.store())
            .expect("open the store")
            .list_items(self.collection(key), None, 10_000)
            .expect("list the collection")
            .into_iter()
            .find(|item| item.link_id.0.contains(tag))
    }

    /// Every live item of `key` whose link id contains `tag`.
    pub fn items(&self, key: &str, tag: &str) -> Vec<PimdirItem> {
        PimdirReader::open(self.store())
            .expect("open the store")
            .list_items(self.collection(key), None, 10_000)
            .expect("list the collection")
            .into_iter()
            .filter(|item| item.link_id.0.contains(tag))
            .collect()
    }

    /// The body of a stored item, empty when it holds none.
    pub fn body(&self, item: &PimdirItem) -> String {
        let Some(hash) = &item.object else {
            return String::new();
        };

        let blobs = PimdirBlobs::open(self.store());
        let mut body = String::new();
        if let Some(mut file) = blobs.reader(hash).expect("open the blob") {
            file.read_to_string(&mut body).expect("read the blob");
        }
        body
    }

    /// Stages a creation, as a frontend does.
    pub fn add(&self, key: &str, body: &str, flags: &[&str]) {
        self.try_add(key, body, flags).expect("enqueue the action");
    }

    /// Stages a creation as [`add`](Self::add), answering a refusal instead.
    ///
    /// The store refuses a capability the source declares `none`, where `add`
    /// panics.
    pub fn try_add(&self, key: &str, body: &str, flags: &[&str]) -> Result<(), PimdirError> {
        self.try_enqueue_body(key, body, |hash| PimdirAction::Add {
            link_id: None,
            flags: known(flags),
            object: Some(hash),
            supersedes: None,
        })
    }

    /// Stages a creation as [`add`](Self::add), keeping the `X-PIMDIR-`
    /// properties the user asked for (an online meeting, pimdir STORAGE
    /// §18), which `add` strips as from a resource the user did not write.
    pub fn add_asking(&self, key: &str, body: &str) {
        PimdirProducer::open(self.store(), "neverest-live")
            .expect("open producer")
            .enqueue_user_body(&self.collection(key), body.as_bytes(), |hash| {
                PimdirAction::Add {
                    link_id: None,
                    flags: known(&[]),
                    object: Some(hash),
                    supersedes: None,
                }
            })
            .expect("enqueue the action");
    }

    /// Queues a send of `body` from and to `user`, its copy filed in the
    /// collection `copy` when given, as a frontend does.
    pub fn send(&self, key: &str, body: &str, user: &str, copy: Option<&str>) {
        self.try_send(key, body, user, copy)
            .expect("enqueue the action");
    }

    /// Queues a send as [`send`](Self::send) does, answering the store's
    /// refusal of it.
    pub fn try_send(
        &self,
        key: &str,
        body: &str,
        user: &str,
        copy: Option<&str>,
    ) -> Result<(), PimdirError> {
        let submit = PimdirSubmit {
            source: self.source(),
            from: user.to_owned(),
            rcpts: vec![user.to_owned()],
            subject: None,
            copy: copy.map(|key| PimdirCollectionId(self.collection(key))),
        };
        self.try_enqueue_body(key, body, |hash| submit.to_action(hash).unwrap())
    }

    /// Stages a new body for an item.
    pub fn update(&self, key: &str, seq: i64, body: &str) {
        self.enqueue_body(key, body, |hash| PimdirAction::Update {
            seq,
            object: hash,
            if_match: None,
            resolves: None,
        });
    }

    /// Stages a whole new flag set for an item.
    pub fn set_flags(&self, key: &str, seq: i64, flags: &[&str]) {
        let action = PimdirAction::SetFlags {
            seq,
            flags: known(flags),
            base: None,
        };
        self.enqueue(key, action);
    }

    /// Stages the removal of an item.
    pub fn remove(&self, key: &str, seq: i64) {
        let action = PimdirAction::Remove {
            seq,
            if_match: None,
            resolves: None,
        };
        self.enqueue(key, action);
    }

    /// Stages the move of an item from `key` into `to`.
    pub fn move_to(&self, key: &str, seq: i64, to: &str) {
        let action = PimdirAction::Move {
            seq,
            to: PimdirCollectionId(self.collection(to)),
        };
        self.enqueue(key, action);
    }

    /// Queues an intent of `kind` (pimdir STORAGE Annex B.2) carrying
    /// `payload`, as a frontend does.
    pub fn intent(&self, key: &str, kind: &str, payload: serde_json::Value) {
        let action = PimdirAction::Unknown {
            kind: kind.to_owned(),
            payload: payload.to_string(),
            object_hash: None,
        };
        self.enqueue(key, action);
    }

    /// Syncs once and returns the report's `intents` entries.
    pub fn sync_intents(&self, key: &str) -> Vec<serde_json::Value> {
        let report: serde_json::Value =
            serde_json::from_str(&self.sync(key)).expect("the report is JSON");
        attempts(&report, "intents")
    }

    /// Syncs once as [`sync_intents`](Self::sync_intents), emptying the
    /// collection.
    ///
    /// For an intent removing the last member (a cancelled meeting): the empty
    /// listing parks unless the run confirms it (pimdir SYNC §5).
    pub fn sync_intents_emptied(&self, key: &str) -> Vec<serde_json::Value> {
        let args = [
            "sync",
            "-a",
            ACCOUNT,
            "-m",
            key,
            "--accept-absences",
            "--json",
        ];
        let (_, stdout) = self.run(&args, &[0]);
        let report = json_report(&stdout);
        attempts(&report, "intents")
    }

    /// Syncs once, expecting an intent to park, and returns its `intents`.
    ///
    /// The run waits for a person (exit 3); the parked rows are then
    /// cancelled, as the person settling them does, so the next run has
    /// nothing left to decide.
    pub fn sync_parked_intents(&self, key: &str) -> Vec<serde_json::Value> {
        let (_, stdout) = self.run(&["sync", "-a", ACCOUNT, "-m", key, "--json"], &[3]);
        let report = json_report(&stdout);
        let parked = PimdirReader::open(self.store())
            .expect("open the store")
            .parked_actions()
            .expect("list the parked actions");
        for row in parked {
            PimdirStore::cancel_action(self.store(), row.id).expect("cancel the parked row");
        }
        attempts(&report, "intents")
    }

    /// The pending or parked queue rows, their kind and error.
    pub fn queue(&self) -> (usize, Vec<String>) {
        let reader = PimdirReader::open(self.store()).expect("open the store");
        let pending = reader.list_pending_actions().expect("list the queue").len();
        let parked = reader
            .parked_actions()
            .expect("list the parked actions")
            .into_iter()
            .map(|row| row.error)
            .collect();
        (pending, parked)
    }

    /// Stages `body` and the action naming it in one step, as a frontend
    /// does, so a refused action leaves no body behind.
    fn enqueue_body(
        &self,
        key: &str,
        body: &str,
        action: impl FnOnce(io_pimdir::object::PimdirHash) -> PimdirAction,
    ) {
        self.try_enqueue_body(key, body, action)
            .expect("enqueue the action");
    }

    /// Stages `body` and its action as [`enqueue_body`](Self::enqueue_body)
    /// does, answering the store's refusal of the action.
    fn try_enqueue_body(
        &self,
        key: &str,
        body: &str,
        action: impl FnOnce(io_pimdir::object::PimdirHash) -> PimdirAction,
    ) -> Result<(), PimdirError> {
        PimdirProducer::open(self.store(), "neverest-live")
            .expect("open producer")
            .enqueue_with_body(&self.collection(key), body.as_bytes(), action)
            .map(drop)
    }

    fn enqueue(&self, key: &str, action: PimdirAction) {
        PimdirProducer::open(self.store(), "neverest-live")
            .expect("open producer")
            .enqueue(&self.collection(key), &action, None)
            .expect("enqueue the action");
    }
}

fn known(flags: &[&str]) -> PimdirFlags {
    PimdirFlags::Known(
        flags
            .iter()
            .map(|flag| flag.to_string())
            .collect::<BTreeSet<_>>(),
    )
}

/// The round trip of a mutable-content backend over its collection `key`.
///
/// `body(uid, marker)` renders the item. One replica adds it, the other pulls
/// and edits it, the first pulls the edit; a fresh replica reads it in a full
/// round, then the first removes it and the other sees it go.
pub fn round_trip(
    backend: &str,
    extra: &str,
    token: &str,
    key: &str,
    body: impl Fn(&str, &str) -> String,
) {
    let a = Replica::open(backend, extra, token);
    let b = Replica::open(backend, extra, token);
    let uid = tag();

    a.sync(key);
    b.sync(key);

    a.add(key, &body(&uid, "created"), &[]);
    a.sync(key);
    assert!(a.item(key, &uid).is_some(), "the added item stays live");

    b.sync_until(key, "the creation reaches the other replica", |b| {
        b.item(key, &uid)
            .is_some_and(|item| b.body(&item).contains("created"))
    });

    let item = b.item(key, &uid).unwrap();
    b.update(key, item.seq, &b.body(&item).replace("created", "edited"));
    b.sync_until(key, "the edit settles", |_| true);

    a.sync_until(key, "the edit reaches the first replica", |a| {
        a.item(key, &uid)
            .is_some_and(|item| a.body(&item).contains("edited"))
    });

    let c = Replica::open(backend, extra, token);
    c.sync(key);
    let item = c.item(key, &uid).expect("a full round reads the item");
    assert!(c.body(&item).contains("edited"), "with its edited body");

    let seq = a.item(key, &uid).unwrap().seq;
    a.remove(key, seq);
    a.sync_until(key, "the removal settles", |_| true);

    b.sync_until_emptied(key, "the removal reaches the other replica", |b| {
        b.item(key, &uid).is_none()
    });
}

/// Runs `body`, then `cleanup` whichever way `body` went.
///
/// Only then is a panic of `body` re-raised, so a failed run leaves nothing
/// behind on the live account.
pub fn with_cleanup(body: impl FnOnce(), cleanup: impl FnOnce()) {
    let outcome = panic::catch_unwind(AssertUnwindSafe(body));

    if panic::catch_unwind(AssertUnwindSafe(cleanup)).is_err() {
        eprintln!("WARNING: cleanup failed, the live account may hold leftovers");
    }

    if let Err(payload) = outcome {
        panic::resume_unwind(payload);
    }
}

/// The subset of a service account key the JWT bearer grant needs.
#[derive(Deserialize)]
struct ServiceAccountKey {
    client_email: String,
    private_key: String,
    #[serde(default = "default_token_uri")]
    token_uri: String,
}

fn default_token_uri() -> String {
    String::from("https://oauth2.googleapis.com/token")
}

/// A Google access token for `scopes`, traded for a JWT the service account
/// signs on behalf of the delegated subject (RFC 7523 section 2.1).
pub fn google_token(scopes: &[&str]) -> String {
    let key = match env::var("GOOGLE_SERVICE_ACCOUNT_KEY") {
        Ok(key) if !key.is_empty() => key,
        _ => {
            let path = env::var("GOOGLE_SERVICE_ACCOUNT_KEY_FILE").expect(
                "set GOOGLE_SERVICE_ACCOUNT_KEY or GOOGLE_SERVICE_ACCOUNT_KEY_FILE to mint a token",
            );
            fs::read_to_string(&path).expect("read the service account key")
        }
    };
    let key: ServiceAccountKey = serde_json::from_str(&key).expect("parse the service account key");
    let subject =
        env::var("GOOGLE_SERVICE_ACCOUNT_SUBJECT").unwrap_or_else(|_| String::from(GOOGLE_SUBJECT));

    let signer = Oauth20JwtBearerKey::from_pkcs8_pem(&key.private_key)
        .expect("the service account key holds a PKCS#8 private key");
    let token_uri: Url = key.token_uri.parse().expect("the token URI is a URL");
    let view = Shared(Arc::default());
    let mut app = App::new(&view);
    let mut session = Oauth20Session::new(token_uri, key.client_email.as_str());

    let claims = Oauth20JwtBearerClaims {
        iss: key.client_email.as_str().into(),
        sub: Some(subject.into()),
        scope: scopes.iter().map(|s| Cow::from(s.to_string())).collect(),
        ..Default::default()
    };
    let assertion = session
        .jwt_bearer_assertion_sign(&signer, claims, None, Duration::from_secs(600))
        .expect("sign the assertion");
    let params = Oauth20JwtBearerGrantRequestParams {
        assertion,
        scope: Default::default(),
    };

    match app
        .oauth20_jwt_bearer_grant_request(&mut session, params)
        .expect("request the token")
    {
        Ok(granted) => granted.access_token.expose_secret().to_owned(),
        Err(err) => panic!("the token endpoint refused the assertion: {err:?}"),
    }
}

/// The mailbox an app-only Graph token acts on.
pub fn msgraph_user() -> String {
    env::var("MSGRAPH_USER_ID").unwrap_or_else(|_| String::from(MSGRAPH_USER))
}

/// An app-only Graph token, traded for the app's client secret (RFC 6749
/// section 4.4).
pub fn msgraph_token() -> String {
    let var = |name: &str| {
        env::var(name).unwrap_or_else(|_| {
            panic!(
                "set MSGRAPH_TENANT_ID, MSGRAPH_CLIENT_ID and MSGRAPH_CLIENT_SECRET \
                 to mint a token ({name} is missing)"
            )
        })
    };
    let tenant = var("MSGRAPH_TENANT_ID");
    let client_id = var("MSGRAPH_CLIENT_ID");

    let token_uri: Url = format!("https://login.microsoftonline.com/{tenant}/oauth2/v2.0/token")
        .parse()
        .expect("the token URI is a URL");
    let view = Shared(Arc::default());
    let mut app = App::new(&view);
    let mut session = Oauth20Session::new(token_uri, client_id.as_str());
    session.client_secret = Some(SecretString::from(var("MSGRAPH_CLIENT_SECRET")));

    let params = Oauth20ClientCredentialsRequestParams {
        scope: [Cow::from(MSGRAPH_SCOPE)].into_iter().collect(),
    };

    match app
        .oauth20_client_credentials_request(&mut session, params)
        .expect("request the token")
    {
        Ok(granted) => granted.access_token.expose_secret().to_owned(),
        Err(err) => panic!("the token endpoint refused the client: {err:?}"),
    }
}

/// A vCard 4.0 named `<marker> <uid>`, as given and family names, so a
/// provider deriving the display name from them answers the same `FN`.
pub fn card(uid: &str, marker: &str) -> String {
    format!(
        "BEGIN:VCARD\r\n\
         VERSION:4.0\r\n\
         UID:{uid}\r\n\
         FN:{marker} {uid}\r\n\
         N:{uid};{marker};;;\r\n\
         END:VCARD\r\n",
    )
}

/// A one-hour event whose `SUMMARY` carries `marker`.
pub fn event(uid: &str, marker: &str) -> String {
    format!(
        "BEGIN:VCALENDAR\r\n\
         VERSION:2.0\r\n\
         PRODID:-//pimalaya//neverest live tests//EN\r\n\
         BEGIN:VEVENT\r\n\
         UID:{uid}\r\n\
         DTSTAMP:20260101T000000Z\r\n\
         DTSTART:20261110T090000Z\r\n\
         DTEND:20261110T100000Z\r\n\
         SUMMARY:Live {marker}\r\n\
         END:VEVENT\r\n\
         END:VCALENDAR\r\n",
    )
}

/// An RFC 5322 message whose `Message-ID` is `<tag@pimalaya.org>`.
pub fn message(tag: &str, to: &str) -> String {
    format!(
        "From: Neverest <{to}>\r\n\
         To: {to}\r\n\
         Subject: {tag}\r\n\
         Date: Thu, 01 Jan 2026 00:00:00 +0000\r\n\
         Message-ID: <{tag}@pimalaya.org>\r\n\
         MIME-Version: 1.0\r\n\
         Content-Type: text/plain; charset=utf-8\r\n\
         \r\n\
         Sent by the neverest live tests.\r\n",
    )
}

/// The flags of an item, empty when unknown.
pub fn flags(item: &PimdirItem) -> BTreeSet<String> {
    item.flags.known().cloned().unwrap_or_default()
}

/// The live items of `collection` in the store at `store`, each with its
/// summary, in the kind's order, read through the io-pimdir neverest links.
pub fn store_items(store: &Path, collection: &str) -> Vec<PimdirItem> {
    PimdirReader::open(store)
        .expect("open the store")
        .list_summaries(collection, None, 10_000)
        .expect("list the collection")
}

/// The retained items of `collection` in the store at `store`.
pub fn retained_items(store: &Path, collection: &str) -> Vec<PimdirItem> {
    PimdirReader::open(store)
        .expect("open the store")
        .list_retained(collection, None, 10_000)
        .expect("list the retained items")
}

/// The queue rows of the store at `store` still pending.
pub fn pending_actions(store: &Path) -> Vec<PimdirPendingAction> {
    PimdirReader::open(store)
        .expect("open the store")
        .list_pending_actions()
        .expect("list the queue")
}

/// The link ids of `items`, in their order.
pub fn link_ids(items: &[PimdirItem]) -> Vec<&str> {
    items.iter().map(|item| item.link_id.0.as_str()).collect()
}

/// What a listing names an item by: a card's name, an event's summary, a
/// message's subject.
pub fn summary_text(item: &PimdirItem) -> &str {
    match &item.summary {
        Some(PimdirSummary::Contact(contact)) => &contact.full_name,
        Some(PimdirSummary::Event(event)) => &event.summary,
        Some(PimdirSummary::Mail(mail)) => &mail.subject,
        _ => "",
    }
}

/// The result a `--json` run prints last, after the events it streams.
pub fn json_result(stdout: &str) -> serde_json::Value {
    serde_json::Deserializer::from_str(stdout)
        .into_iter()
        .last()
        .expect("a JSON result")
        .expect("a JSON result")
}

/// The report of the first account of the result a `--json` sync printed,
/// the only one a run over one account covers.
pub fn json_report(stdout: &str) -> serde_json::Value {
    json_result(stdout)["accounts"][0]["report"].clone()
}

/// Whether the list `key` of the report a `--json` sync printed is empty:
/// every key is printed, so its presence says nothing.
pub fn none(stdout: &str, key: &str) -> bool {
    json_report(stdout)[key]
        .as_array()
        .is_some_and(Vec::is_empty)
}

/// The rows of a report's `errors` tagged `kind`, the list a failure was
/// reported under before the failures were one list.
pub fn errors_of(report: &serde_json::Value, kind: &str) -> Vec<serde_json::Value> {
    let errors = report["errors"].as_array().cloned().unwrap_or_default();
    errors
        .into_iter()
        .filter(|row| row["kind"] == kind)
        .collect()
}

/// Every queued row of the list `list` (`submitted`, `intents`) a run
/// tried: those it performed, `error` `null` and `parked` `false`, then
/// those that failed, from the report's `errors`.
pub fn attempts(report: &serde_json::Value, list: &str) -> Vec<serde_json::Value> {
    let mut rows = report[list].as_array().cloned().unwrap_or_default();
    for row in &mut rows {
        row["code"] = serde_json::Value::Null;
        row["error"] = serde_json::Value::Null;
        row["parked"] = serde_json::Value::Bool(false);
    }

    rows.extend(errors_of(report, list));
    rows
}
