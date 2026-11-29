//! Sync: provider discovery, authentication, and incoming/outgoing protocols.
//! Protocol helpers never depend on Display and never mutate the message database.
#[cfg_attr(target_family = "wasm", path = "../web/stubs/auth.rs")]
pub mod auth;
#[cfg_attr(target_family = "wasm", path = "../web/stubs/bimi.rs")]
pub(crate) mod bimi;
pub mod caldav;
/// CTAP2 over NFC, for security keys held to a phone.
#[cfg(any(target_os = "android", target_os = "ios", test))]
pub(crate) mod ctap_nfc;
pub(crate) mod dsn;
pub mod carddav;
pub mod dav;
pub mod discover;
pub(crate) mod feed;
pub(crate) mod ews;
pub mod ical;
pub mod keys;
pub(crate) mod gmail;
pub(crate) mod google;
pub(crate) mod graph;
pub(crate) mod gss;
#[cfg_attr(target_family = "wasm", path = "../web/stubs/fido.rs")]
pub(crate) mod fido;
pub mod forwarding;
mod imap;
mod imap_ext;
pub(crate) mod jmap;
pub(crate) mod jscal;
pub(crate) mod masked_email;
pub mod mime;
pub mod msg;
pub mod models;
pub(crate) mod mta_sts;
pub mod oauth;
/// Pinal's zero-access key grant, for Pinal Mail's keys.
pub(crate) mod pinal_za;
/// PC/SC, for OpenPGP cards.
pub(crate) mod pcsc;
mod pop;
#[cfg_attr(target_family = "wasm", path = "../web/stubs/proton.rs")]
pub(crate) mod proton;
#[cfg_attr(target_family = "wasm", path = "../web/stubs/proton_push.rs")]
pub(crate) mod proton_push;
pub(crate) mod public_net;
pub(crate) mod rest;
pub(crate) mod retry;
pub(crate) mod sasl;
pub(crate) mod sieve;
pub(crate) mod sieve_parse;
pub(crate) mod tasks;
pub(crate) mod smtp;
pub(crate) mod stream;
pub(crate) mod transport;
pub(crate) mod websocket;
pub(crate) mod wire;
