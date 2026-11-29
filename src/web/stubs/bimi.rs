//! Brand logos (BIMI) in the browser: never shown. They need DMARC to have
//! passed, which isn't checked in the browser (see `stubs/auth.rs`), and
//! OpenSSL for the mark certificates.
#![allow(dead_code)]
use anyhow::{Result, bail};

pub const LOGO_SIZE: u32 = 128;

#[derive(Clone, Copy, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub enum MarkKind {
    Verified,
    Common,
}
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Record {
    pub location: String,
    pub authority: String,
}
#[derive(Clone, Debug)]
pub struct Mark {
    pub kind: MarkKind,
    pub holder: String,
    pub svg: Vec<u8>,
    pub until: i64,
    pub leaf: crate::manage::smime::X509,
    pub issuer: crate::manage::smime::X509,
}
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Missing {
    NotEligible,
    NoRecord,
    SelfAsserted,
    Invalid(String),
}
pub fn eligible(_dmarc: Option<&str>, _policy: Option<&str>) -> bool {
    false
}
pub fn author_domain(from: &str) -> Option<String> {
    let address = from.rsplit_once('<').map_or(from, |(_, a)| a.trim_end_matches('>'));
    let (_, domain) = address.trim().rsplit_once('@')?;
    Some(domain.to_ascii_lowercase())
}
pub fn record(_domain: &str) -> Result<Option<(Record, String)>> {
    Ok(None)
}
pub fn fetch_certificate(_url: &str) -> Result<Vec<u8>> {
    bail!("Not available in the browser")
}
pub fn verify(_pem: &[u8], _domains: &[&str], _now: i64) -> Result<Mark> {
    bail!("Not available in the browser")
}
pub fn rasterize(_svg: &[u8]) -> Result<Vec<u8>> {
    bail!("Not available in the browser")
}
