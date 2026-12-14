//! # IMAP backend
//!
//! The connection over neverest's own io-free host, plus the adapter that
//! maps io-imap's wire types onto the shared [`crate::collection`] and
//! [`crate::flag`] domain types.

pub mod backend;
pub mod body;
pub mod client;
#[cfg(test)]
pub mod fake;
pub mod host;
pub mod write;
