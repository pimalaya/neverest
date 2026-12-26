//! # Bootstrap catalogue
//!
//! The io-free catalogue of what runs before any connection: loading the
//! configuration (files and environment) and running the secret commands,
//! which may prompt on the terminal.

use io_free::app;

app! {
    fs: io_fs_std;
    env: io_env_std;
    process: io_process_std;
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
