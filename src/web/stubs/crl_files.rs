//! Revocation lists in the browser: there is no S/MIME to check them for.
#![allow(dead_code, unused_variables)]
use super::*;

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CrlInfo {
    pub id: String,
    pub issuer: String,
    pub next_update: Option<i64>,
    pub revoked: usize,
}

impl Backend {
    pub fn crl_files(&self) -> Vec<std::path::PathBuf> {
        Vec::new()
    }
    pub(super) fn smime_crl_check(&self) -> Option<crate::manage::smime::CrlCheck> {
        None
    }
    pub fn crl_list(&self) -> Vec<CrlInfo> {
        Vec::new()
    }
    pub fn add_crl_file(&self, data: &[u8]) -> Result<usize> {
        anyhow::bail!("Revocation lists aren't available in the browser")
    }
    pub fn check_revocation(&self, id: &str, fetcher: &dyn crate::manage::smime::revocation::RevocationFetcher) -> Option<(String, bool)> {
        None
    }
    pub fn remove_crl_file(&self, id: &str) -> Result<()> {
        Ok(())
    }
}
