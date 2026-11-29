//! Finds server settings from an email address, following the order used by
//! Thunderbird: the provider's own autoconfig file, the public ISPDB, the
//! domain's SRV records, Exchange's Autodiscover, the domain's MX records,
//! and finally well-known hostnames.
//!
//! JMAP (RFC 8620 §2.2) comes first where the domain names a JMAP server
//! itself, with an `_jmap._tcp` SRV record whose target is in the domain; a
//! target elsewhere, or a domain that only answers at `/.well-known/jmap`,
//! is used when nothing else is found. DNS answers aren't authenticated, so
//! a spoofed SRV record could otherwise send the password to any host with
//! a certificate of its own; a target in the domain must still show the
//! domain's certificate.
use crate::manage::model::{Account, Provider};
use std::{
    io::Read,
    net::{TcpStream, ToSocketAddrs},
    time::Duration,
};

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Settings {
    pub provider: Provider,
    pub incoming_host: String,
    pub incoming_port: u16,
    pub smtp_host: String,
    pub smtp_port: u16,
    /// The outgoing server takes TLS from the first byte (true) or
    /// STARTTLS (false), where the configuration says; `None` goes by the
    /// port (`model::smtp_implicit_tls`).
    pub smtp_tls: Option<bool>,
    /// The incoming server starts plain and is upgraded with STARTTLS
    /// (IMAP on 143, POP3's STLS on 110) rather than TLS from the start.
    pub incoming_starttls: bool,
    /// The organization's single sign-on, where the domain's configuration
    /// says its servers take OAuth2 tokens (Thunderbird's `<oAuth2>`).
    pub sso: Option<crate::manage::model::Sso>,
    /// The incoming server's user name, where the configuration's
    /// `<username>` makes it something other than the address itself
    /// (placeholders filled in: `%EMAILLOCALPART%` and the like).
    pub username: Option<String>,
}
/// IMAP on the standard TLS port with nothing else known, for literals
/// that fill in only some fields (`..Default::default()`).
impl Default for Settings {
    fn default() -> Self {
        Self {
            provider: Provider::Imap,
            incoming_host: String::new(),
            incoming_port: 993,
            smtp_host: String::new(),
            smtp_port: 587,
            smtp_tls: None,
            incoming_starttls: false,
            sso: None,
            username: None,
        }
    }
}
impl Settings {
    /// A JMAP server, which sends mail too.
    fn jmap(host: &str, port: u16) -> Self {
        Self {
            provider: Provider::Jmap,
            incoming_host: host.to_owned(),
            incoming_port: port,
            smtp_host: host.to_owned(),
            smtp_port: port,
            smtp_tls: None,
            incoming_starttls: false,
            sso: None,
            username: None,
        }
    }
    fn hosted(provider: Provider) -> Self {
        let a = Account::new(provider);
        Self {
            provider,
            incoming_host: a.incoming_host,
            incoming_port: a.incoming_port,
            smtp_host: a.smtp_host,
            smtp_port: a.smtp_port,
            smtp_tls: a.smtp_tls,
            incoming_starttls: a.incoming_starttls,
            sso: None,
            username: None,
        }
    }
}

/// An address's domain, in its ASCII form: international ones (`münchen.de`,
/// RFC 5890) as their A-labels (`xn--mnchen-3ya.de`, UTS #46 processing),
/// which DNS and the servers' certificates use.
pub fn domain(email: &str) -> Option<String> {
    let (local, domain) = email.trim().rsplit_once('@')?;
    let domain = idna::domain_to_ascii(domain.trim_end_matches('.')).ok()?;
    (!local.is_empty() && crate::sync::mta_sts::is_domain(&domain)).then_some(domain)
}

pub fn discover(email: &str) -> Option<Settings> {
    let domain = domain(email)?;
    if let Some(found) = known(&domain) {
        return Some(found);
    }
    let domain = domain.as_str();
    crate::sys::thread::scope(|s| {
        let srv = s.spawn(|| jmap_srv(domain));
        let well_known = s.spawn(|| jmap_well_known(domain));
        let direct = [
            format!("https://autoconfig.{domain}/mail/config-v1.1.xml"),
            format!("https://{domain}/.well-known/autoconfig/mail/config-v1.1.xml"),
            ispdb(domain),
        ]
        .map(|url| s.spawn(move || fetch_config(&url, email)));
        let mx = s.spawn(|| mx_host(domain));
        let mail_srv = s.spawn(|| mail_srv(domain));
        let autodiscover = s.spawn(|| autodiscover(email, domain));
        // The domain names its JMAP server, in the domain: that is what it
        // wants used. One elsewhere waits until the HTTPS sources are asked.
        let srv = srv.join().ok().flatten();
        if let Some(found) = srv
            .as_ref()
            .filter(|f| in_domain(&f.incoming_host, domain))
        {
            return Some(found.clone());
        }
        for job in direct {
            if let Ok(Some(found)) = job.join() {
                return Some(found);
            }
        }
        // The domain's own SRV records for mail (RFC 6186).
        if let Ok(Some(found)) = mail_srv.join() {
            return Some(found);
        }
        // Exchange's Autodiscover, for domains whose servers run it.
        if let Ok(Some(found)) = autodiscover.join() {
            return Some(found);
        }
        if let Ok(Some(mx)) = mx.join() {
            if let Some(found) = known_mx(&mx) {
                return Some(found);
            }
            for base in base_domains(&mx) {
                if base != domain
                    && let Some(found) = fetch_config(&ispdb(&base), email)
                {
                    return Some(found);
                }
            }
        }
        if let Some(found) = srv {
            return Some(found);
        }
        if let Ok(Some(found)) = well_known.join() {
            return Some(found);
        }
        probe(domain)
    })
}

/// Whether `host` is `domain` or a host under it.
pub(crate) fn in_domain(host: &str, domain: &str) -> bool {
    let host = host.trim_end_matches('.').to_ascii_lowercase();
    host == domain || host.ends_with(&format!(".{domain}"))
}

/// The JMAP server a domain's `_jmap._tcp` SRV record names.
fn jmap_srv(domain: &str) -> Option<Settings> {
    let (host, port) = crate::sync::auth::srv(&format!("_jmap._tcp.{domain}"))
        .ok()?
        .into_iter()
        .next()?;
    Some(Settings::jmap(&host, port))
}

/// The mail servers a domain's SRV records name (RFC 6186): IMAP or POP3,
/// TLS from the start preferred (RFC 8314 §5.1), and submission. As for
/// JMAP, only targets in the domain itself are used, since DNS answers
/// aren't authenticated (RFC 6186 §6).
fn mail_srv(domain: &str) -> Option<Settings> {
    let first = |service: &str| {
        crate::sync::auth::srv(&format!("_{service}._tcp.{domain}"))
            .ok()?
            .into_iter()
            .find(|(host, _)| in_domain(host, domain))
    };
    let (provider, (incoming_host, incoming_port), incoming_starttls) =
        if let Some(found) = first("imaps") {
            (Provider::Imap, found, false)
        } else if let Some(found) = first("pop3s") {
            (Provider::Pop3, found, false)
        } else if let Some(found) = first("imap") {
            (Provider::Imap, found, true)
        } else {
            (Provider::Pop3, first("pop3")?, true)
        };
    let ((smtp_host, smtp_port), smtp_tls) = match first("submissions") {
        Some(found) => (found, true),
        None => (first("submission")?, false),
    };
    Some(Settings {
        provider,
        incoming_host,
        incoming_port,
        smtp_host,
        smtp_port,
        smtp_tls: Some(smtp_tls),
        incoming_starttls,
        sso: None,
        username: None,
    })
}

/// Whether the domain's web server answers as a JMAP server would, before
/// signing in: a session resource that wants credentials (401 with a Basic
/// or Bearer challenge), or a redirect to one on another host (Fastmail's
/// sends `fastmail.com` on to `api.fastmail.com`).
fn jmap_well_known(domain: &str) -> Option<Settings> {
    let client = reqwest::blocking::Client::builder()
        .min_tls_version(reqwest::tls::Version::TLS_1_2)
        .timeout(Duration::from_secs(5))
        .redirect(reqwest::redirect::Policy::none())
        .build()
        .ok()?;
    let response = client
        .get(format!("https://{domain}/.well-known/jmap"))
        .send()
        .ok()?;
    jmap_answer(
        domain,
        response.status().as_u16(),
        response
            .headers()
            .get(reqwest::header::WWW_AUTHENTICATE)
            .and_then(|v| v.to_str().ok()),
        response
            .headers()
            .get(reqwest::header::LOCATION)
            .and_then(|v| v.to_str().ok()),
    )
}
/// The JMAP server an unauthenticated `/.well-known/jmap` answer shows.
fn jmap_answer(
    domain: &str,
    status: u16,
    challenge: Option<&str>,
    location: Option<&str>,
) -> Option<Settings> {
    match status {
        401 => {
            let challenge = challenge?.to_ascii_lowercase();
            (challenge.starts_with("basic") || challenge.starts_with("bearer"))
                .then(|| Settings::jmap(domain, 443))
        }
        301 | 302 | 307 | 308 => {
            let base = url::Url::parse(&format!("https://{domain}/.well-known/jmap")).ok()?;
            let next = base.join(location?).ok()?;
            (next.scheme() == "https" && next.path().contains("jmap")).then(|| {
                Settings::jmap(
                    next.host_str().unwrap_or(domain),
                    next.port().unwrap_or(443),
                )
            })
        }
        _ => None,
    }
}

fn ispdb(domain: &str) -> String {
    format!("https://autoconfig.thunderbird.net/v1.1/{domain}")
}

/// Whether `domain` is `name` under a top-level domain, directly
/// (`fastmail.fm`) or under a country's second level (`hotmail.co.uk`), and
/// not a name under someone else's domain (`fastmail.example.com`).
fn brand(domain: &str, name: &str) -> bool {
    let Some(rest) = domain.strip_prefix(name).and_then(|r| r.strip_prefix('.')) else {
        return false;
    };
    match rest.split_once('.') {
        None => !rest.is_empty(),
        Some((second, tld)) => {
            matches!(second, "co" | "com" | "net" | "org" | "ne" | "or")
                && !tld.is_empty()
                && !tld.contains('.')
        }
    }
}

fn known(domain: &str) -> Option<Settings> {
    let microsoft = ["hotmail", "outlook", "live", "windowslive"]
        .iter()
        .any(|p| brand(domain, p))
        || domain == "msn.com";
    let fastmail = brand(domain, "fastmail") || domain == "messagingengine.com";
    if matches!(domain, "gmail.com" | "googlemail.com") {
        Some(Settings::hosted(Provider::Gmail))
    } else if microsoft {
        Some(Settings::hosted(Provider::Outlook))
    } else if fastmail {
        Some(Settings::jmap(crate::sync::oauth::FASTMAIL_JMAP, 443))
    } else {
        None
    }
}

/// Custom domains hosted by Google Workspace or Microsoft 365.
fn known_mx(mx: &str) -> Option<Settings> {
    if mx.ends_with(".google.com") || mx.ends_with(".googlemail.com") {
        Some(Settings::hosted(Provider::Gmail))
    } else if mx.ends_with(".outlook.com") {
        Some(Settings::hosted(Provider::Outlook))
    } else if mx.ends_with(".messagingengine.com") {
        // A custom domain at Fastmail.
        Some(Settings::jmap(crate::sync::oauth::FASTMAIL_JMAP, 443))
    } else {
        None
    }
}

fn base_domains(host: &str) -> Vec<String> {
    let labels: Vec<_> = host.split('.').filter(|l| !l.is_empty()).collect();
    let mut out = Vec::new();
    for n in [2, 3] {
        if labels.len() >= n {
            out.push(labels[labels.len() - n..].join("."));
        }
    }
    out
}

fn fetch_config(url: &str, email: &str) -> Option<Settings> {
    let client = reqwest::blocking::Client::builder()
        .min_tls_version(reqwest::tls::Version::TLS_1_2)
        .timeout(Duration::from_secs(5))
        .redirect(reqwest::redirect::Policy::limited(3))
        // A redirect to plain http would let anyone on the network choose
        // the servers (and the single sign-on) the account is set up with.
        .https_only(true)
        .build()
        .ok()?;
    let response = client.get(url).send().ok()?;
    if !response.status().is_success() {
        return None;
    }
    let mut body = String::new();
    response.take(256 * 1024).read_to_string(&mut body).ok()?;
    parse_config(&body, email)
}

/// Parses a Mozilla autoconfig document (Thunderbird's `config-v1.1.xml`)
/// as XML, so comments, CDATA and character entities read as XML says.
/// Only transports this client supports are accepted: TLS from the start
/// or STARTTLS, never plain. Incoming servers with TLS from the start are
/// preferred, then IMAP over POP3. `email` fills in the placeholders.
pub fn parse_config(xml: &str, email: &str) -> Option<Settings> {
    // A document type declaration may define entities that expand without
    // end; roxmltree refuses one that grows too large, and the document is
    // at most 256 KiB (`fetch_config`).
    let doc = roxmltree::Document::parse(xml).ok()?;
    let root = doc.root_element();
    if root.tag_name().name() != "clientConfig" {
        return None;
    }
    let provider_node = child(root, "emailProvider")?;
    let fill = |text: &str| substitute(text, email);
    // (kind, host, port, STARTTLS, user name)
    let mut incoming: Option<(Provider, String, u16, bool, Option<String>)> = None;
    // The incoming server signs in with tokens only (single sign-on).
    let mut oauth_only = false;
    for server in children(provider_node, "incomingServer") {
        let kind = match server.attribute("type") {
            Some("imap") => Provider::Imap,
            Some("pop3") => Provider::Pop3,
            _ => continue,
        };
        let starttls = match text(server, "socketType").as_deref() {
            Some("SSL") => false,
            Some("STARTTLS") => true,
            _ => continue,
        };
        let (Some(host), Some(port)) = (text(server, "hostname"), port(server)) else {
            continue;
        };
        let host = fill(&host).to_ascii_lowercase();
        // A host name, nothing else: the document (from the web) names the
        // servers the password is sent to.
        if !crate::sync::mta_sts::is_domain(&host) {
            continue;
        }
        // Rank: TLS from the start first, then IMAP.
        let rank = |kind: Provider, starttls: bool| (!starttls, kind == Provider::Imap);
        let better = match &incoming {
            None => true,
            Some((existing, _, _, tls, _)) => rank(kind, starttls) > rank(*existing, *tls),
        };
        if better {
            let methods = authentications(server);
            oauth_only = !methods.is_empty() && methods.iter().all(|a| a.eq_ignore_ascii_case("OAuth2"));
            let username = text(server, "username").map(|u| fill(&u)).filter(|u| !u.is_empty());
            incoming = Some((kind, host, port, starttls, username));
        }
    }
    // TLS from the start preferred over STARTTLS (RFC 8314 §3.3).
    let mut smtp: Option<(String, u16, bool)> = None;
    for server in children(provider_node, "outgoingServer") {
        if server.attribute("type") != Some("smtp") {
            continue;
        }
        let (Some(host), Some(port)) = (text(server, "hostname"), port(server)) else {
            continue;
        };
        let host = fill(&host).to_ascii_lowercase();
        if !crate::sync::mta_sts::is_domain(&host) {
            continue;
        }
        let tls = match text(server, "socketType").as_deref() {
            Some("STARTTLS") => false,
            Some("SSL") => true,
            _ => continue,
        };
        if smtp.as_ref().is_none_or(|(.., existing)| tls && !*existing) {
            smtp = Some((host, port, tls));
        }
    }
    let (
        (kind, incoming_host, incoming_port, incoming_starttls, username),
        (smtp_host, smtp_port, smtp_tls),
    ) = (incoming?, smtp?);
    let provider = if incoming_host.ends_with(".gmail.com") {
        Provider::Gmail
    } else if incoming_host.ends_with(".office365.com") || incoming_host.ends_with(".outlook.com") {
        Provider::Outlook
    } else {
        kind
    };
    // Gmail and Outlook have their own sign-in; others' OAuth2 is the
    // organization's.
    let sso = if matches!(provider, Provider::Imap | Provider::Pop3) && oauth_only {
        sso_of(root)
    } else {
        None
    };
    // The address itself is what the account signs in with anyway.
    let username = username.filter(|u| !u.eq_ignore_ascii_case(email.trim()));
    Some(Settings {
        provider,
        incoming_host,
        incoming_port,
        smtp_host,
        smtp_port,
        smtp_tls: Some(smtp_tls),
        incoming_starttls,
        sso,
        username,
    })
}

/// A server's `<authentication>` methods.
fn authentications(server: roxmltree::Node<'_, '_>) -> Vec<String> {
    children(server, "authentication")
        .map(|n| n.text().unwrap_or_default().trim().to_owned())
        .collect()
}
/// The configuration's `<oAuth2>` block (Thunderbird's extension): the
/// identity provider's issuer and the scopes the mail servers want. Only an
/// https issuer is taken; its endpoints come from its own metadata, not from
/// this file, which could have come over a redirect. Thunderbird's files
/// name the issuer's host only, with `authURL` under it (Keycloak's
/// `/realms/<name>/protocol/openid-connect/auth`): the issuer is the
/// authURL's path up to its protocol part, where it has one.
fn sso_of(root: roxmltree::Node<'_, '_>) -> Option<crate::manage::model::Sso> {
    let block = child(root, "oAuth2")?;
    let issuer = text(block, "issuer")?;
    let auth = text(block, "authURL").and_then(|u| url::Url::parse(&u).ok());
    let issuer = if issuer.contains("://") {
        issuer.clone()
    } else if let Some(auth) = auth.filter(|a| a.host_str() == Some(issuer.as_str())) {
        let path = auth.path();
        let base = ["/protocol/openid-connect/", "/oauth2/", "/oauth/", "/connect/", "/application/o/"]
            .iter()
            .find_map(|marker| path.find(marker).map(|i| &path[..i]))
            .unwrap_or("");
        format!("https://{issuer}{base}")
    } else {
        format!("https://{issuer}")
    };
    let parsed = url::Url::parse(&issuer).ok()?;
    (parsed.scheme() == "https" && parsed.host_str().is_some()).then(|| crate::manage::model::Sso {
        issuer: issuer.trim_end_matches('/').to_owned(),
        scope: text(block, "scope").unwrap_or_default().split_whitespace().collect::<Vec<_>>().join(" "),
    })
}
/// The child elements of `node` named `name`.
fn children<'a, 'input>(
    node: roxmltree::Node<'a, 'input>,
    name: &'static str,
) -> impl Iterator<Item = roxmltree::Node<'a, 'input>> {
    node.children()
        .filter(move |n| n.is_element() && n.tag_name().name() == name)
}
fn child<'a, 'input>(node: roxmltree::Node<'a, 'input>, name: &'static str) -> Option<roxmltree::Node<'a, 'input>> {
    children(node, name).next()
}
/// The text of `node`'s child `name`, trimmed: its text and CDATA, with
/// entities expanded and comments left out.
fn text(node: roxmltree::Node<'_, '_>, name: &'static str) -> Option<String> {
    let element = child(node, name)?;
    let joined: String = element
        .children()
        .filter(|n| n.is_text())
        .filter_map(|n| n.text())
        .collect();
    Some(joined.trim().to_owned())
}
fn port(server: roxmltree::Node<'_, '_>) -> Option<u16> {
    text(server, "port")?.parse().ok().filter(|p| *p > 0)
}
/// The placeholders Thunderbird's configurations use, filled in for
/// `email`: `%EMAILADDRESS%`, `%EMAILLOCALPART%` and `%EMAILDOMAIN%`.
fn substitute(text: &str, email: &str) -> String {
    let email = email.trim();
    let (local, domain) = email.rsplit_once('@').unwrap_or(("", email));
    let domain = self::domain(email).unwrap_or_else(|| domain.to_ascii_lowercase());
    text.replace("%EMAILADDRESS%", email)
        .replace("%EMAILLOCALPART%", local)
        .replace("%EMAILDOMAIN%", &domain)
}

/// Exchange's Autodiscover (the "POX" form, [MS-OXDSCLI] §3.1.5): an
/// XML request posted to the domain's two well-known addresses, asking for
/// the settings of mail clients that speak the standard protocols
/// (`outlook/responseschema/2006a`). Only https is asked, with no redirect
/// to another host followed: the answer names the servers the password
/// goes to, and a redirect would let a network or a lookalike name them.
fn autodiscover(email: &str, domain: &str) -> Option<Settings> {
    let client = reqwest::blocking::Client::builder()
        .min_tls_version(reqwest::tls::Version::TLS_1_2)
        .timeout(Duration::from_secs(5))
        .redirect(reqwest::redirect::Policy::none())
        .https_only(true)
        .build()
        .ok()?;
    let request = autodiscover_request(email);
    for url in [
        format!("https://{domain}/autodiscover/autodiscover.xml"),
        format!("https://autodiscover.{domain}/autodiscover/autodiscover.xml"),
    ] {
        let Ok(response) = client
            .post(&url)
            .header("Content-Type", "text/xml; charset=utf-8")
            .body(request.clone())
            .send()
        else {
            continue;
        };
        if !response.status().is_success() {
            continue;
        }
        let mut body = String::new();
        if response.take(256 * 1024).read_to_string(&mut body).is_err() {
            continue;
        }
        if let Some(found) = parse_autodiscover(&body, email) {
            return Some(found);
        }
    }
    None
}
/// The Autodiscover request for `email`, escaped as XML text.
fn autodiscover_request(email: &str) -> String {
    let email = email
        .trim()
        .replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;");
    format!(
        r#"<?xml version="1.0" encoding="utf-8"?>
<Autodiscover xmlns="http://schemas.microsoft.com/exchange/autodiscover/outlook/requestschema/2006">
  <Request>
    <EMailAddress>{email}</EMailAddress>
    <AcceptableResponseSchema>http://schemas.microsoft.com/exchange/autodiscover/outlook/responseschema/2006a</AcceptableResponseSchema>
  </Request>
</Autodiscover>"#
    )
}
/// The IMAP, POP3 and SMTP settings in an Autodiscover answer
/// ([MS-OXDSCLI] §2.2.4: `Protocol` elements of `Type` IMAP, POP3 and
/// SMTP, each with `Server`, `Port` and `SSL`/`Encryption`). TLS is
/// required: `Encryption` of TLS or SSL, or `SSL` on. On port 993, 995 or
/// 465, TLS comes first; elsewhere, it is STARTTLS. An answer that only
/// redirects (`Action` of redirectAddr/redirectUrl) is not followed.
pub fn parse_autodiscover(xml: &str, email: &str) -> Option<Settings> {
    let doc = roxmltree::Document::parse(xml).ok()?;
    let account = doc
        .descendants()
        .find(|n| n.is_element() && n.tag_name().name() == "Account")?;
    if child(account, "AccountType").is_some_and(|_| text(account, "AccountType").as_deref() != Some("email")) {
        return None;
    }
    // (kind, host, port, starttls, login name)
    let mut incoming: Option<(Provider, String, u16, bool, Option<String>)> = None;
    let mut smtp: Option<(String, u16, bool)> = None;
    for protocol in children(account, "Protocol") {
        let Some(kind) = text(protocol, "Type") else { continue };
        let (Some(host), Some(port)) = (
            text(protocol, "Server").map(|h| h.trim_end_matches('.').to_ascii_lowercase()),
            text(protocol, "Port").and_then(|p| p.parse::<u16>().ok()).filter(|p| *p > 0),
        ) else {
            continue;
        };
        if !crate::sync::mta_sts::is_domain(&host) {
            continue;
        }
        let encrypted = match text(protocol, "Encryption").as_deref() {
            Some(e) => matches!(e.to_ascii_lowercase().as_str(), "tls" | "ssl" | "auto"),
            None => text(protocol, "SSL").is_none_or(|v| v.eq_ignore_ascii_case("on")),
        };
        if !encrypted {
            continue;
        }
        let implicit = matches!(port, 993 | 995 | 465);
        let login = text(protocol, "LoginName").filter(|l| !l.is_empty());
        let rank = |kind: Provider, starttls: bool| (!starttls, kind == Provider::Imap);
        match kind.to_ascii_uppercase().as_str() {
            k @ ("IMAP" | "POP3") => {
                let kind = if k == "IMAP" { Provider::Imap } else { Provider::Pop3 };
                if incoming
                    .as_ref()
                    .is_none_or(|(existing, _, _, tls, _)| rank(kind, !implicit) > rank(*existing, *tls))
                {
                    incoming = Some((kind, host, port, !implicit, login));
                }
            }
            "SMTP" => {
                if smtp.as_ref().is_none_or(|(.., tls)| implicit && !*tls) {
                    smtp = Some((host, port, implicit));
                }
            }
            _ => {}
        }
    }
    let ((provider, incoming_host, incoming_port, incoming_starttls, login), (smtp_host, smtp_port, smtp_tls)) =
        (incoming?, smtp?);
    Some(Settings {
        provider,
        incoming_host,
        incoming_port,
        smtp_host,
        smtp_port,
        smtp_tls: Some(smtp_tls),
        incoming_starttls,
        sso: None,
        username: login.filter(|l| !l.eq_ignore_ascii_case(email.trim())),
    })
}

/// The domain's most preferred mail server, through the system's DNS
/// resolver, so no third-party DNS service learns the address being
/// configured.
fn mx_host(domain: &str) -> Option<String> {
    // A plain DNS name only (international ones in their ASCII form): one
    // starting with `-` would be read as one of dig's options.
    let domain = match url::Host::parse(domain).ok()? {
        url::Host::Domain(d) if super::mta_sts::is_domain(&d) => d,
        _ => return None,
    };
    // The resolver Picacho already uses for its DNS checks: on every
    // platform, not only where a `dig` program is installed.
    crate::sync::auth::mx_hosts(&domain)
        .ok()?
        .into_iter()
        .find(|h| !h.is_empty())
}
#[cfg(test)]
fn parse_mx(output: &str) -> Option<String> {
    output
        .lines()
        .filter_map(|line| {
            let (priority, host) = line.trim().split_once(' ')?;
            Some((
                priority.parse::<u32>().ok()?,
                host.trim().trim_end_matches('.'),
            ))
        })
        .filter(|(_, host)| !host.is_empty())
        .min_by_key(|(priority, _)| *priority)
        .map(|(_, host)| host.to_ascii_lowercase())
}

fn open(host: &str, port: u16) -> bool {
    let Ok(addrs) = (host, port).to_socket_addrs() else {
        return false;
    };
    addrs
        .take(2)
        .any(|addr| TcpStream::connect_timeout(&addr, Duration::from_secs(3)).is_ok())
}

fn probe(domain: &str) -> Option<Settings> {
    let first_open = |candidates: Vec<(String, u16)>| {
        crate::sys::thread::scope(|s| {
            let jobs: Vec<_> = candidates
                .into_iter()
                .map(|(host, port)| s.spawn(move || open(&host, port).then_some((host, port))))
                .collect();
            jobs.into_iter().find_map(|j| j.join().ok().flatten())
        })
    };
    let (incoming, smtp) = crate::sys::thread::scope(|s| {
        let incoming = s.spawn(|| {
            first_open(vec![
                (format!("imap.{domain}"), 993),
                (format!("mail.{domain}"), 993),
                (format!("pop.{domain}"), 995),
                (format!("pop3.{domain}"), 995),
            ])
            .or_else(|| {
                // Only STARTTLS: IMAP on 143, POP3 on 110 (STLS).
                first_open(vec![
                    (format!("imap.{domain}"), 143),
                    (format!("mail.{domain}"), 143),
                    (format!("pop.{domain}"), 110),
                    (format!("pop3.{domain}"), 110),
                ])
            })
        });
        let smtp = s.spawn(|| {
            // TLS from the start first (RFC 8314 §3.3), then STARTTLS.
            first_open(vec![
                (format!("smtp.{domain}"), 465),
                (format!("mail.{domain}"), 465),
            ])
            .or_else(|| {
                first_open(vec![
                    (format!("smtp.{domain}"), 587),
                    (format!("mail.{domain}"), 587),
                ])
            })
        });
        (incoming.join().ok().flatten(), smtp.join().ok().flatten())
    });
    let ((incoming_host, incoming_port), (smtp_host, smtp_port)) = (incoming?, smtp?);
    Some(Settings {
        provider: if matches!(incoming_port, 995 | 110) {
            Provider::Pop3
        } else {
            Provider::Imap
        },
        incoming_host,
        incoming_port,
        smtp_host,
        smtp_port,
        smtp_tls: None,
        incoming_starttls: matches!(incoming_port, 143 | 110),
        sso: None,
        username: None,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    const FASTMAIL: &str = r#"<?xml version="1.0"?>
<clientConfig version="1.1">
  <emailProvider id="fastmail.fm">
    <incomingServer type="pop3">
      <hostname>pop.fastmail.com</hostname><port>995</port><socketType>SSL</socketType>
    </incomingServer>
    <incomingServer type="imap">
      <hostname>imap.fastmail.com</hostname><port>143</port><socketType>STARTTLS</socketType>
    </incomingServer>
    <incomingServer type='imap'>
      <hostname> imap.%EMAILDOMAIN% </hostname>
      <port>993</port>
      <socketType>SSL</socketType>
    </incomingServer>
    <outgoingServer type="smtp">
      <hostname>smtp.fastmail.com</hostname><port>25</port><socketType>plain</socketType>
    </outgoingServer>
    <outgoingServer type="smtp">
      <hostname>smtp.fastmail.com</hostname><port>465</port><socketType>SSL</socketType>
    </outgoingServer>
  </emailProvider>
</clientConfig>"#;

    #[test]
    fn parses_autoconfig_and_prefers_tls_imap() {
        assert_eq!(
            parse_config(FASTMAIL, "a@fastmail.com"),
            Some(Settings {
                provider: Provider::Imap,
                incoming_host: "imap.fastmail.com".into(),
                incoming_port: 993,
                smtp_host: "smtp.fastmail.com".into(),
                smtp_port: 465,
                smtp_tls: Some(true),
                incoming_starttls: false,
                sso: None,
                username: None,
            })
        );
        assert_eq!(parse_config("<html>not found</html>", "x.com"), None);
        // Only STARTTLS offered: taken, and marked so.
        let only = FASTMAIL
            .replace("<port>993</port>\n      <socketType>SSL</socketType>", "<port>143</port><socketType>STARTTLS</socketType>")
            .replace("<port>995</port><socketType>SSL</socketType>", "<port>110</port><socketType>plain</socketType>");
        let found = parse_config(&only, "a@fastmail.com").unwrap();
        assert_eq!((found.provider, found.incoming_port, found.incoming_starttls), (Provider::Imap, 143, true));
    }

    #[test]
    fn finds_an_organizations_single_sign_on() {
        let config = r#"<clientConfig><emailProvider id="example.edu">
    <incomingServer type="imap">
      <hostname>imap.example.edu</hostname><port>993</port><socketType>SSL</socketType>
      <authentication>OAuth2</authentication>
    </incomingServer>
    <outgoingServer type="smtp">
      <hostname>smtp.example.edu</hostname><port>587</port><socketType>STARTTLS</socketType>
      <authentication>OAuth2</authentication>
    </outgoingServer>
  </emailProvider>
  <oAuth2>
    <issuer>login.example.edu</issuer>
    <scope>openid email offline_access mail</scope>
    <authURL>https://login.example.edu/realms/staff/protocol/openid-connect/auth</authURL>
    <tokenURL>https://login.example.edu/realms/staff/protocol/openid-connect/token</tokenURL>
  </oAuth2></clientConfig>"#;
        let found = parse_config(config, "ana@example.edu").unwrap();
        assert_eq!(found.provider, Provider::Imap);
        let sso = found.sso.unwrap();
        assert_eq!(sso.issuer, "https://login.example.edu/realms/staff");
        assert_eq!(sso.scope, "openid email offline_access mail");
        // A server that also takes passwords isn't set to single sign-on.
        let both = config.replace(
            "<authentication>OAuth2</authentication>\n    </incomingServer>",
            "<authentication>OAuth2</authentication><authentication>password-cleartext</authentication></incomingServer>",
        );
        assert_ne!(both, config);
        assert!(parse_config(&both, "ana@example.edu").unwrap().sso.is_none());
        // An issuer over plain http is ignored.
        let plain = config.replace("<issuer>login.example.edu</issuer>", "<issuer>http://login.example.edu</issuer>");
        assert!(parse_config(&plain, "ana@example.edu").unwrap().sso.is_none());
        // Gmail's own sign-in isn't an organization's.
        let gmail = config.replace("imap.example.edu", "imap.gmail.com");
        assert!(parse_config(&gmail, "ana@example.edu").unwrap().sso.is_none());
    }

    /// A real XML parser: comments, CDATA and entities, and placeholders in
    /// host names and the `<username>` template.
    #[test]
    fn autoconfig_is_read_as_xml_with_placeholders() {
        let config = r#"<?xml version="1.0" encoding="UTF-8"?>
<!-- Thunderbird's format, as providers publish it. -->
<clientConfig version="1.1">
  <emailProvider id="example.org">
    <domain>example.org</domain>
    <!-- <incomingServer type="imap"><hostname>commented.example.org</hostname><port>993</port><socketType>SSL</socketType></incomingServer> -->
    <incomingServer type="imap">
      <hostname><!-- the IMAP host -->imap.%EMAILDOMAIN%</hostname>
      <port>993</port>
      <socketType>SSL</socketType>
      <username>%EMAILLOCALPART%</username>
      <authentication>password-cleartext</authentication>
    </incomingServer>
    <outgoingServer type="smtp">
      <hostname><![CDATA[smtp.example.org]]></hostname>
      <port>&#52;65</port>
      <socketType>SSL</socketType>
      <username>%EMAILADDRESS%</username>
    </outgoingServer>
    <displayName>Example &amp; Co</displayName>
  </emailProvider>
</clientConfig>"#;
        let found = parse_config(config, "Ana.B@Example.org").unwrap();
        assert_eq!(found.incoming_host, "imap.example.org");
        assert_eq!((found.smtp_host.as_str(), found.smtp_port), ("smtp.example.org", 465));
        assert_eq!(found.username.as_deref(), Some("Ana.B"));
        // A user name that is the address itself is no different name.
        let address = config.replace("%EMAILLOCALPART%", "%EMAILADDRESS%");
        assert_eq!(parse_config(&address, "ana@example.org").unwrap().username, None);
        let fixed = config.replace("%EMAILLOCALPART%", "%EMAILLOCALPART%-mail@%EMAILDOMAIN%");
        assert_eq!(parse_config(&fixed, "ana@example.org").unwrap().username.as_deref(), Some("ana-mail@example.org"));
        // Not XML, or not an autoconfig document.
        assert_eq!(parse_config("<clientConfig><emailProvider>", "a@example.org"), None);
        assert_eq!(parse_config("<html><body>config</body></html>", "a@example.org"), None);
        // Entities expanding without end are refused, not expanded.
        let bomb = format!(
            r#"<?xml version="1.0"?><!DOCTYPE c [<!ENTITY a "aaaaaaaaaa">{}]><clientConfig>&j;</clientConfig>"#,
            (b'b'..=b'j')
                .map(|c| {
                    let prev = (c - 1) as char;
                    format!(r#"<!ENTITY {} "{}">"#, c as char, format!("&{prev};").repeat(10))
                })
                .collect::<String>()
        );
        assert_eq!(parse_config(&bomb, "a@example.org"), None);
    }

    /// Exchange's Autodiscover (POX) answer for an IMAP/POP3/SMTP mailbox.
    #[test]
    fn exchange_autodiscover_answers_are_read() {
        let answer = r#"<?xml version="1.0" encoding="utf-8"?>
<Autodiscover xmlns="http://schemas.microsoft.com/exchange/autodiscover/responseschema/2006">
  <Response xmlns="http://schemas.microsoft.com/exchange/autodiscover/outlook/responseschema/2006a">
    <User><DisplayName>Ana</DisplayName></User>
    <Account>
      <AccountType>email</AccountType>
      <Action>settings</Action>
      <Protocol><Type>EXCH</Type><Server>exch.example.com</Server></Protocol>
      <Protocol><Type>POP3</Type><Server>pop.example.com</Server><Port>995</Port><SSL>on</SSL></Protocol>
      <Protocol><Type>IMAP</Type><Server>mail.example.com</Server><Port>143</Port><SSL>off</SSL></Protocol>
      <Protocol><Type>IMAP</Type><Server>mail.example.com</Server><Port>993</Port><SSL>on</SSL><LoginName>EXAMPLE\ana</LoginName></Protocol>
      <Protocol><Type>SMTP</Type><Server>smtp.example.com</Server><Port>587</Port><Encryption>TLS</Encryption></Protocol>
    </Account>
  </Response>
</Autodiscover>"#;
        let found = parse_autodiscover(answer, "ana@example.com").unwrap();
        assert_eq!(found.provider, Provider::Imap);
        assert_eq!((found.incoming_host.as_str(), found.incoming_port, found.incoming_starttls), ("mail.example.com", 993, false));
        assert_eq!((found.smtp_host.as_str(), found.smtp_port, found.smtp_tls), ("smtp.example.com", 587, Some(false)));
        assert_eq!(found.username.as_deref(), Some("EXAMPLE\\ana"));
        // Plain only: nothing usable.
        let plain = answer.replace("<Port>993</Port><SSL>on</SSL>", "<Port>143</Port><SSL>off</SSL>").replace("<Port>995</Port><SSL>on</SSL>", "<Port>110</Port><SSL>off</SSL>");
        assert_eq!(parse_autodiscover(&plain, "ana@example.com"), None);
        // A redirect isn't settings.
        let redirect = r#"<Autodiscover><Response><Account><AccountType>email</AccountType><Action>redirectAddr</Action><RedirectAddr>x@elsewhere.example</RedirectAddr></Account></Response></Autodiscover>"#;
        assert_eq!(parse_autodiscover(redirect, "ana@example.com"), None);
        // The request names the address, escaped.
        assert!(autodiscover_request("a&b@example.com").contains("<EMailAddress>a&amp;b@example.com</EMailAddress>"));
    }

    /// RFC 5890: international domains in their ASCII form.
    #[test]
    fn international_domains_are_accepted_as_a_labels() {
        assert_eq!(domain("jörg@Bücher.example"), Some("xn--bcher-kva.example".into()));
        assert_eq!(domain("a@xn--bcher-kva.example."), Some("xn--bcher-kva.example".into()));
        assert_eq!(domain("a@例え.テスト"), Some("xn--r8jz45g.xn--zckzah".into()));
        assert_eq!(domain("a@exa mple.com"), None);
        assert_eq!(domain("a@-bad-.com"), None);
        assert_eq!(substitute("imap.%EMAILDOMAIN%", "j@Bücher.example"), "imap.xn--bcher-kva.example");
    }

    #[test]
    fn recognizes_hosted_providers_and_mx() {
        assert_eq!(domain(" Me@Example.COM "), Some("example.com".into()));
        assert_eq!(domain("nobody"), None);
        assert_eq!(known("gmail.com").unwrap().provider, Provider::Gmail);
        assert_eq!(known("hotmail.co.uk").unwrap().provider, Provider::Outlook);
        assert!(known("example.com").is_none());
        let mx = parse_mx("10 alt1.aspmx.l.google.com.\n1 aspmx.l.google.com.\n").unwrap();
        assert_eq!(mx, "aspmx.l.google.com");
        assert_eq!(known_mx(&mx).unwrap().provider, Provider::Gmail);
        assert_eq!(
            known_mx("contoso-com.mail.protection.outlook.com")
                .unwrap()
                .provider,
            Provider::Outlook
        );
        assert_eq!(
            base_domains("mx1.mail.example.co.uk"),
            ["co.uk", "example.co.uk"]
        );
    }

    #[test]
    fn finds_fastmail_and_jmap_servers() {
        let fastmail = Settings::jmap("api.fastmail.com", 443);
        assert_eq!(known("fastmail.com"), Some(fastmail.clone()));
        assert_eq!(known("fastmail.fm"), Some(fastmail.clone()));
        assert_eq!(
            known_mx("in1-smtp.messagingengine.com"),
            Some(fastmail.clone())
        );
        assert!(known("notfastmail.com").is_none());
        // A host under someone else's domain isn't the provider.
        assert!(known("fastmail.example.com").is_none());
        assert!(known("outlook.example.com").is_none());
        assert!(known("hotmail.example.co").is_none());
        assert_eq!(known("outlook.com").unwrap().provider, Provider::Outlook);
        assert_eq!(known("live.co.uk").unwrap().provider, Provider::Outlook);
        // An SRV target counts as the domain's own only within it.
        assert!(in_domain("jmap.example.com.", "example.com"));
        assert!(in_domain("example.com", "example.com"));
        assert!(!in_domain("example.com.evil.net", "example.com"));
        assert!(!in_domain("notexample.com", "example.com"));
        // A session that wants credentials, or a redirect to one.
        assert_eq!(
            jmap_answer("mail.example.com", 401, Some("Basic realm=\"jmap\""), None),
            Some(Settings::jmap("mail.example.com", 443))
        );
        assert_eq!(jmap_answer("example.com", 401, None, None), None);
        assert_eq!(
            jmap_answer(
                "fastmail.com",
                307,
                None,
                Some("https://api.fastmail.com/jmap/session")
            ),
            Some(fastmail)
        );
        // A web site's ordinary redirect isn't a JMAP server.
        assert_eq!(
            jmap_answer("example.com", 301, None, Some("https://www.example.com/")),
            None
        );
        assert_eq!(jmap_answer("example.com", 404, None, None), None);
    }
}

#[cfg(test)]
mod live {
    /// Contacts public autoconfig servers: `cargo test -- --ignored live`.
    #[test]
    #[ignore]
    fn discovers_real_providers() {
        for email in [
            "a@fastmail.com",
            "a@icloud.com",
            "a@yahoo.com",
            "a@gmx.de",
            "a@rust-lang.org",
            "a@zed.dev",
        ] {
            let start = web_time::Instant::now();
            println!(
                "{email}: {:?} in {:?}",
                super::discover(email),
                start.elapsed()
            );
        }
    }
}
