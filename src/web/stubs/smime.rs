//! S/MIME in the browser: not available (it is OpenSSL's). Messages signed
//! or encrypted with S/MIME show as they arrive; certificates kept on other
//! devices aren't used here. The data types are S/MIME's own (`types.rs`),
//! so settings and verdicts read as elsewhere.
#![allow(dead_code, unused_variables)]
use crate::manage::store;
use anyhow::{Context, Result, bail};

#[path = "../../manage/smime/types.rs"]
mod types;
pub use types::*;

const ENTRY: &str = "smime:certificates";
const UNAVAILABLE: &str = "S/MIME isn't available in the browser. Use Picacho on your computer or phone for S/MIME mail.";

/// Stands in for OpenSSL's certificate: none is ever made here.
#[derive(Clone, Debug)]
pub struct X509(());

pub fn learn_capabilities(certs: &mut Certificates, verdict: &Verdict) -> bool {
    false
}
pub(crate) fn emails(cert: &X509) -> Vec<String> {
    Vec::new()
}
impl TokenIdentity {
    pub fn addresses(&self) -> Vec<String> {
        Vec::new()
    }
}

impl Certificates {
    pub fn load() -> Result<Self> {
        Ok(match store::read_secret_text(ENTRY)? {
            Some(json) => serde_json::from_str(&json).with_context(|| t!("manage-smime-the-s-mime-certificates-couldnt-be"))?,
            None => Self::default(),
        })
    }
    pub fn save(&self) -> Result<()> {
        store::write_secret_text(ENTRY, &serde_json::to_string(self)?)
    }
    pub fn list(&self) -> Vec<CertInfo> {
        Vec::new()
    }
    pub fn add_tokens(&mut self, found: Vec<TokenIdentity>) -> Vec<CertInfo> {
        Vec::new()
    }
    pub fn import_identity(&mut self, der: &[u8], password: &str) -> Result<CertInfo> {
        bail!(UNAVAILABLE)
    }
    pub fn import_certificate(&mut self, data: &[u8]) -> Result<CertInfo> {
        bail!(UNAVAILABLE)
    }
    pub fn remove(&mut self, fp: &str) {}
    pub(crate) fn token_for(&self, email: &str) -> Option<&TokenIdentity> {
        None
    }
    pub(crate) fn known(&self) -> Vec<X509> {
        Vec::new()
    }
    pub fn has_any_own(&self) -> bool {
        false
    }
    pub fn has_own(&self, email: &str) -> bool {
        false
    }
    pub fn has_cert(&self, email: &str) -> bool {
        false
    }
}

pub fn protect_with(certs: &Certificates, raw: &[u8], from: &str, to: &[String], sign: bool, encrypt: bool) -> Result<Vec<u8>> {
    bail!(UNAVAILABLE)
}
pub fn protect_with_options(
    certs: &Certificates,
    raw: &[u8],
    from: &str,
    to: &[String],
    sign: bool,
    encrypt: bool,
    hide_subject: bool,
) -> Result<Vec<u8>> {
    bail!(UNAVAILABLE)
}

pub struct CrlCheck {
    pub files: Vec<std::path::PathBuf>,
}
pub fn open(raw: &[u8], certs: &Certificates) -> Option<(Vec<u8>, Verdict, Option<X509>)> {
    None
}
pub fn open_checking_revocation(raw: &[u8], certs: &Certificates, crls: &CrlCheck) -> Result<Option<(Vec<u8>, Verdict, Option<X509>)>> {
    Ok(None)
}
pub fn learn(certs: &mut Certificates, signer: &X509, verdict: &Signature, from: &str) -> Result<bool> {
    Ok(false)
}

pub mod revocation {
    use anyhow::{Result, bail};
    pub trait RevocationFetcher {
        fn get(&self, url: &str) -> Result<Vec<u8>>;
        fn post_ocsp(&self, url: &str, der: &[u8]) -> Result<Vec<u8>>;
    }
    pub struct HttpFetcher(());
    impl HttpFetcher {
        pub fn new() -> Result<Self> {
            bail!(super::UNAVAILABLE)
        }
    }
    impl RevocationFetcher for HttpFetcher {
        fn get(&self, _url: &str) -> Result<Vec<u8>> {
            bail!(super::UNAVAILABLE)
        }
        fn post_ocsp(&self, _url: &str, _der: &[u8]) -> Result<Vec<u8>> {
            bail!(super::UNAVAILABLE)
        }
    }
    #[derive(Clone, Debug, PartialEq, Eq)]
    pub enum Status {
        Good,
        Revoked,
        Unknown(String),
    }
    pub struct CrlCache {
        pub folder: std::path::PathBuf,
    }
    pub fn status(
        cert: &super::X509,
        issuer: &super::X509,
        cache: &CrlCache,
        fetcher: Option<&dyn RevocationFetcher>,
        now: i64,
    ) -> Status {
        Status::Unknown(super::UNAVAILABLE.into())
    }
}

pub mod token {
    pub use super::TokenIdentity;
    use anyhow::{Result, bail};
    pub fn suggested_modules() -> Vec<String> {
        Vec::new()
    }
    pub fn discover(module_path: &str, pin: &str) -> Result<Vec<TokenIdentity>> {
        bail!(super::UNAVAILABLE)
    }
    pub fn unlock(identity: &TokenIdentity, pin: &str) -> Result<()> {
        bail!(super::UNAVAILABLE)
    }
}
