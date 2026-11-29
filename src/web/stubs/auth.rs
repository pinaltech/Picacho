//! DNS and sender checks in the browser.
//!
//! A web page has no resolver of its own, so lookups go to DNS over HTTPS
//! (Cloudflare's JSON API, through the site's relay): enough to discover
//! servers (SRV, MX) and read TXT records. Checking DKIM, SPF and DMARC
//! needs the message author's keys and a full resolver, so in the browser
//! those verdicts stay "not recorded", as when DNS can't be reached.
#![allow(dead_code)]
use crate::sync::mime::Details;
use anyhow::{Context, Result, bail};

pub const UNVERIFIABLE: &str = "unverifiable";

/// Signed List-Unsubscribe headers need DKIM, which isn't checked here.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SignedUnsubscribe {
    pub header: String,
    pub one_click: bool,
}
pub fn signed_unsubscribe(_raw: &[u8]) -> Option<SignedUnsubscribe> {
    None
}

/// Leaves the verdicts empty ("not recorded"), as with no DNS.
pub fn check(_raw: &[u8], details: &mut Details) {
    details.checked = true;
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Validation {
    Secure,
    Insecure,
    Bogus,
    Indeterminate,
}
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) struct DnsKeys {
    pub(crate) keys: Vec<Vec<u8>>,
    pub(crate) dnssec_validated: bool,
}
pub(crate) fn dns_keys(keys: Vec<Vec<u8>>, validation: Validation) -> DnsKeys {
    match validation {
        Validation::Bogus => DnsKeys::default(),
        v => DnsKeys { keys, dnssec_validated: v == Validation::Secure },
    }
}
/// DANE-published keys need DNSSEC validation a page can't do.
pub(crate) fn openpgpkey(_email: &str) -> Result<DnsKeys> {
    Ok(DnsKeys::default())
}
pub(crate) fn smimea(_email: &str) -> Result<DnsKeys> {
    Ok(DnsKeys::default())
}
pub(crate) fn dane(_domain: &str) -> Result<bool> {
    Ok(false)
}
pub(crate) fn mta_sts_id(domain: &str) -> Result<Option<String>> {
    for record in txt(&format!("_mta-sts.{domain}"))? {
        if let Some(rest) = record.strip_prefix("v=STSv1") {
            let id = rest
                .split(';')
                .filter_map(|p| p.trim().strip_prefix("id="))
                .next()
                .map(str::to_owned);
            return Ok(id);
        }
    }
    Ok(None)
}

/// One DNS-over-HTTPS question: the answers' data of `kind`.
fn lookup(name: &str, kind: &str) -> Result<Vec<String>> {
    let client = reqwest::blocking::Client::builder()
        .timeout(std::time::Duration::from_secs(10))
        .build()?;
    let answer: serde_json::Value = client
        .get("https://cloudflare-dns.com/dns-query")
        .query(&[("name", name), ("type", kind)])
        .header("Accept", "application/dns-json")
        .send()
        .with_context(|| t!("sync-auth-dns-isnt-available"))?
        .json()?;
    match answer.get("Status").and_then(|s| s.as_u64()) {
        Some(0) => {}
        // NXDOMAIN: nothing there.
        Some(3) => return Ok(Vec::new()),
        _ => bail!(t!("sync-auth-dns-isnt-available")),
    }
    let want = match kind {
        "TXT" => 16,
        "MX" => 15,
        "SRV" => 33,
        _ => 0,
    };
    Ok(answer
        .get("Answer")
        .and_then(|a| a.as_array())
        .into_iter()
        .flatten()
        .filter(|r| r.get("type").and_then(|t| t.as_u64()) == Some(want))
        .filter_map(|r| r.get("data").and_then(|d| d.as_str()).map(str::to_owned))
        .collect())
}

/// TXT records, each one's strings joined.
pub(crate) fn txt(name: &str) -> Result<Vec<String>> {
    Ok(lookup(name, "TXT")?
        .into_iter()
        .map(|d| {
            // `"part one" "part two"`
            let mut out = String::new();
            let mut quoted = false;
            let mut escaped = false;
            for c in d.chars() {
                match c {
                    _ if escaped => {
                        out.push(c);
                        escaped = false;
                    }
                    '\\' if quoted => escaped = true,
                    '"' => quoted = !quoted,
                    _ if quoted => out.push(c),
                    _ => {}
                }
            }
            if out.is_empty() { d.trim_matches('"').to_owned() } else { out }
        })
        .collect())
}

/// Mail servers (MX), most preferred first.
pub(crate) fn mx_hosts(domain: &str) -> Result<Vec<String>> {
    let mut found: Vec<(u16, String)> = lookup(domain, "MX")?
        .into_iter()
        .filter_map(|d| {
            let (pref, host) = d.split_once(' ')?;
            Some((pref.parse().ok()?, host.trim_end_matches('.').to_ascii_lowercase()))
        })
        .collect();
    found.sort();
    Ok(found.into_iter().map(|(_, h)| h).filter(|h| !h.is_empty()).collect())
}

/// SRV targets and ports, by priority then weight (RFC 2782); none where
/// the service is decidedly unavailable (target ".").
pub(crate) fn srv(name: &str) -> Result<Vec<(String, u16)>> {
    let mut found: Vec<(u16, std::cmp::Reverse<u16>, String, u16)> = lookup(name, "SRV")?
        .into_iter()
        .filter_map(|d| {
            let mut p = d.split_whitespace();
            let priority = p.next()?.parse().ok()?;
            let weight = p.next()?.parse().ok()?;
            let port = p.next()?.parse().ok()?;
            let target = p.next()?.trim_end_matches('.').to_ascii_lowercase();
            Some((priority, std::cmp::Reverse(weight), target, port))
        })
        .collect();
    found.sort();
    Ok(found
        .into_iter()
        .filter(|(_, _, t, _)| !t.is_empty())
        .map(|(_, _, t, p)| (t, p))
        .collect())
}
