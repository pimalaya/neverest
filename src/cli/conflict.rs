//! # Conflict command
//!
//! Lists the divergences runs parked, shows the bodies one is between, and
//! settles it.

use std::path::{Path, PathBuf};

use anyhow::{Context, Result, bail};
use clap::{ArgGroup, Parser, Subcommand};
use io_pimdir::client::reader::PimdirReader;
use log::warn;
use pimalaya_cli::{error::PartialOutcome, printer::Printer};
use pimalaya_config::command::CommandConfig;

use crate::{
    cli::sync::{LOCK_TIMEOUT, acquire_store_lock},
    config::{AccountConfig, Config},
    conflict::{
        self, Applied, Conflict, Sides,
        merger::Merger,
        report::{ConflictListOutput, ConflictResolveOutput, ConflictShowOutput, ConflictSummary},
    },
    error::pimdir_error,
    kind::Kind,
    sync::{driver, state::StoreState},
};

/// How many times a decision is recomputed against a moved remote before the
/// command gives up.
///
/// The retry hands a person who spent a minute in a merger the bodies that
/// arrived meanwhile and asks again; the cap keeps a store somebody else is
/// syncing hard from turning that into a loop.
const MAX_ATTEMPTS: usize = 3;

/// List, inspect and settle the divergences a run could not merge away.
///
/// Deciding is a command and never a run: nothing here is reached from a
/// sync, whatever is attached to its terminal.
#[derive(Debug, Parser)]
pub struct ConflictCommand {
    /// The verb to run.
    #[command(subcommand)]
    pub command: ConflictSubcommand,
}

/// The three things a person does about a divergence.
#[derive(Debug, Subcommand)]
pub enum ConflictSubcommand {
    /// List every divergence the accounts hold.
    List(ConflictListCommand),
    /// Print the three bodies one divergence is decided from.
    Show(ConflictShowCommand),
    /// Settle one divergence, by side or through the merger.
    Resolve(ConflictResolveCommand),
}

impl ConflictCommand {
    /// Dispatches to the verb the invocation named.
    pub fn execute(
        self,
        printer: &mut impl Printer,
        config_paths: &[PathBuf],
        accounts: &[String],
    ) -> Result<()> {
        match self.command {
            ConflictSubcommand::List(cmd) => cmd.execute(printer, config_paths, accounts),
            ConflictSubcommand::Show(cmd) => cmd.execute(printer, config_paths, accounts),
            ConflictSubcommand::Resolve(cmd) => cmd.execute(printer, config_paths, accounts),
        }
    }
}

/// List the items waiting for a decision, whichever run parked them, for
/// every account or those `-a` names.
///
/// An item whose diverging remote body no run has fetched yet is listed and
/// is not resolvable until one has.
#[derive(Debug, Parser)]
pub struct ConflictListCommand {}

impl ConflictListCommand {
    /// Reads the outstanding divergences of every account the run covers
    /// and prints them.
    pub fn execute(
        self,
        printer: &mut impl Printer,
        config_paths: &[PathBuf],
        accounts: &[String],
    ) -> Result<()> {
        let config = Config::load(config_paths)?;
        let mut conflicts = Vec::new();
        let mut uninitialized = Vec::new();

        for (name, account_config) in config.select(accounts)? {
            account_config
                .validate()
                .with_context(|| format!("Validate account {name}"))?;
            let dir = match initialized_store_dir(&name, &account_config)? {
                Some(dir) => dir,
                None if accounts.is_empty() => {
                    uninitialized.push(name);
                    continue;
                }
                None => return Err(driver::not_initialized(&name)),
            };
            let store = read(&name, &dir)?;
            let listed = conflict::list(&store, &name)?;
            conflicts.extend(listed.iter().map(ConflictSummary::from));
        }

        printer.out(ConflictListOutput {
            conflicts,
            uninitialized,
        })
    }
}

/// Show one divergence and the three bodies it is between: the base the last
/// sync agreed on, and what each side made of it.
#[derive(Debug, Parser)]
pub struct ConflictShowCommand {
    /// The item's public id, as `conflict list` shows it.
    #[arg(value_name = "ID")]
    pub id: i64,
    /// The source the divergence is on, for an item that diverged on more
    /// than one.
    #[arg(long, short = 's', value_name = "SOURCE")]
    pub source: Option<String>,
}

impl ConflictShowCommand {
    /// Reads one divergence and prints its three bodies.
    pub fn execute(
        self,
        printer: &mut impl Printer,
        config_paths: &[PathBuf],
        accounts: &[String],
    ) -> Result<()> {
        let (name, account_config) = account(config_paths, accounts, "Showing a conflict")?;
        let store = read(&name, &store_dir(&name, &account_config)?)?;

        let conflicts = conflict::list(&store, &name)?;
        let conflict = conflict::find(conflicts, self.id, self.source.as_deref())?;
        let sides = conflict.sides(&store.blobs())?;

        printer.out(ConflictShowOutput::new(&conflict, sides))
    }
}

/// Settle one divergence, by taking a side or by handing the bodies to the
/// configured merger.
///
/// `--prefer-local` and `--prefer-remote` discard the other side, which a
/// person may ask for by name and a background run must never do on its own.
/// The decision is refused when the store has observed a newer remote
/// revision since it was computed.
///
/// Exit code 3 means the interactive merger decided nothing, exiting
/// non-zero or leaving its output untouched: the conflict is exactly as it
/// was. An id no conflict of the account has fails coded
/// `conflict-not-found`.
#[derive(Debug, Parser)]
#[command(group = ArgGroup::new("side").required(true))]
pub struct ConflictResolveCommand {
    /// The item's public id, as `conflict list` shows it.
    #[arg(value_name = "ID")]
    pub id: i64,
    /// The source the divergence is on, for an item that diverged on more
    /// than one.
    #[arg(long, short = 's', value_name = "SOURCE")]
    pub source: Option<String>,
    /// Keep the store's body and discard the remote's.
    #[arg(long, group = "side")]
    pub prefer_local: bool,
    /// Keep the remote's body and discard the store's.
    #[arg(long, group = "side")]
    pub prefer_remote: bool,
    /// Hand the three bodies to the kind's merger (`contact.merger`,
    /// `calendar.merger`) and take back the one it writes.
    #[arg(long, short = 'i', group = "side")]
    pub interactive: bool,
}

impl ConflictResolveCommand {
    /// Settles one divergence and stages the decision through the queue.
    pub fn execute(
        self,
        printer: &mut impl Printer,
        config_paths: &[PathBuf],
        accounts: &[String],
    ) -> Result<()> {
        let (name, account_config) = account(config_paths, accounts, "Resolving a conflict")?;
        let dir = store_dir(&name, &account_config)?;

        self.resolve(printer, &name, &account_config, &dir)
    }

    /// The decision loop, from the bodies a merger is handed to the edit
    /// that settles the divergence.
    ///
    /// Nothing holds the store open across the decision: io-pimdir's owner
    /// lock lives on the handle, so keeping one would refuse every sync of
    /// that store while a person sits in an editor, the guard's very window.
    fn resolve(
        &self,
        printer: &mut impl Printer,
        name: &str,
        account_config: &AccountConfig,
        dir: &Path,
    ) -> Result<()> {
        for attempt in 1..=MAX_ATTEMPTS {
            let (conflict, sides) = {
                let store = read(name, dir)?;
                let conflicts = conflict::list(&store, name)?;
                let conflict = conflict::find(conflicts, self.id, self.source.as_deref())?;

                if !conflict.resolvable() {
                    bail!(
                        "Conflict {} is waiting for its diverging body, which the next sync fetches",
                        conflict.id
                    );
                }

                let sides = conflict.sides(&store.blobs())?;

                (conflict, sides)
            };

            let Some(body) = self.decide(account_config, &conflict, sides)? else {
                printer.out(ConflictResolveOutput::Aborted {
                    id: conflict.id.to_string(),
                })?;
                return Err(PartialOutcome::default().into());
            };

            let _lock = acquire_store_lock(dir, LOCK_TIMEOUT)?;

            match conflict.apply(dir, name, &body)? {
                Applied::Resolved(partial) => {
                    return printer.out(ConflictResolveOutput::Resolved {
                        id: conflict.id.to_string(),
                        collection: conflict.collection,
                        side: String::from(self.side()),
                        partial,
                    });
                }
                Applied::Settled => bail!(
                    "Conflict {} was settled while the decision was being made, so nothing was pushed",
                    conflict.id
                ),
                Applied::Moved(revision) => {
                    let revision = revision.unwrap_or_else(|| String::from("an unnamed one"));

                    if !self.interactive || attempt == MAX_ATTEMPTS {
                        bail!(
                            "The remote of conflict {} moved to revision {revision} while the decision was being made, so nothing was pushed",
                            conflict.id
                        );
                    }

                    warn!(
                        "the remote of conflict {} moved to revision {revision}, exporting it again",
                        conflict.id
                    );
                }
            }
        }

        bail!(
            "The remote of conflict {} keeps moving under the decision, so nothing was pushed",
            self.id
        )
    }

    /// The body this decision settles on, or `None` when the merger aborted.
    #[cfg_attr(
        not(any(
            feature = "carddav",
            feature = "caldav",
            feature = "msgraph",
            feature = "gpeople",
            feature = "gcal"
        )),
        allow(unused_variables)
    )]
    fn decide(
        &self,
        account_config: &AccountConfig,
        conflict: &Conflict,
        sides: Sides,
    ) -> Result<Option<Vec<u8>>> {
        if self.prefer_local {
            let Some(body) = sides.local else {
                bail!(
                    "The local side of conflict {} is not in the store",
                    conflict.id
                );
            };

            return Ok(Some(body));
        }

        if self.prefer_remote {
            let Some(body) = sides.remote else {
                bail!(
                    "The remote side of conflict {} is not in the store",
                    conflict.id
                );
            };

            return Ok(Some(body));
        }

        let kind = conflict.kind()?;
        let merger: Option<(&Option<CommandConfig>, &str)> = match kind {
            Kind::Mail => None,
            #[cfg(any(
                feature = "carddav",
                feature = "caldav",
                feature = "msgraph",
                feature = "gpeople",
                feature = "gcal"
            ))]
            Kind::Vcard => Some((&account_config.contact.merger, "contact.merger")),
            #[cfg(any(
                feature = "carddav",
                feature = "caldav",
                feature = "msgraph",
                feature = "gpeople",
                feature = "gcal"
            ))]
            Kind::Ical => Some((&account_config.calendar.merger, "calendar.merger")),
        };
        let Some((merger, key)) = merger else {
            bail!("Mail bodies are immutable, so no merger settles a mail conflict");
        };
        let Some(command) = merger else {
            bail!("No interactive merger is configured, name one with `{key}`");
        };

        let dir = tempfile::Builder::new()
            .prefix("neverest-conflict-")
            .tempdir()?;

        Merger::export(command, dir.path(), kind.extension(), &sides)?.run()
    }

    /// The side the decision took, for the report.
    fn side(&self) -> &'static str {
        if self.prefer_local {
            "local"
        } else if self.prefer_remote {
            "remote"
        } else {
            "merged"
        }
    }
}

/// Loads the configuration and takes the one account the invocation
/// leaves: an item is one account's, and so is its decision.
fn account(
    config_paths: &[PathBuf],
    accounts: &[String],
    what: &str,
) -> Result<(String, AccountConfig)> {
    let config = Config::load(config_paths)?;
    let (name, account_config) = config.select_one(accounts, what)?;

    account_config
        .validate()
        .with_context(|| format!("Validate account {name}"))?;

    Ok((name, account_config))
}

/// The account's store directory, refusing a store no account of this
/// neverest can read, and an account no `init` has initialized.
fn store_dir(name: &str, account_config: &AccountConfig) -> Result<PathBuf> {
    initialized_store_dir(name, account_config)?.ok_or_else(|| driver::not_initialized(name))
}

/// The account's store directory as [`store_dir`] reads it, `None` for an
/// account no `init` has initialized.
fn initialized_store_dir(name: &str, account_config: &AccountConfig) -> Result<Option<PathBuf>> {
    let dir = driver::store_dir(account_config)?;
    driver::check_store(&dir)?;

    if !dir.join("pimdir.db").exists() || !StoreState::load(&dir)?.initialized(name) {
        return Ok(None);
    }

    Ok(Some(dir))
}

/// Opens the account's store for reading only.
///
/// A reader owns nothing and takes no lock (pimdir STORAGE §8), so any number
/// of them run against a store a sync is holding. Every conflict command is a
/// read, and no read is a reason to keep a sync out.
fn read(name: &str, dir: &Path) -> Result<PimdirReader> {
    PimdirReader::open(dir)
        .map_err(pimdir_error)
        .with_context(|| format!("Read the store of account {name}"))
}

/// Its one test settles a card, which a build without a contacts backend
/// cannot parse.
#[cfg(all(
    test,
    any(
        feature = "carddav",
        feature = "caldav",
        feature = "msgraph",
        feature = "gpeople",
        feature = "gcal"
    )
))]
mod tests {
    use std::{
        fmt, fs,
        sync::PoisonError,
        thread,
        time::{Duration, Instant},
    };

    use anyhow::Result;
    use io_pimdir::{
        change::PimdirWriteOp,
        client::{PimdirSourceStore, PimdirStore},
        collection::PimdirCollectionId,
        object::PimdirObject,
        placement::{
            PimdirBase, PimdirFlags, PimdirHandle, PimdirLevel, PimdirLinkId, PimdirPlacement,
            PimdirSortKey, PimdirStatus,
        },
    };
    use pimalaya_cli::output::Bytes;
    use serde::Serialize;

    use crate::cli::conflict::*;
    use crate::{conflict::merger::SPAWNS, sync::storage::load_side};

    /// The account the seeded store is grouped under.
    const ACCOUNT: &str = "cards";

    /// The identity the seeded card states and the placement is linked by.
    const UID: &str = "uid:a";

    /// The revision the concurrent sync moves the store past.
    const REVISION: &str = "etag-2";

    /// How long a handshake step waits before failing the test rather than
    /// hanging the suite.
    const PATIENCE: Duration = Duration::from_secs(10);

    /// A [`Printer`] keeping what it was handed, so the test reads the
    /// command's own output.
    #[derive(Default)]
    struct TestPrinter(String);

    impl Printer for TestPrinter {
        fn out<T: fmt::Display + Serialize>(&mut self, data: T) -> Result<()> {
            self.0 = data.to_string();
            Ok(())
        }

        fn event<T: fmt::Display + Serialize>(&mut self, _event: T) -> Result<()> {
            Ok(())
        }

        fn out_bytes(&mut self, bytes: Bytes) -> Result<()> {
            self.0 = String::from_utf8_lossy(&bytes.data).into_owned();
            Ok(())
        }
    }

    /// A card carrying one phone number, stating the identity it is linked by.
    fn card(tel: &str) -> String {
        format!(
            "BEGIN:VCARD\r\nVERSION:4.0\r\nUID:{UID}\r\nFN:Jane Doe\r\nTEL:{tel}\r\nEND:VCARD\r\n"
        )
    }

    /// Seeds a store holding one card the engine marked conflicted, with all
    /// three bodies present, which is the state a decision is made from.
    fn store_with_conflict(dir: &Path) -> PimdirSourceStore {
        let mut store = PimdirStore::open(dir)
            .unwrap()
            .for_account(ACCOUNT)
            .for_source("dav")
            .unwrap();
        store.ensure_collection("contacts", "text/vcard").unwrap();

        let blobs = store.blobs();
        let stored = |body: String| PimdirWriteOp::StoreObject {
            object: PimdirObject {
                hash: blobs.hash(body.as_bytes()),
                size: body.len(),
            },
            body: Some(body.into_bytes()),
        };

        store
            .write(vec![
                stored(card("+1")),
                stored(card("+2")),
                stored(card("+3")),
                PimdirWriteOp::UpsertPlacement(PimdirPlacement {
                    collection: PimdirCollectionId("contacts".into()),
                    handle: PimdirHandle("card1".into()),
                    link_id: Some(PimdirLinkId(UID.into())),
                    object: Some(blobs.hash(card("+2").as_bytes())),
                    level: PimdirLevel::Full,
                    summary: None,
                    sort_key: PimdirSortKey::default(),
                    flags: PimdirFlags::default(),
                    status: PimdirStatus::Conflict,
                    conflict_revision: Some(String::from(REVISION)),
                    conflict_object: Some(blobs.hash(card("+3").as_bytes())),
                    base: Some(PimdirBase {
                        flags: PimdirFlags::default(),
                        revision: Some(String::from("etag-1")),
                        object: Some(blobs.hash(card("+1").as_bytes())),
                    }),
                    origin: None,
                    server_object_id: None,
                }),
            ])
            .unwrap();

        store
    }

    /// A sync runs while a person is in the merger, and the decision they
    /// come back with is recomputed against what arrived.
    ///
    /// The command once held the owner lock for its life, refusing the sync
    /// that moves a conflict revision. The probe takes owner.lock itself:
    /// io-pimdir counts owning handles per process, so `open` would succeed.
    #[cfg(unix)]
    #[test]
    fn a_store_written_under_the_merger_sends_the_decision_back_for_another_look() {
        let _spawning = SPAWNS.write().unwrap_or_else(PoisonError::into_inner);
        let dir = tempfile::tempdir().unwrap();
        let scripts = tempfile::tempdir().unwrap();
        drop(store_with_conflict(dir.path()));

        let entered = scripts.path().join("entered");
        let go = scripts.path().join("go");
        let attempts = scripts.path().join("attempts");
        let merger = scripts.path().join("merger.sh");
        fs::write(
            &merger,
            format!(
                "#!/bin/sh\n\
                 echo . >> {attempts}\n\
                 touch {entered}\n\
                 waited=0\n\
                 while [ ! -e {go} ]; do\n\
                   waited=$((waited + 1))\n\
                   [ \"$waited\" -gt 1000 ] && exit 3\n\
                   sleep 0.01\n\
                 done\n\
                 cp \"$2\" \"$4\"\n",
                attempts = attempts.display(),
                entered = entered.display(),
                go = go.display(),
            ),
        )
        .unwrap();

        let config: AccountConfig =
            toml::from_str(&format!("contact.merger = \"sh {}\"", merger.display())).unwrap();

        let watcher = {
            let entered = entered.clone();
            let go = go.clone();
            let dir = dir.path().to_path_buf();
            thread::spawn(move || {
                await_file(&entered);

                let owner = fs::File::options()
                    .read(true)
                    .write(true)
                    .open(dir.join("owner.lock"))
                    .unwrap();
                owner
                    .try_lock()
                    .expect("the store is unowned while the merger runs");
                drop(owner);

                let mut store = PimdirStore::open(&dir)
                    .expect("a store the merger does not own")
                    .for_account(ACCOUNT)
                    .for_source("dav")
                    .unwrap();
                let mut placement = load_side(&store, "contacts").unwrap().remove(0);
                placement.conflict_revision = Some(String::from("etag-3"));
                store
                    .write(vec![PimdirWriteOp::UpsertPlacement(placement)])
                    .unwrap();
                drop(store);

                fs::write(&go, b"").unwrap();
            })
        };

        let command = ConflictResolveCommand {
            id: 1,
            source: None,
            prefer_local: false,
            prefer_remote: false,
            interactive: true,
        };
        let mut printer = TestPrinter::default();
        command
            .resolve(&mut printer, ACCOUNT, &config, dir.path())
            .unwrap();
        watcher
            .join()
            .expect("the store is written under the merger");

        assert_eq!(
            fs::read_to_string(&attempts).unwrap().lines().count(),
            2,
            "the decision is exported again once the store moves under it",
        );
        assert!(printer.0.contains("Settled conflict 1"), "{}", printer.0);

        let store = PimdirStore::open(dir.path())
            .unwrap()
            .for_account(ACCOUNT)
            .for_source("dav")
            .unwrap();
        let placement = load_side(&store, "contacts").unwrap().remove(0);
        assert_ne!(placement.status, PimdirStatus::Conflict);
        assert_eq!(
            placement.object,
            Some(store.blobs().hash(card("+2").as_bytes())),
            "settled with the body the merger wrote, which is the local side",
        );
    }

    /// A card is never handed to the calendar's merger: an account naming
    /// only `calendar.merger` is told to name `contact.merger`, and the card
    /// stays parked.
    #[test]
    fn a_card_is_not_handed_to_the_calendar_merger() {
        let _owning = SPAWNS.read().unwrap_or_else(PoisonError::into_inner);
        let dir = tempfile::tempdir().unwrap();
        let scripts = tempfile::tempdir().unwrap();
        drop(store_with_conflict(dir.path()));

        let ran = scripts.path().join("ran");
        let merger = scripts.path().join("merger.sh");
        fs::write(
            &merger,
            format!("#!/bin/sh\ntouch {}\ncp \"$2\" \"$4\"\n", ran.display()),
        )
        .unwrap();

        let config: AccountConfig =
            toml::from_str(&format!("calendar.merger = \"sh {}\"", merger.display())).unwrap();
        let command = ConflictResolveCommand {
            id: 1,
            source: None,
            prefer_local: false,
            prefer_remote: false,
            interactive: true,
        };
        let err = command
            .resolve(&mut TestPrinter::default(), ACCOUNT, &config, dir.path())
            .unwrap_err();

        assert!(format!("{err:#}").contains("`contact.merger`"), "{err:#}");
        assert!(!ran.exists(), "the calendar's merger ran on a card");

        let store = PimdirStore::open(dir.path())
            .unwrap()
            .for_account(ACCOUNT)
            .for_source("dav")
            .unwrap();
        let placement = load_side(&store, "contacts").unwrap().remove(0);
        assert_eq!(placement.status, PimdirStatus::Conflict);
    }

    /// Polls for a file the merger writes, bounded so a failure fails the
    /// test rather than hanging the suite.
    fn await_file(path: &Path) {
        let deadline = Instant::now() + PATIENCE;
        while !path.exists() {
            assert!(
                Instant::now() < deadline,
                "{} never appeared",
                path.display()
            );
            thread::sleep(Duration::from_millis(10));
        }
    }
}
