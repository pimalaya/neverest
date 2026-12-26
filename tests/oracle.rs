//! # Oracle
//!
//! The released binary and this one run over one scenario list, each on
//! fresh servers and a fresh store: what each step exits with and prints,
//! then what the store and the servers hold. The two transcripts must be
//! equal, but for the texts of errors (`error`, `sources`), which are no
//! contract.
//!
//! `NEVEREST_ORACLE_BIN` names the released binary; with
//! `NEVEREST_ORACLE_SELF` set, it runs against itself, which proves the
//! transcripts are stable; with `NEVEREST_ORACLE_DUMP` naming a directory,
//! both transcripts of each scenario are written there. The IMAP scenarios
//! need maddy, which
//! `NEVEREST_MADDY` names (the dev shell sets it):
//!
//! ```sh
//! nix develop --command cargo test --test oracle -- --ignored --test-threads 1
//! ```

#![cfg(any(feature = "imap", feature = "carddav"))]

#[cfg(feature = "carddav")]
mod fakedav;

#[cfg(all(feature = "imap", feature = "smtp"))]
use std::sync::mpsc;
use std::{
    env, fs,
    path::{Path, PathBuf},
    process::{Child, Command, Stdio},
    thread,
    time::{Duration, Instant},
};
#[cfg(feature = "imap")]
use std::{
    ffi::OsString,
    io::{BufRead, BufReader, Write},
    net::{TcpListener, TcpStream},
};

use io_pimdir::client::reader::PimdirReader;
use serde_json::Value;
use tempfile::TempDir;

#[cfg(feature = "carddav")]
use fakedav::{FakeDav, Faults};

const ORACLE_VAR: &str = "NEVEREST_ORACLE_BIN";
const SELF_VAR: &str = "NEVEREST_ORACLE_SELF";
const DUMP_VAR: &str = "NEVEREST_ORACLE_DUMP";
#[cfg(feature = "imap")]
const MADDY_VAR: &str = "NEVEREST_MADDY";
#[cfg(feature = "imap")]
const USER: &str = "test@localhost";
#[cfg(feature = "imap")]
const PASS: &str = "neverest-test";

/// What one binary did through a scenario, line by line.
#[derive(Default)]
struct Transcript {
    lines: Vec<String>,
    /// Text a line must not hold as is: the scenario's directories and
    /// ports, replaced by their names.
    masks: Vec<(String, String)>,
}

impl Transcript {
    fn mask(&mut self, text: impl ToString, name: &str) {
        self.masks.push((text.to_string(), name.to_string()));
    }

    fn push(&mut self, line: impl AsRef<str>) {
        let mut line = mask_times(line.as_ref());
        for (text, name) in &self.masks {
            line = line.replace(text, name);
        }
        self.lines.push(line);
    }
}

/// `text` with every RFC 3339 UTC time (`2026-12-07T08:09:42.446Z`)
/// replaced by `<time>`: a run's clock is no contract.
fn mask_times(text: &str) -> String {
    let shape = b"dddd-dd-ddTdd:dd:dd";
    let bytes = text.as_bytes();
    let mut out = String::with_capacity(text.len());
    let mut i = 0;

    while i < bytes.len() {
        let fits = bytes.len() - i >= shape.len()
            && shape.iter().zip(&bytes[i..]).all(|(want, got)| match want {
                b'd' => got.is_ascii_digit(),
                want => want == got,
            });

        if !fits {
            let ch = text[i..].chars().next().unwrap();
            out.push(ch);
            i += ch.len_utf8();
            continue;
        }

        let mut end = i + shape.len();
        while end < bytes.len() && (bytes[end] == b'.' || bytes[end].is_ascii_digit()) {
            end += 1;
        }
        if end < bytes.len() && bytes[end] == b'Z' {
            end += 1;
        }

        out.push_str("<time>");
        i = end;
    }

    out
}

/// The binary a scenario runs, and the directory its runs live in.
struct Run {
    bin: PathBuf,
    home: TempDir,
}

impl Run {
    fn new(bin: &Path) -> Self {
        Self {
            bin: bin.to_path_buf(),
            home: tempfile::tempdir().unwrap(),
        }
    }

    fn home(&self) -> &Path {
        self.home.path()
    }

    fn store(&self) -> PathBuf {
        self.home().join("store")
    }

    /// Writes the configuration `toml`, the store's root set first.
    fn config(&self, toml: &str) -> PathBuf {
        let path = self.home().join("config.toml");
        let toml = toml.replace(
            "<store>",
            &format!("{:?}", self.store().display().to_string()),
        );
        fs::write(&path, toml).unwrap();
        path
    }

    /// Runs the binary with `args`, recording its exit code and output.
    fn step(&self, out: &mut Transcript, args: &[&str]) {
        let output = Command::new(&self.bin)
            .args(args)
            .env("HOME", self.home())
            .env("XDG_CONFIG_HOME", self.home())
            .env("XDG_STATE_HOME", self.home())
            .env_remove("XDG_CONFIG_DIRS")
            .env_remove("RUST_LOG")
            .env_remove("all_proxy")
            .env_remove("ALL_PROXY")
            .env_remove("https_proxy")
            .env_remove("HTTPS_PROXY")
            .stdin(Stdio::null())
            .output()
            .unwrap();

        let args = args
            .join(" ")
            .replace(&self.home().display().to_string(), "<home>");
        out.push(format!("$ neverest {args}"));
        out.push(format!("exit {:?}", output.status.code()));

        push_stdout(out, &output.stdout);
    }

    /// Starts the binary with `args`, its output kept for [`Run::finish`].
    #[cfg(feature = "carddav")]
    fn spawn(&self, args: &[&str]) -> Child {
        Command::new(&self.bin)
            .args(args)
            .env("HOME", self.home())
            .env("XDG_CONFIG_HOME", self.home())
            .env("XDG_STATE_HOME", self.home())
            .env_remove("XDG_CONFIG_DIRS")
            .env_remove("RUST_LOG")
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .unwrap()
    }

    /// Records the exit code and output of a run [`Run::spawn`] started,
    /// named `what`.
    #[cfg(feature = "carddav")]
    fn finish(&self, out: &mut Transcript, what: &str, child: Child) {
        let output = child.wait_with_output().unwrap();
        out.push(format!("$ neverest {what}"));
        out.push(format!("exit {:?}", output.status.code()));
        push_stdout(out, &output.stdout);
    }

    /// Records what the store holds: collections, items, conflicts and
    /// queued actions.
    fn store_state(&self, out: &mut Transcript) {
        let Ok(reader) = PimdirReader::open(self.store()) else {
            out.push("store: none");
            return;
        };

        let mut collections = reader.list_collections().unwrap();
        collections.sort_by(|a, b| a.id.cmp(&b.id));

        for collection in collections {
            out.push(format!("collection {collection:?}"));

            for mut item in reader.list_items(&collection.id, None, 100_000).unwrap() {
                item.seq = 0;
                if let Some(retention) = item.retention.as_mut() {
                    retention.at = retention.at.as_ref().map(|_| String::from("<at>"));
                }
                out.push(format!("  item {item:?}"));
            }

            for action in reader.pending_actions(&collection.id).unwrap() {
                out.push(format!("  pending {action:?}"));
            }
        }

        for conflict in reader.list_conflicts(None).unwrap() {
            out.push(format!("conflict {conflict:?}"));
        }
    }
}

/// Records the lines a run printed, JSON ones normalized.
fn push_stdout(out: &mut Transcript, stdout: &[u8]) {
    for line in String::from_utf8_lossy(stdout).lines() {
        match serde_json::from_str::<Value>(line) {
            Ok(value) if is_progress(&value) => (),
            Ok(mut value) => {
                unmask_texts(&mut value);
                out.push(value.to_string());
            }
            Err(_) => out.push(line),
        }
    }
}

/// Whether `value` is a progress event, which a run emits as its clock
/// allows.
fn is_progress(value: &Value) -> bool {
    value["event"]
        .as_str()
        .is_some_and(|event| event.ends_with("-progressed"))
}

/// Sets aside the texts of errors (`error`, `sources`) and the store's own id
/// in a queue `handle`, keeping their place, and sorts every array: the order
/// collections run in parallel is no contract.
fn unmask_texts(value: &mut Value) {
    match value {
        Value::Object(map) => {
            for (key, value) in map.iter_mut() {
                match (key.as_str(), &mut *value) {
                    ("error", Value::String(text)) => *text = String::from("<text>"),
                    ("sources", Value::Array(_)) => *value = Value::String(String::from("<texts>")),
                    ("handle", Value::String(handle)) => {
                        if let Some((_, row)) = handle.split_once('.') {
                            *handle = format!("<store>.{row}");
                        }
                    }
                    _ => unmask_texts(value),
                }
            }
        }
        Value::Array(values) => {
            values.iter_mut().for_each(unmask_texts);
            values.sort_by_cached_key(|value| mask_times(&value.to_string()));
        }
        _ => (),
    }
}

/// Runs `scenario` with the released binary and this one, and fails on the
/// first line their transcripts differ, showing both around it.
fn compare(name: &str, scenario: impl Fn(&Path) -> Transcript) {
    let Some(released) = env::var_os(ORACLE_VAR).map(PathBuf::from) else {
        eprintln!("{ORACLE_VAR} unset, no released binary to compare with");
        return;
    };

    let current = match env::var_os(SELF_VAR) {
        Some(_) => released.clone(),
        None => PathBuf::from(env!("CARGO_BIN_EXE_neverest")),
    };

    let old = scenario(&released).lines;
    let new = scenario(&current).lines;

    if let Some(dir) = env::var_os(DUMP_VAR).map(PathBuf::from) {
        fs::create_dir_all(&dir).unwrap();
        fs::write(dir.join(format!("{name}.released")), old.join("\n")).unwrap();
        fs::write(dir.join(format!("{name}.current")), new.join("\n")).unwrap();
    }

    let differs = old.iter().zip(&new).position(|(old, new)| old != new);
    let Some(at) = differs.or((old.len() != new.len()).then(|| old.len().min(new.len()))) else {
        return;
    };

    let around = |lines: &[String]| {
        let from = at.saturating_sub(4);
        lines[from..lines.len().min(at + 4)].join("\n")
    };

    panic!(
        "transcripts differ at line {at}\n--- released ---\n{}\n--- current ---\n{}",
        around(&old),
        around(&new),
    );
}

#[cfg(feature = "imap")]
/// A maddy server on loopback, IMAP only, killed on drop.
struct Maddy {
    child: Child,
    port: u16,
    _dir: TempDir,
}

#[cfg(feature = "imap")]
impl Maddy {
    /// Starts maddy with one user, `None` when `NEVEREST_MADDY` is unset.
    fn start() -> Option<Self> {
        let Some(bin) = env::var_os(MADDY_VAR) else {
            eprintln!("{MADDY_VAR} unset, no maddy to test against");
            return None;
        };

        let dir = tempfile::tempdir().unwrap();
        let port = free_port();
        let state = dir.path().join("state");
        let runtime = dir.path().join("run");
        fs::create_dir_all(&state).unwrap();
        fs::create_dir_all(&runtime).unwrap();

        let config = dir.path().join("maddy.conf");
        let conf = format!(
            "hostname localhost\n\
             state_dir {}\n\
             runtime_dir {}\n\
             tls off\n\
             auth.pass_table local_authdb {{\n\
                 table sql_table {{\n\
                     driver sqlite3\n\
                     dsn credentials.db\n\
                     table_name passwords\n\
                 }}\n\
             }}\n\
             storage.imapsql local_mailboxes {{\n\
                 driver sqlite3\n\
                 dsn imapsql.db\n\
             }}\n\
             imap tcp://127.0.0.1:{port} {{\n\
                 auth &local_authdb\n\
                 storage &local_mailboxes\n\
                 insecure_auth yes\n\
             }}\n",
            state.display(),
            runtime.display(),
        );
        fs::write(&config, conf).unwrap();

        maddy_cli(
            &bin,
            &config,
            &["creds", "create", "--bcrypt-cost", "4", USER],
        );
        maddy_cli(&bin, &config, &["imap-acct", "create", USER]);

        let log = fs::File::create(dir.path().join("maddy.log")).unwrap();
        let child = Command::new(&bin)
            .arg("--config")
            .arg(&config)
            .arg("run")
            .stdin(Stdio::null())
            .stdout(log.try_clone().unwrap())
            .stderr(log)
            .spawn()
            .unwrap();
        let maddy = Self {
            child,
            port,
            _dir: dir,
        };

        let deadline = Instant::now() + Duration::from_secs(20);
        while TcpStream::connect(("127.0.0.1", port)).is_err() {
            assert!(Instant::now() < deadline, "maddy did not listen");
            thread::sleep(Duration::from_millis(50));
        }

        Some(maddy)
    }

    /// A session of another client, logged in.
    fn session(&self) -> Session {
        Session::open(self.port)
    }

    /// Records what the server holds: each mailbox, then each message's
    /// UID, flags and size, in UID order.
    fn state(&self, out: &mut Transcript, name: &str) {
        let mut session = self.session();
        let mut mailboxes: Vec<String> = session
            .run("LIST \"\" \"*\"")
            .iter()
            .filter_map(|line| line.rsplit_once(' ').map(|(_, name)| name.to_string()))
            .collect();
        mailboxes.sort();

        for mailbox in mailboxes {
            out.push(format!("{name} mailbox {mailbox}"));
            session.run(&format!("EXAMINE {mailbox}"));
            for line in session.run("UID FETCH 1:* (UID FLAGS RFC822.SIZE)") {
                out.push(format!("{name}   {line}"));
            }
        }
    }
}

#[cfg(feature = "imap")]
impl Drop for Maddy {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

#[cfg(feature = "imap")]
fn free_port() -> u16 {
    TcpListener::bind("127.0.0.1:0")
        .and_then(|listener| listener.local_addr())
        .unwrap()
        .port()
}

#[cfg(feature = "imap")]
/// Runs a maddy subcommand over `config`, the password on its stdin.
fn maddy_cli(bin: &OsString, config: &Path, args: &[&str]) {
    let mut child = Command::new(bin)
        .arg("--config")
        .arg(config)
        .args(args)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    child
        .stdin
        .take()
        .unwrap()
        .write_all(PASS.as_bytes())
        .unwrap();
    let output = child.wait_with_output().unwrap();
    assert!(output.status.success(), "`maddy {}` failed", args.join(" "));
}

#[cfg(feature = "imap")]
/// A bare IMAP client, the other client of the server.
struct Session {
    stream: BufReader<TcpStream>,
    tag: u32,
}

#[cfg(feature = "imap")]
impl Session {
    fn open(port: u16) -> Self {
        let stream = TcpStream::connect(("127.0.0.1", port)).unwrap();
        let mut session = Self {
            stream: BufReader::new(stream),
            tag: 0,
        };
        let greeting = session.line();
        assert!(greeting.starts_with("* OK"), "{greeting}");
        session.run(&format!("LOGIN \"{USER}\" \"{PASS}\""));
        session
    }

    fn line(&mut self) -> String {
        let mut line = String::new();
        self.stream.read_line(&mut line).unwrap();
        assert!(!line.is_empty(), "maddy closed the connection");
        line.trim_end().to_string()
    }

    /// Sends `command` and answers its untagged lines, failing unless `OK`.
    fn run(&mut self, command: &str) -> Vec<String> {
        self.tag += 1;
        let tag = format!("t{}", self.tag);
        write!(self.stream.get_mut(), "{tag} {command}\r\n").unwrap();

        let mut untagged = Vec::new();
        loop {
            let line = self.line();
            let Some(status) = line.strip_prefix(&format!("{tag} ")) else {
                untagged.push(line);
                continue;
            };
            assert!(status.starts_with("OK"), "`{command}`: {line}");
            return untagged;
        }
    }

    fn append(&mut self, mailbox: &str, body: &str) {
        self.run(&format!("APPEND {mailbox} {{{}+}}\r\n{body}", body.len()));
    }
}

#[cfg(feature = "imap")]
/// A message stating `id` as its `Message-ID`.
fn message(id: &str, size: usize) -> String {
    format!(
        "From: a@localhost\r\n\
         To: b@localhost\r\n\
         Subject: {id}\r\n\
         Date: Mon, 1 Dec 2026 10:00:00 +0000\r\n\
         Message-ID: <{id}@localhost>\r\n\
         \r\n\
         {}\r\n",
        "x".repeat(size),
    )
}

#[cfg(feature = "carddav")]
/// A vCard 4.0 named `uid`.
fn card(uid: &str, name: &str) -> String {
    format!("BEGIN:VCARD\r\nVERSION:4.0\r\nUID:{uid}\r\nFN:{name}\r\nEND:VCARD\r\n")
}

#[cfg(feature = "imap")]
/// The account lines of an IMAP endpoint on maddy's `port`.
fn imap_lines(prefix: &str, port: u16, password: &str) -> String {
    format!(
        "{prefix}imap.server = \"imap://127.0.0.1:{port}\"\n\
         {prefix}imap.starttls = false\n\
         {prefix}imap.sasl.plain.username = \"{USER}\"\n\
         {prefix}imap.sasl.plain.password.raw = \"{password}\"\n"
    )
}

#[cfg(feature = "carddav")]
/// The account lines of a CardDAV endpoint on `dav`.
fn dav_lines(prefix: &str, dav: &FakeDav) -> String {
    kind_lines(prefix, "carddav", dav)
}

#[cfg(feature = "carddav")]
/// The account lines of a `kind` endpoint (`carddav`, `caldav`) on `dav`.
fn kind_lines(prefix: &str, kind: &str, dav: &FakeDav) -> String {
    format!(
        "{prefix}{kind}.home = {:?}\n\
         {prefix}{kind}.auth.basic.username = \"u\"\n\
         {prefix}{kind}.auth.basic.password.raw = \"p\"\n",
        dav.home,
    )
}

#[cfg(all(feature = "carddav", feature = "caldav"))]
/// An iCalendar event `uid` titled `summary`.
fn event(uid: &str, summary: &str) -> String {
    format!(
        "BEGIN:VCALENDAR\r\nVERSION:2.0\r\nPRODID:-//oracle//EN\r\nBEGIN:VEVENT\r\n\
         UID:{uid}\r\nDTSTAMP:20261201T100000Z\r\nDTSTART:20261201T100000Z\r\n\
         SUMMARY:{summary}\r\nEND:VEVENT\r\nEND:VCALENDAR\r\n"
    )
}

#[cfg(feature = "carddav")]
/// A CardDAV pair over `src` and `dst`, synced once with what `src` holds.
fn synced_pair(run: &Run, out: &mut Transcript, src: &FakeDav, dst: &FakeDav) -> String {
    let config = run.config(&format!(
        "[accounts.pair]\nstore.root = <store>\n{}{}",
        dav_lines("sources.src.", src),
        dav_lines("targets.dst.", dst),
    ));
    let config = config.display().to_string();
    run.step(out, &["-c", &config, "--json", "sync", "--init"]);
    config
}

#[cfg(feature = "carddav")]
/// The cards a fake server holds, and the requests it read.
fn dav_state(dav: &FakeDav, out: &mut Transcript, name: &str) {
    out.push(format!("{name} cards {:?}", dav.names()));
    for method in [
        "PROPFIND",
        "REPORT",
        "GET",
        "PUT",
        "DELETE",
        "MKCOL",
        "PROPPATCH",
    ] {
        let requests = dav.requests(method);
        if !requests.is_empty() {
            out.push(format!("{name} {} {requests:?}", requests.len()));
        }
    }
}

#[cfg(all(feature = "imap", feature = "carddav"))]
#[test]
#[ignore = "runs two binaries, see the module documentation"]
fn the_contract_with_no_server_holds() {
    compare("the_contract_with_no_server_holds", |bin| {
        let run = Run::new(bin);
        let mut out = Transcript::default();
        out.mask(run.home().display(), "<home>");

        let down = free_port();
        out.mask(down, "<port>");

        run.step(&mut out, &[]);
        run.step(&mut out, &["--json", "sync", "--bogus"]);
        run.step(
            &mut out,
            &["-c", "/nonexistent/config.toml", "--json", "sync"],
        );

        let config = run.config(&format!(
            "[accounts.mail]\n\
             store.root = <store>\n\
             imap.server = \"imap://127.0.0.1:{down}\"\n\
             imap.starttls = false\n\
             imap.sasl.plain.username = \"u\"\n\
             imap.sasl.plain.password.raw = \"p\"\n\
             [accounts.book]\n\
             store.root = <store>\n\
             carddav.home = \"http://127.0.0.1:{down}/dav/\"\n\
             carddav.auth.basic.username = \"u\"\n\
             carddav.auth.basic.password.raw = \"p\"\n"
        ));
        let config = config.display().to_string();

        run.step(&mut out, &["-c", &config, "--json", "account", "list"]);
        run.step(&mut out, &["-c", &config, "--json", "account", "check"]);
        run.step(
            &mut out,
            &["-c", &config, "--json", "sync", "--init", "-a", "mail"],
        );
        run.step(
            &mut out,
            &["-c", &config, "--json", "sync", "--init", "-a", "book"],
        );
        run.step(&mut out, &["-c", &config, "--json", "sync", "--queue-only"]);
        run.store_state(&mut out);

        out
    });
}

#[cfg(feature = "imap")]
#[test]
#[ignore = "runs two binaries, see the module documentation"]
fn an_imap_source_syncs_then_finds_nothing_to_do() {
    compare("an_imap_source_syncs_then_finds_nothing_to_do", |bin| {
        let Some(maddy) = Maddy::start() else {
            return Transcript::default();
        };

        let run = Run::new(bin);
        let mut out = Transcript::default();
        out.mask(run.home().display(), "<home>");
        out.mask(maddy.port, "<port>");

        let mut session = maddy.session();
        session.run("CREATE Work");
        for i in 0..5 {
            session.append("INBOX", &message(&format!("inbox-{i}"), i * 1000));
        }
        session.append("Work", &message("work-0", 200 * 1024));
        session.run("SELECT INBOX");
        session.run("UID STORE 2 +FLAGS (\\Seen \\Flagged)");

        let config = run.config(&format!(
            "[accounts.mail]\nstore.root = <store>\n{}",
            imap_lines("", maddy.port, PASS),
        ));
        let config = config.display().to_string();

        run.step(&mut out, &["-c", &config, "--json", "sync", "--init"]);
        run.store_state(&mut out);
        maddy.state(&mut out, "server");

        run.step(&mut out, &["-c", &config, "--json", "sync"]);
        run.store_state(&mut out);

        session.run("SELECT INBOX");
        session.run("UID STORE 1 +FLAGS (\\Answered)");
        session.run("UID STORE 3 +FLAGS (\\Deleted)");
        session.run("EXPUNGE");
        session.append("INBOX", &message("inbox-new", 10));

        run.step(&mut out, &["-c", &config, "--json", "sync"]);
        run.store_state(&mut out);
        maddy.state(&mut out, "server");

        out
    });
}

#[cfg(feature = "imap")]
#[test]
#[ignore = "runs two binaries, see the module documentation"]
fn an_imap_pair_mirrors_both_ways() {
    compare("an_imap_pair_mirrors_both_ways", |bin| {
        let (Some(src), Some(dst)) = (Maddy::start(), Maddy::start()) else {
            return Transcript::default();
        };

        let run = Run::new(bin);
        let mut out = Transcript::default();
        out.mask(run.home().display(), "<home>");
        out.mask(src.port, "<src>");
        out.mask(dst.port, "<dst>");

        let mut session = src.session();
        for i in 0..3 {
            session.append("INBOX", &message(&format!("src-{i}"), 100));
        }

        let config = run.config(&format!(
            "[accounts.pair]\nstore.root = <store>\n{}{}",
            imap_lines("sources.src.", src.port, PASS),
            imap_lines("targets.dst.", dst.port, PASS),
        ));
        let config = config.display().to_string();

        run.step(&mut out, &["-c", &config, "--json", "sync", "--init"]);
        src.state(&mut out, "src");
        dst.state(&mut out, "dst");

        let mut other = dst.session();
        other.append("INBOX", &message("dst-0", 100));
        other.run("SELECT INBOX");
        other.run("UID STORE 1 +FLAGS (\\Seen)");
        session.run("SELECT INBOX");
        session.run("UID STORE 2 +FLAGS (\\Deleted)");
        session.run("EXPUNGE");

        run.step(&mut out, &["-c", &config, "--json", "sync"]);
        run.step(&mut out, &["-c", &config, "--json", "sync"]);
        run.store_state(&mut out);
        src.state(&mut out, "src");
        dst.state(&mut out, "dst");

        out
    });
}

#[cfg(feature = "imap")]
#[test]
#[ignore = "runs two binaries, see the module documentation"]
fn an_imap_login_refused_is_reported() {
    compare("an_imap_login_refused_is_reported", |bin| {
        let Some(maddy) = Maddy::start() else {
            return Transcript::default();
        };

        let run = Run::new(bin);
        let mut out = Transcript::default();
        out.mask(run.home().display(), "<home>");
        out.mask(maddy.port, "<port>");

        let config = run.config(&format!(
            "[accounts.mail]\nstore.root = <store>\n{}",
            imap_lines("", maddy.port, "wrong"),
        ));
        let config = config.display().to_string();

        run.step(&mut out, &["-c", &config, "--json", "account", "check"]);
        run.step(&mut out, &["-c", &config, "--json", "sync", "--init"]);
        run.store_state(&mut out);

        out
    });
}

#[cfg(feature = "carddav")]
#[test]
#[ignore = "runs two binaries, see the module documentation"]
fn a_carddav_pair_mirrors_and_fails_as_before() {
    compare("a_carddav_pair_mirrors_and_fails_as_before", |bin| {
        let src = FakeDav::start();
        let dst = FakeDav::start();
        src.put("a.vcf", &card("a", "A"));
        src.put("b.vcf", &card("b", "B"));

        let run = Run::new(bin);
        let mut out = Transcript::default();
        out.mask(run.home().display(), "<home>");
        out.mask(&src.home, "<src>");
        out.mask(&dst.home, "<dst>");

        let config = run.config(&format!(
            "[accounts.pair]\nstore.root = <store>\n{}{}",
            dav_lines("sources.src.", &src),
            dav_lines("targets.dst.", &dst),
        ));
        let config = config.display().to_string();

        run.step(&mut out, &["-c", &config, "--json", "sync", "--init"]);
        run.step(&mut out, &["-c", &config, "--json", "sync"]);
        dav_state(&src, &mut out, "src");
        dav_state(&dst, &mut out, "dst");

        src.put("a.vcf", &card("a", "A2"));
        src.remove("b.vcf");
        dst.put("c.vcf", &card("c", "C"));
        run.step(&mut out, &["-c", &config, "--json", "sync"]);
        run.store_state(&mut out);
        dav_state(&src, &mut out, "src");
        dav_state(&dst, &mut out, "dst");

        src.put("d.vcf", &card("d", "D"));
        dst.set_faults(Faults {
            sync_status: Some("500 Internal Server Error"),
            ..Faults::default()
        });
        run.step(&mut out, &["-c", &config, "--json", "sync"]);

        dst.set_faults(Faults {
            truncate: Some(1),
            ..Faults::default()
        });
        run.step(&mut out, &["-c", &config, "--json", "sync"]);
        run.store_state(&mut out);
        dav_state(&src, &mut out, "src");
        dav_state(&dst, &mut out, "dst");

        out
    });
}

#[cfg(feature = "carddav")]
#[test]
#[ignore = "runs two binaries, see the module documentation"]
fn a_carddav_server_closing_every_connection_syncs() {
    compare("a_carddav_server_closing_every_connection_syncs", |bin| {
        let src = FakeDav::start();
        let dst = FakeDav::start();
        src.set_faults(Faults {
            close: true,
            ..Faults::default()
        });
        dst.set_faults(Faults {
            close: true,
            ..Faults::default()
        });
        src.put("a.vcf", &card("a", "A"));
        src.put("b.vcf", &card("b", "B"));

        let run = Run::new(bin);
        let mut out = Transcript::default();
        out.mask(run.home().display(), "<home>");
        out.mask(&src.home, "<src>");
        out.mask(&dst.home, "<dst>");

        let config = run.config(&format!(
            "[accounts.pair]\nstore.root = <store>\n{}{}",
            dav_lines("sources.src.", &src),
            dav_lines("targets.dst.", &dst),
        ));
        let config = config.display().to_string();

        run.step(&mut out, &["-c", &config, "--json", "sync", "--init"]);
        src.put("c.vcf", &card("c", "C"));
        run.step(&mut out, &["-c", &config, "--json", "sync"]);
        run.store_state(&mut out);
        dav_state(&src, &mut out, "src");
        dav_state(&dst, &mut out, "dst");

        out
    });
}

#[cfg(all(feature = "carddav", feature = "caldav"))]
#[test]
#[ignore = "runs two binaries, see the module documentation"]
fn a_caldav_pair_mirrors_both_ways() {
    compare("a_caldav_pair_mirrors_both_ways", |bin| {
        let src = FakeDav::start_calendar();
        let dst = FakeDav::start_calendar();
        src.put("a.ics", &event("a", "A"));
        src.put("b.ics", &event("b", "B"));

        let run = Run::new(bin);
        let mut out = Transcript::default();
        out.mask(run.home().display(), "<home>");
        out.mask(&src.home, "<src>");
        out.mask(&dst.home, "<dst>");

        let config = run.config(&format!(
            "[accounts.pair]\nstore.root = <store>\n{}{}",
            kind_lines("sources.src.", "caldav", &src),
            kind_lines("targets.dst.", "caldav", &dst),
        ));
        let config = config.display().to_string();

        run.step(&mut out, &["-c", &config, "--json", "sync", "--init"]);
        run.step(&mut out, &["-c", &config, "--json", "sync"]);
        dav_state(&src, &mut out, "src");
        dav_state(&dst, &mut out, "dst");

        src.put("a.ics", &event("a", "A2"));
        src.remove("b.ics");
        dst.put("c.ics", &event("c", "C"));
        run.step(&mut out, &["-c", &config, "--json", "sync"]);
        run.store_state(&mut out);
        dav_state(&src, &mut out, "src");
        dav_state(&dst, &mut out, "dst");

        out
    });
}

#[cfg(feature = "carddav")]
#[test]
#[ignore = "runs two binaries, see the module documentation"]
fn a_card_edited_on_both_sides_parks() {
    compare("a_card_edited_on_both_sides_parks", |bin| {
        let src = FakeDav::start();
        let dst = FakeDav::start();
        src.put("a.vcf", &card("a", "A"));

        let run = Run::new(bin);
        let mut out = Transcript::default();
        out.mask(run.home().display(), "<home>");
        out.mask(&src.home, "<src>");
        out.mask(&dst.home, "<dst>");

        let config = synced_pair(&run, &mut out, &src, &dst);
        src.put("a.vcf", &card("a", "A from the source"));
        dst.put("a.vcf", &card("a", "A from the target"));

        run.step(&mut out, &["-c", &config, "--json", "sync"]);
        run.step(&mut out, &["-c", &config, "--json", "sync"]);
        run.step(&mut out, &["-c", &config, "--json", "conflict", "list"]);
        run.store_state(&mut out);
        dav_state(&src, &mut out, "src");
        dav_state(&dst, &mut out, "dst");

        out
    });
}

#[cfg(feature = "carddav")]
#[test]
#[ignore = "runs two binaries, see the module documentation"]
fn an_interrupted_run_resumes() {
    compare("an_interrupted_run_resumes", |bin| {
        let src = FakeDav::start();
        let dst = FakeDav::start();
        src.put("a.vcf", &card("a", "A"));

        let run = Run::new(bin);
        let mut out = Transcript::default();
        out.mask(run.home().display(), "<home>");
        out.mask(&src.home, "<src>");
        out.mask(&dst.home, "<dst>");

        let config = synced_pair(&run, &mut out, &src, &dst);
        src.put("b.vcf", &card("b", "B"));
        src.put("c.vcf", &card("c", "C"));
        src.set_faults(Faults {
            stall: true,
            ..Faults::default()
        });

        let child = run.spawn(&["-c", &config, "--json", "sync"]);
        let deadline = Instant::now() + Duration::from_secs(20);
        while !src.stalled() {
            assert!(Instant::now() < deadline, "the run never listed the source");
            thread::sleep(Duration::from_millis(10));
        }
        let pid = child.id().to_string();
        let killed = Command::new("kill").args(["-INT", &pid]).status().unwrap();
        assert!(killed.success());
        thread::sleep(Duration::from_millis(300));
        src.set_faults(Faults::default());
        run.finish(&mut out, "sync (interrupted)", child);

        run.step(&mut out, &["-c", &config, "--json", "sync"]);
        run.store_state(&mut out);
        dav_state(&src, &mut out, "src");
        dav_state(&dst, &mut out, "dst");

        out
    });
}

#[cfg(feature = "carddav")]
#[test]
#[ignore = "runs two binaries for minutes, see the module documentation"]
fn a_stalled_server_fails_at_the_deadline() {
    compare("a_stalled_server_fails_at_the_deadline", |bin| {
        let dav = FakeDav::start();
        dav.put("a.vcf", &card("a", "A"));

        let run = Run::new(bin);
        let mut out = Transcript::default();
        out.mask(run.home().display(), "<home>");
        out.mask(&dav.home, "<dav>");

        let config = run.config(&format!(
            "[accounts.solo]\nstore.root = <store>\n{}",
            dav_lines("", &dav),
        ));
        let config = config.display().to_string();
        run.step(&mut out, &["-c", &config, "--json", "init"]);

        dav.set_faults(Faults {
            stall: true,
            ..Faults::default()
        });
        let started = Instant::now();
        run.step(&mut out, &["-c", &config, "--json", "sync"]);
        let waited = started.elapsed().as_secs();
        out.push(format!("waited at least a minute: {}", waited >= 59));
        out.push(format!("waited at most two minutes: {}", waited <= 125));
        dav.set_faults(Faults::default());
        run.store_state(&mut out);

        out
    });
}

/// How the SMTP sink answers each message, in turn.
#[cfg(all(feature = "imap", feature = "smtp"))]
#[derive(Clone, Copy)]
enum Verdict {
    Accept,
    RefuseRcpt,
    HangUpAfterData,
}

/// Serves one SMTP session answering the messages with `verdicts` in turn
/// (a message past them accepted), sending back each message's data.
#[cfg(all(feature = "imap", feature = "smtp"))]
fn smtp_sink(verdicts: Vec<Verdict>) -> (u16, mpsc::Receiver<Vec<Vec<u8>>>) {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    let (tx, rx) = mpsc::channel();

    thread::spawn(move || {
        let mut taken = Vec::new();
        let Ok((stream, _)) = listener.accept() else {
            return;
        };
        let mut reader = BufReader::new(stream.try_clone().unwrap());
        let mut stream = stream;
        let mut verdicts = verdicts.into_iter();
        let mut verdict = Verdict::Accept;
        stream.write_all(b"220 sink\r\n").unwrap();

        loop {
            let mut line = String::new();
            if reader.read_line(&mut line).unwrap_or(0) == 0 {
                break;
            }
            let upper = line.to_ascii_uppercase();
            if upper.starts_with("EHLO") {
                stream.write_all(b"250 sink\r\n").unwrap();
            } else if upper.starts_with("MAIL") {
                verdict = verdicts.next().unwrap_or(Verdict::Accept);
                stream.write_all(b"250 ok\r\n").unwrap();
            } else if upper.starts_with("RCPT") && matches!(verdict, Verdict::RefuseRcpt) {
                stream.write_all(b"550 5.1.1 no such user\r\n").unwrap();
            } else if upper.starts_with("DATA") {
                stream.write_all(b"354 go\r\n").unwrap();
                let mut data = Vec::new();
                loop {
                    let mut line = Vec::new();
                    if reader.read_until(b'\n', &mut line).unwrap_or(0) == 0 || line == b".\r\n" {
                        break;
                    }
                    data.extend_from_slice(&line);
                }
                taken.push(data);
                if matches!(verdict, Verdict::HangUpAfterData) {
                    break;
                }
                stream.write_all(b"250 queued\r\n").unwrap();
            } else if upper.starts_with("QUIT") {
                let _ = stream.write_all(b"221 bye\r\n");
                break;
            } else {
                stream.write_all(b"250 ok\r\n").unwrap();
            }
        }
        let _ = tx.send(taken);
    });

    (port, rx)
}

/// How many messages the sink on `port` took, once its session ended: a
/// connection of the test's own ends the wait of a sink nobody reached.
#[cfg(all(feature = "imap", feature = "smtp"))]
fn drained(port: u16, taken: &mpsc::Receiver<Vec<Vec<u8>>>) -> String {
    drop(TcpStream::connect(("127.0.0.1", port)));
    match taken.recv_timeout(Duration::from_secs(10)) {
        Ok(taken) => taken.len().to_string(),
        Err(_) => String::from("no end"),
    }
}

#[cfg(all(feature = "imap", feature = "smtp"))]
#[test]
#[ignore = "runs two binaries, see the module documentation"]
fn queued_sends_are_handed_over_once() {
    use io_pimdir::{
        client::{PimdirStore, producer::PimdirProducer},
        collection::PimdirCollectionId,
        intent::PimdirSubmit,
    };

    compare("queued_sends_are_handed_over_once", |bin| {
        let verdicts = vec![
            Verdict::Accept,
            Verdict::RefuseRcpt,
            Verdict::HangUpAfterData,
        ];
        let (port, taken) = smtp_sink(verdicts);
        let (again, taken_again) = smtp_sink(Vec::new());

        let run = Run::new(bin);
        let mut out = Transcript::default();
        out.mask(run.home().display(), "<home>");

        let lines = |port: u16| {
            format!(
                "[accounts.send]\nstore.root = <store>\n\
                 imap.server = \"imap://127.0.0.1:{}\"\nimap.starttls = false\n\
                 imap.sasl.plain.username = \"u\"\nimap.sasl.plain.password.raw = \"p\"\n\
                 smtp.server = \"smtp://127.0.0.1:{port}\"\nsmtp.starttls = false\n",
                free_port(),
            )
        };
        let config = run.config(&lines(port)).display().to_string();

        let local = PimdirStore::open(run.store()).unwrap().local_dir().unwrap();
        fs::write(
            local.join("neverest.json"),
            r#"{"layout":2,"accounts":{"send":{}}}"#,
        )
        .unwrap();
        PimdirStore::open(run.store())
            .unwrap()
            .for_account("send")
            .for_source("send/imap")
            .unwrap()
            .ensure_collection("send/imap/Sent", "message/rfc822")
            .unwrap();

        let mut producer = PimdirProducer::open(run.store(), "oracle").unwrap();
        let mut ids = Vec::new();
        for i in 0..3 {
            let submit = PimdirSubmit {
                source: String::from("send/imap"),
                from: String::from("a@example.org"),
                rcpts: vec![String::from("b@example.org")],
                subject: Some(format!("send {i}")),
                copy: None::<PimdirCollectionId>,
            };
            let body = format!("Subject: send {i}\r\n\r\nbody {i}\r\n");
            let queued = producer
                .enqueue_with_body("send/imap/Sent", body.as_bytes(), |object| {
                    submit.to_action(object).unwrap()
                })
                .unwrap();
            ids.push(queued.handle.id);
        }
        drop(producer);

        run.step(
            &mut out,
            &[
                "-c",
                &config,
                "--json",
                "sync",
                "-a",
                "send",
                "--intents-only",
            ],
        );
        out.push(format!("taken {}", drained(port, &taken)));

        let config = run.config(&lines(again)).display().to_string();
        run.step(
            &mut out,
            &[
                "-c",
                &config,
                "--json",
                "sync",
                "-a",
                "send",
                "--intents-only",
            ],
        );
        let producer = PimdirProducer::open(run.store(), "oracle").unwrap();
        for id in ids {
            out.push(format!("row {:?}", producer.action_status(id).unwrap()));
        }
        drop(producer);
        out.push(format!("taken again {}", drained(again, &taken_again)));
        run.store_state(&mut out);

        out
    });
}
