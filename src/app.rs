//! # Catalogue
//!
//! The io-free catalogue the HTTP and SMTP connections run on: an [`App`]
//! per connection, a pool being as many `App`, each over the [`NetView`] its
//! endpoint resolved for the run. Its modules are [`net`], recording each
//! exchange, and the environment, which the proxy decision reads.
//!
//! An IMAP connection runs on a catalogue of its own, adding io-imap's tags
//! and a body module ([`crate::imap::host`]). [`boot`] is the catalogue of
//! what runs before any connection: configuration and secret commands.
//!
//! [`NetView`]: io_free_hosts::net::view::NetView

pub mod boot;
pub mod net;

io_free::app! {
    net: crate::app::net;
    env: io_free_hosts::env::std;
}
