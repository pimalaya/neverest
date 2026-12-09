//! # The environment's proxy
//!
//! The built binary's connections, when no `proxy` table names one, go
//! through the first set of `all_proxy`, `ALL_PROXY`, `https_proxy` and
//! `HTTPS_PROXY`, whatever the protocol. Runs without any server: each
//! variable set names a scheme no proxy speaks, so a check fails naming
//! the variable it read, before anything is connected.

#![cfg(any(feature = "imap", feature = "carddav"))]

use std::{
    fs,
    process::{Command, Stdio},
};

use tempfile::TempDir;

/// The proxy variables, each cleared unless `vars` sets it.
const PROXY_VARS: [&str; 6] = [
    "all_proxy",
    "ALL_PROXY",
    "https_proxy",
    "HTTPS_PROXY",
    "no_proxy",
    "NO_PROXY",
];

/// Checks the one-source account `source` (its TOML keys) with the proxy
/// variables `vars`, and returns the `--json` report.
fn check(source: &str, vars: &[(&str, &str)]) -> String {
    let home = TempDir::new().unwrap();
    let store = home.path().join("store").display().to_string();
    let toml = format!("[accounts.a]\n{source}store.root = {store:?}\n");
    let config = home.path().join("config.toml");
    fs::write(&config, toml).unwrap();

    let mut command = Command::new(env!("CARGO_BIN_EXE_neverest"));
    command
        .args(["--json", "-c", &config.display().to_string(), "check"])
        .env("HOME", home.path())
        .env("XDG_CONFIG_HOME", home.path())
        .env("XDG_STATE_HOME", home.path())
        .env_remove("XDG_CONFIG_DIRS")
        .env_remove("RUST_LOG")
        .stdin(Stdio::null());

    for var in PROXY_VARS {
        command.env_remove(var);
    }

    command.envs(vars.iter().copied());

    let output = command.output().unwrap();
    assert_eq!(output.status.code(), Some(3), "{output:?}");

    String::from_utf8_lossy(&output.stdout).into_owned()
}

/// Whether `report` names `var` as the proxy that failed.
fn names(report: &str, var: &str) -> bool {
    report.contains(&format!("Invalid {var}:"))
}

/// An IMAP connection reads `https_proxy` when `all_proxy` is unset.
#[cfg(feature = "imap")]
#[test]
fn an_imap_connection_reads_https_proxy() {
    let source = "imap.server = \"imap://imap.example.invalid:143\"\n\
                  imap.sasl.plain.username = \"a\"\n\
                  imap.sasl.plain.password.raw = \"a\"\n";
    let vars = [("https_proxy", "htp://proxy.example.invalid:3128")];
    let report = check(source, &vars);

    assert!(names(&report, "https_proxy"), "{report}");
}

/// An HTTPS connection reads `all_proxy` before `https_proxy`, and
/// `https_proxy` when `all_proxy` is unset.
#[cfg(feature = "carddav")]
#[test]
fn an_https_connection_reads_all_proxy_first() {
    let source = "carddav.server = \"https://dav.example.invalid/\"\n\
                  carddav.auth.basic.username = \"a\"\n\
                  carddav.auth.basic.password.raw = \"a\"\n";
    let https = ("https_proxy", "htp://https.example.invalid:3128");
    let all = ("all_proxy", "htp://all.example.invalid:3128");

    let report = check(source, &[all, https]);
    assert!(names(&report, "all_proxy"), "{report}");
    assert!(!names(&report, "https_proxy"), "{report}");

    let report = check(source, &[https]);
    assert!(names(&report, "https_proxy"), "{report}");
}
