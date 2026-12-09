//! # Bootstrap catalogue
//!
//! The io-free catalogue of what runs before any connection: loading the
//! configuration (files and environment) and running the secret commands,
//! which may prompt on the terminal.

io_free::app! {
    fs: io_free_hosts::fs::std;
    env: io_free_hosts::env::std;
    process: io_free_hosts::process::std;
}

impl App<'static> {
    /// The bootstrap catalogue, lending the terminal to a secret command
    /// when there is one.
    pub fn boot() -> Self {
        let mut app = Self::new(&());
        app.modules.process.terminal = true;
        app
    }
}
