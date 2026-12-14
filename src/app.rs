//! # Catalogue
//!
//! The io-free catalogue the HTTP and SMTP connections run on: an [`App`]
//! per connection, a pool being as many `App`, each sharing the [`NetView`]
//! its endpoint resolved for the run.
//!
//! Its modules are [`net`], recording each exchange, the environment, which
//! the proxy decision reads, and the random source, which draws a SCRAM
//! client nonce.
//!
//! An IMAP connection runs on a catalogue of its own, adding a body module
//! ([`crate::imap::host`]). [`boot`] is the catalogue of what runs before
//! any connection: configuration and secret commands.
//!
//! [`NetView`]: io_net_std::view::NetView

pub mod boot;
pub mod net;

use io_free::app;

app! {
    net: crate::app::net;
    env: io_env_std;
    random: io_random_std;
}
