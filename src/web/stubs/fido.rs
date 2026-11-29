//! Security keys and passkeys (for Proton's sign-in) in the browser: none.
//! Proton isn't offered there (see `stubs/proton.rs`).
#![allow(dead_code)]
use anyhow::{Result, bail};
use serde_json::Value;
use std::sync::atomic::AtomicBool;
use std::sync::{Arc, Mutex};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Method {
    SecurityKey,
    Phone,
}
impl Method {
    pub fn offered() -> &'static [Self] {
        &[]
    }
    pub fn label(self) -> &'static str {
        match self {
            Self::SecurityKey => t!("sync-fido-use-a-security-key"),
            Self::Phone => t!("sync-fido-use-a-passkey-on-your-phone"),
        }
    }
}
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub enum Prompt {
    #[default]
    Idle,
    Insert,
    Touch,
    Working,
    Qr(String),
    Phone(&'static str),
}
#[derive(Debug)]
pub struct NeedsPin(pub &'static str);
impl std::fmt::Display for NeedsPin {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.0)
    }
}
impl std::error::Error for NeedsPin {}
pub struct Assertion {
    pub client_data_json: Vec<u8>,
    pub authenticator_data: Vec<u8>,
    pub signature: Vec<u8>,
    pub credential_id: Vec<u8>,
    pub user_handle: Option<Vec<u8>>,
}
pub struct RequestOptions(());
pub fn request_options(_options: &Value) -> Result<RequestOptions> {
    bail!("Security keys aren't available in the browser")
}
pub async fn assert(
    _method: Method,
    _options: RequestOptions,
    _client_data_json: &[u8],
    _client_data_hash: &[u8],
    _pin: Option<String>,
    _prompt: Arc<Mutex<Prompt>>,
    _cancel: &AtomicBool,
) -> Result<Assertion> {
    bail!("Security keys aren't available in the browser")
}
pub fn usable(_options: Option<&Value>) -> bool {
    false
}
