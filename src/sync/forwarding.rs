//! Alias forwarding services: SimpleLogin, addy.io, Firefox Relay and
//! DuckDuckGo Email Protection. (Proton's own aliases use the Proton
//! account's session instead, `sync/proton/aliases.rs`, and Fastmail's
//! Masked Email is JMAP, `sync/masked_email.rs`.)
//!
//! Each one forwards mail sent to an alias on to a real mailbox, and has a
//! JSON API, authenticated with a key made in its web app, for listing,
//! creating, turning off and deleting aliases. Every service is open source
//! and can be self-hosted, so the server is configurable.
//!
//! These helpers only talk to the service; Manage keeps the result.
use crate::manage::forwarding::{
    Activity, ActivityKind, Alias, AliasDomain, AliasFormat, AliasOptions, AliasStats, DomainKind,
    ForwardingService, NewAlias, ReverseAlias, ServiceMailbox, random_prefix,
};
use anyhow::{Context, Result, bail, ensure};
use serde_json::{Value, json};
use std::time::Duration;

/// Who the key belongs to, as the service names them.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Profile {
    pub name: String,
    /// The real address aliases forward to, when the service says.
    pub mailbox: String,
}

/// A connection to one service account.
pub struct Client {
    service: ForwardingService,
    server: String,
    key: String,
    http: reqwest::blocking::Client,
}

/// The server's address without a trailing slash; the default when blank.
/// Only HTTPS is accepted, except for a server on this computer.
pub fn server_url(service: ForwardingService, server: &str) -> Result<String> {
    let server = server.trim().trim_end_matches('/');
    let server = if server.is_empty() {
        service.default_server()
    } else {
        server
    };
    let url = url::Url::parse(server).with_context(|| t!("sync-forwarding-enter-the-servers-address-like-https"))?;
    let local = matches!(
        url.host_str(),
        Some("localhost" | "127.0.0.1" | "[::1]" | "::1")
    );
    ensure!(
        url.scheme() == "https" || (url.scheme() == "http" && local),
        t!("sync-forwarding-the-server-must-use-https")
    );
    Ok(server.to_owned())
}

impl Client {
    pub fn new(service: ForwardingService, server: &str, key: &str) -> Result<Self> {
        // Proton's aliases go through the Proton account's session
        // (`sync/proton/aliases.rs`), never this client.
        ensure!(
            !service.uses_proton_account(),
            t!("manage-forwarding-proton-aliases-use-the-accounts-sign-in")
        );
        ensure!(!service.uses_jmap(), t!("masked-email-fastmail-cant-do-this"));
        let key = key.trim();
        ensure!(!key.is_empty(), t!("sync-forwarding-enter-an-api-key"));
        ensure!(
            !key.contains(['\r', '\n']),
            t!("sync-forwarding-the-api-key-has-a-line")
        );
        Ok(Self {
            service,
            server: server_url(service, server)?,
            key: key.to_owned(),
            http: reqwest::blocking::Client::builder()
                .min_tls_version(reqwest::tls::Version::TLS_1_2)
                .timeout(Duration::from_secs(20))
                .redirect(reqwest::redirect::Policy::none())
                .user_agent(concat!("Picacho/", env!("CARGO_PKG_VERSION")))
                .build()?,
        })
    }

    fn request(&self, method: reqwest::Method, path: &str) -> reqwest::blocking::RequestBuilder {
        let r = self
            .http
            .request(method, format!("{}{path}", self.server))
            .header("Accept", "application/json");
        match self.service {
            ForwardingService::SimpleLogin => r.header("Authentication", &self.key),
            ForwardingService::Addy => r
                .bearer_auth(&self.key)
                .header("X-Requested-With", "XMLHttpRequest"),
            ForwardingService::Proton | ForwardingService::Fastmail => unreachable!("Proton's and Fastmail's aliases go through their sessions"),
            ForwardingService::FirefoxRelay => {
                r.header("Authorization", format!("Token {}", self.key))
            }
            ForwardingService::DuckDuckGo => r.bearer_auth(&self.key),
        }
    }

    fn send(&self, request: reqwest::blocking::RequestBuilder) -> Result<Value> {
        let response = request
            .send()
            .with_context(|| t!("sync-forwarding-could-not-reach", label = self.service.label()))?;
        let status = response.status();
        // Alias lists are kilobytes; a service answering without end isn't
        // held in memory whole.
        let text = crate::sync::public_net::bounded_text(response, 32 * 1024 * 1024).unwrap_or_default();
        if status == reqwest::StatusCode::UNAUTHORIZED || status == reqwest::StatusCode::FORBIDDEN {
            bail!(
                t!("sync-forwarding-did-not-accept-the-api-key", label = self.service.label())
            );
        }
        if !status.is_success() {
            bail!(
                t!("sync-forwarding-answered", label = self.service.label(), status = status, detail = error_message(&text)
                    .map(|m| format!(": {m}"))
                    .unwrap_or_default())
            );
        }
        if text.trim().is_empty() {
            return Ok(Value::Null);
        }
        serde_json::from_str(&text)
            .with_context(|| t!("sync-forwarding-sent-a-reply-picacho-cant-read", label = self.service.label()))
    }

    /// Checks the key and says whose it is.
    pub fn profile(&self) -> Result<Profile> {
        use reqwest::Method;
        Ok(match self.service {
            ForwardingService::SimpleLogin => {
                let v = self.send(self.request(Method::GET, "/api/user_info"))?;
                Profile {
                    name: str_of(&v["name"]),
                    mailbox: str_of(&v["email"]),
                }
            }
            ForwardingService::Addy => {
                let v = self.send(self.request(Method::GET, "/api/v1/account-details"))?;
                Profile {
                    name: str_of(&v["data"]["username"]),
                    mailbox: String::new(),
                }
            }
            ForwardingService::Proton | ForwardingService::Fastmail => unreachable!("Proton's and Fastmail's aliases go through their sessions"),
            ForwardingService::FirefoxRelay => {
                let v = self.send(self.request(Method::GET, "/api/v1/profiles/"))?;
                ensure!(v.is_array(), t!("sync-forwarding-firefox-relay-sent-an-unexpected-reply"));
                Profile::default()
            }
            // DuckDuckGo has nothing to ask but to make an address; the
            // token is checked when the first one is made.
            ForwardingService::DuckDuckGo => Profile::default(),
        })
    }

    /// Every alias on the account.
    pub fn aliases(&self) -> Result<Vec<Alias>> {
        use reqwest::Method;
        let mut out = Vec::new();
        match self.service {
            ForwardingService::SimpleLogin => {
                for page in 0..500 {
                    let v = self.send(
                        self.request(Method::GET, &format!("/api/v2/aliases?page_id={page}")),
                    )?;
                    let batch = parse_simplelogin(&v);
                    if batch.is_empty() {
                        break;
                    }
                    out.extend(batch);
                }
            }
            ForwardingService::Addy => {
                for page in 1..500 {
                    let v = self.send(self.request(
                        Method::GET,
                        &format!("/api/v1/aliases?page[size]=100&page[number]={page}"),
                    ))?;
                    out.extend(parse_addy(&v["data"]));
                    let last = v["meta"]["last_page"].as_u64().unwrap_or(1);
                    if page as u64 >= last {
                        break;
                    }
                }
            }
            ForwardingService::Proton | ForwardingService::Fastmail => unreachable!("Proton's and Fastmail's aliases go through their sessions"),
            ForwardingService::FirefoxRelay => {
                let v = self.send(self.request(Method::GET, "/api/v1/relayaddresses/"))?;
                out.extend(parse_relay(&v));
            }
            // DuckDuckGo lists none: the ones made here are kept here.
            ForwardingService::DuckDuckGo => {}
        }
        Ok(out)
    }

    /// The domains new aliases can use, and whether a prefix can be chosen.
    pub fn options(&self) -> Result<AliasOptions> {
        use reqwest::Method;
        Ok(match self.service {
            ForwardingService::SimpleLogin => {
                parse_simplelogin_options(&self.send(self.request(Method::GET, "/api/v5/alias/options"))?)
            }
            ForwardingService::Addy => {
                let v = self.send(self.request(Method::GET, "/api/v1/domain-options"))?;
                // Which are the person's own; neither is needed to make an alias.
                let custom = self
                    .send(self.request(Method::GET, "/api/v1/domains"))
                    .unwrap_or_default();
                let username = self
                    .send(self.request(Method::GET, "/api/v1/account-details"))
                    .map(|d| str_of(&d["data"]["username"]))
                    .unwrap_or_default();
                parse_addy_options(&v, &custom, &username)
            }
            ForwardingService::Proton | ForwardingService::Fastmail => unreachable!("Proton's and Fastmail's aliases go through their sessions"),
            ForwardingService::FirefoxRelay | ForwardingService::DuckDuckGo => AliasOptions {
                can_create: true,
                ..AliasOptions::default()
            },
        })
    }

    /// A new alias: at a chosen domain and with a chosen prefix where the
    /// service allows, otherwise random.
    pub fn create(&self, new: &NewAlias) -> Result<Alias> {
        use reqwest::Method;
        let note = new.note.as_str();
        let alias = match self.service {
            ForwardingService::SimpleLogin if new.domain.is_none() && new.prefix.is_empty() => {
                let mode = match new.format {
                    Some(AliasFormat::RandomWords) => "?mode=word",
                    Some(_) => "?mode=uuid",
                    None => "",
                };
                let v = self.send(
                    self.request(Method::POST, &format!("/api/alias/random/new{mode}"))
                        .json(&json!({ "note": note })),
                )?;
                parse_simplelogin_alias(&v)
            }
            ForwardingService::SimpleLogin => {
                // Suffixes are signed for a short while, so sign one now.
                let options = self.send(self.request(Method::GET, "/api/v5/alias/options"))?;
                ensure!(
                    options["can_create"].as_bool() != Some(false),
                    t!("sync-forwarding-simplelogin-wont-make-more-aliases-on")
                );
                let signed = simplelogin_signed_suffix(&options, new.domain.as_deref())
                    .with_context(|| t!("sync-forwarding-simplelogin-no-longer-offers-that-domain"))?;
                let prefix = if new.prefix.is_empty() {
                    random_prefix(new.format.unwrap_or(AliasFormat::RandomWords))
                } else {
                    new.prefix.clone()
                };
                let mailboxes = self.send(self.request(Method::GET, "/api/v2/mailboxes"))?;
                let mailbox = simplelogin_mailbox(&mailboxes, new.mailbox.as_deref())
                    .with_context(|| t!("sync-forwarding-simplelogin-has-no-mailbox-to-forward"))?;
                let v = self.send(
                    self.request(Method::POST, "/api/v3/alias/custom/new")
                        .json(&json!({
                            "alias_prefix": prefix,
                            "signed_suffix": signed,
                            "mailbox_ids": [mailbox],
                            "note": note,
                        })),
                )?;
                parse_simplelogin_alias(&v)
            }
            ForwardingService::Addy => {
                // Unless chosen, the account's own default domain and format.
                let details = self.send(self.request(Method::GET, "/api/v1/account-details"))?;
                let data = &details["data"];
                let domain = new
                    .domain
                    .as_deref()
                    .map(|d| d.trim_start_matches('@').to_owned())
                    .or_else(|| Some(str_of(&data["default_alias_domain"])))
                    .filter(|d| !d.is_empty())
                    .unwrap_or_else(|| "anonaddy.me".into());
                let mut body = json!({ "domain": domain, "description": note });
                if !new.prefix.is_empty() {
                    body["format"] = json!("custom");
                    body["local_part"] = json!(new.prefix);
                } else if let Some(format) = new.format {
                    body["format"] = json!(format.addy_key());
                } else {
                    let format = str_of(&data["default_alias_format"]);
                    if !format.is_empty() {
                        body["format"] = json!(format);
                    }
                }
                let v = self.send(self.request(Method::POST, "/api/v1/aliases").json(&body))?;
                parse_addy_alias(&v["data"])
            }
            ForwardingService::Proton | ForwardingService::Fastmail => unreachable!("Proton's and Fastmail's aliases go through their sessions"),
            ForwardingService::FirefoxRelay => {
                let v = self.send(
                    self.request(Method::POST, "/api/v1/relayaddresses/")
                        .json(&json!({ "enabled": true, "description": note })),
                )?;
                parse_relay_alias(&v)
            }
            ForwardingService::DuckDuckGo => {
                let v = self.send(self.request(Method::POST, "/api/email/addresses"))?;
                parse_duck_alias(&v, note)
            }
        };
        alias.with_context(|| t!("sync-forwarding-the-new-alias-was-made-but"))
    }

    /// Whether the alias still exists at the service; it can be deleted
    /// from the service's own app or another client.
    pub fn alias_exists(&self, alias: &Alias) -> Result<bool> {
        use reqwest::{Method, StatusCode};
        let id = &alias.id;
        let path = match self.service {
            ForwardingService::SimpleLogin => format!("/api/aliases/{id}"),
            ForwardingService::Addy => format!("/api/v1/aliases/{id}"),
            ForwardingService::Proton | ForwardingService::Fastmail => unreachable!("Proton's and Fastmail's aliases go through their sessions"),
            ForwardingService::FirefoxRelay => format!("/api/v1/relayaddresses/{id}/"),
            // It can't be asked; a deactivated address bounces sending.
            ForwardingService::DuckDuckGo => return Ok(true),
        };
        let response = self
            .request(Method::GET, &path)
            .send()
            .with_context(|| t!("sync-forwarding-could-not-reach", label = self.service.label()))?;
        let status = response.status();
        // SimpleLogin answers Forbidden for an alias that isn't the key's,
        // which a deleted one no longer is.
        if status == StatusCode::NOT_FOUND
            || (self.service == ForwardingService::SimpleLogin && status == StatusCode::FORBIDDEN)
        {
            return Ok(false);
        }
        ensure!(
            status.is_success(),
            t!("sync-forwarding-answered-2", label = self.service.label(), status = status)
        );
        let v: Value = serde_json::from_str(
            &crate::sync::public_net::bounded_text(response, 32 * 1024 * 1024).unwrap_or_default(),
        )
        .unwrap_or_default();
        Ok(alias_listed(self.service, &v))
    }

    /// Changes an alias's description.
    pub fn set_note(&self, alias: &Alias, note: &str) -> Result<()> {
        use reqwest::Method;
        let id = &alias.id;
        let (path, body) = match self.service {
            ForwardingService::SimpleLogin => (format!("/api/aliases/{id}"), json!({ "note": note })),
            ForwardingService::Addy => (
                format!("/api/v1/aliases/{id}"),
                json!({ "description": note }),
            ),
            ForwardingService::Proton | ForwardingService::Fastmail => unreachable!("Proton's and Fastmail's aliases go through their sessions"),
            ForwardingService::FirefoxRelay => (
                format!("/api/v1/relayaddresses/{id}/"),
                json!({ "description": note }),
            ),
            ForwardingService::DuckDuckGo => return Ok(()),
        };
        self.send(self.request(Method::PATCH, &path).json(&body))?;
        Ok(())
    }

    /// Turns forwarding for an alias on or off.
    pub fn set_enabled(&self, alias: &Alias, enabled: bool) -> Result<()> {
        use reqwest::Method;
        let id = &alias.id;
        match self.service {
            ForwardingService::SimpleLogin => {
                // SimpleLogin only toggles, so ask only when it differs.
                if alias.enabled != enabled {
                    let v = self
                        .send(self.request(Method::POST, &format!("/api/aliases/{id}/toggle")))?;
                    ensure!(
                        v["enabled"].as_bool() == Some(enabled),
                        t!("sync-forwarding-simplelogin-did-not-change-the-alias")
                    );
                }
            }
            ForwardingService::Addy => {
                if enabled {
                    self.send(
                        self.request(Method::POST, "/api/v1/active-aliases")
                            .json(&json!({ "id": id })),
                    )?;
                } else {
                    self.send(
                        self.request(Method::DELETE, &format!("/api/v1/active-aliases/{id}")),
                    )?;
                }
            }
            ForwardingService::Proton | ForwardingService::Fastmail => unreachable!("Proton's and Fastmail's aliases go through their sessions"),
            ForwardingService::FirefoxRelay => {
                self.send(
                    self.request(Method::PATCH, &format!("/api/v1/relayaddresses/{id}/"))
                        .json(&json!({ "enabled": enabled })),
                )?;
            }
            ForwardingService::DuckDuckGo => bail!(t!("masked-email-turn-duck-addresses-off-on-duckduckgo")),
        }
        Ok(())
    }

    /// SimpleLogin: an alias's contacts, each with its reverse alias.
    ///
    /// SimpleLogin lists 20 a page, so hundreds take dozens of requests; a
    /// few pages are asked for at once, until one comes back empty.
    pub fn contacts(&self, alias: &Alias) -> Result<Vec<ReverseAlias>> {
        /// Pages asked for together: quicker, and gentle on the server.
        const AT_ONCE: usize = 4;
        /// 2,000 contacts.
        const MAX_PAGES: usize = 100;
        ensure!(
            self.service == ForwardingService::SimpleLogin,
            t!("sync-forwarding-only-simplelogin-has-reverse-aliases")
        );
        let mut out: Vec<ReverseAlias> = Vec::new();
        let mut seen = std::collections::HashSet::new();
        let mut first = 0;
        while first < MAX_PAGES {
            let pages: Vec<Result<Vec<ReverseAlias>>> = crate::sys::thread::scope(|scope| {
                let running: Vec<_> = (first..(first + AT_ONCE).min(MAX_PAGES))
                    .map(|page| scope.spawn(move || self.contacts_page(alias, page)))
                    .collect();
                running
                    .into_iter()
                    .map(|page| {
                        page.join()
                            .unwrap_or_else(|_| bail!(t!("sync-forwarding-listing-the-reverse-aliases-failed")))
                    })
                    .collect()
            });
            for page in pages {
                let page = page?;
                if page.is_empty() {
                    return Ok(out);
                }
                // A contact made meanwhile can shift one onto the next page.
                out.extend(page.into_iter().filter(|r| seen.insert(r.address.clone())));
            }
            first += AT_ONCE;
        }
        Ok(out)
    }
    fn contacts_page(&self, alias: &Alias, page: usize) -> Result<Vec<ReverseAlias>> {
        let v = self.send(self.request(
            reqwest::Method::GET,
            &format!("/api/aliases/{}/contacts?page_id={page}", alias.id),
        ))?;
        Ok(parse_contacts(&v))
    }

    /// SimpleLogin: an alias's activity, newest first: mail forwarded,
    /// replied, blocked or bounced. Also says whether there was more than
    /// is read, which stops at a few thousand entries.
    pub fn activity(&self, alias: &Alias) -> Result<(Vec<Activity>, bool)> {
        /// Pages asked for together.
        const AT_ONCE: usize = 4;
        /// 5,000 entries at 20 a page.
        const MAX_PAGES: usize = 250;
        ensure!(
            self.service == ForwardingService::SimpleLogin,
            t!("sync-forwarding-only-simplelogin-lists-an-aliass-activity")
        );
        let mut out = Vec::new();
        let mut first = 0;
        while first < MAX_PAGES {
            let pages: Vec<Result<Vec<Activity>>> = crate::sys::thread::scope(|scope| {
                let running: Vec<_> = (first..(first + AT_ONCE).min(MAX_PAGES))
                    .map(|page| scope.spawn(move || self.activity_page(alias, page)))
                    .collect();
                running
                    .into_iter()
                    .map(|page| {
                        page.join()
                            .unwrap_or_else(|_| bail!(t!("sync-forwarding-reading-the-aliass-activity-failed")))
                    })
                    .collect()
            });
            for page in pages {
                let page = page?;
                if page.is_empty() {
                    return Ok((out, false));
                }
                out.extend(page);
            }
            first += AT_ONCE;
        }
        Ok((out, true))
    }
    fn activity_page(&self, alias: &Alias, page: usize) -> Result<Vec<Activity>> {
        let v = self.send(self.request(
            reqwest::Method::GET,
            &format!("/api/aliases/{}/activities?page_id={page}", alias.id),
        ))?;
        Ok(parse_activities(&v))
    }

    /// SimpleLogin: blocks or unblocks mail from a contact to its alias.
    /// Returns whether it is blocked now.
    pub fn toggle_contact(&self, contact: &ReverseAlias) -> Result<bool> {
        ensure!(
            self.service == ForwardingService::SimpleLogin && !contact.id.is_empty(),
            t!("sync-forwarding-only-simplelogin-contacts-can-be-blocked")
        );
        let v = self.send(self.request(
            reqwest::Method::POST,
            &format!("/api/contacts/{}/toggle", contact.id),
        ))?;
        v["block_forward"]
            .as_bool()
            .with_context(|| t!("sync-forwarding-simplelogin-did-not-say-whether-the"))
    }
    /// SimpleLogin: deletes a contact and its reverse alias.
    pub fn delete_contact(&self, contact: &ReverseAlias) -> Result<()> {
        ensure!(
            self.service == ForwardingService::SimpleLogin && !contact.id.is_empty(),
            t!("sync-forwarding-only-simplelogin-contacts-can-be-deleted")
        );
        self.send(self.request(
            reqwest::Method::DELETE,
            &format!("/api/contacts/{}", contact.id),
        ))?;
        Ok(())
    }
    /// SimpleLogin: the contact for writing to `address` as the alias, made
    /// unless it exists.
    pub fn add_contact(&self, alias: &Alias, address: &str) -> Result<ReverseAlias> {
        ensure!(
            self.service == ForwardingService::SimpleLogin,
            t!("sync-forwarding-only-simplelogin-has-reverse-aliases")
        );
        let v = self.send(
            self.request(
                reqwest::Method::POST,
                &format!("/api/aliases/{}/contacts", alias.id),
            )
            .json(&json!({ "contact": address.trim() })),
        )?;
        parse_contact(&v).with_context(|| t!("sync-forwarding-simplelogin-did-not-give-an-address"))
    }

    /// The service's mailboxes (SimpleLogin) or recipients (addy.io) that
    /// aliases can forward to.
    pub fn mailboxes(&self) -> Result<Vec<ServiceMailbox>> {
        use reqwest::Method;
        let v = match self.service {
            ForwardingService::SimpleLogin => {
                self.send(self.request(Method::GET, "/api/v2/mailboxes"))?
            }
            ForwardingService::Addy => self.send(self.request(
                Method::GET,
                "/api/v1/recipients?filter[verified]=true&filter[alias_count]=false",
            ))?,
            ForwardingService::Proton | ForwardingService::Fastmail => unreachable!("Proton's and Fastmail's aliases go through their sessions"),
            ForwardingService::FirefoxRelay | ForwardingService::DuckDuckGo => return Ok(Vec::new()),
        };
        Ok(parse_mailboxes(self.service, &v))
    }
    /// Sets the name recipients see on mail from the alias; empty clears it.
    pub fn set_name(&self, alias: &Alias, name: &str) -> Result<()> {
        use reqwest::Method;
        let name = name.trim();
        let value = if name.is_empty() { Value::Null } else { json!(name) };
        let (path, body) = match self.service {
            ForwardingService::SimpleLogin => {
                (format!("/api/aliases/{}", alias.id), json!({ "name": value }))
            }
            ForwardingService::Addy => (
                format!("/api/v1/aliases/{}", alias.id),
                json!({ "from_name": value }),
            ),
            ForwardingService::Proton | ForwardingService::Fastmail => unreachable!("Proton's and Fastmail's aliases go through their sessions"),
            ForwardingService::FirefoxRelay | ForwardingService::DuckDuckGo => {
                bail!(t!("sync-forwarding-firefox-relay-aliases-have-no-display"))
            }
        };
        self.send(self.request(Method::PATCH, &path).json(&body))?;
        Ok(())
    }
    /// Pins the alias to the top of the list, or unpins it.
    pub fn set_pinned(&self, alias: &Alias, pinned: bool) -> Result<()> {
        use reqwest::Method;
        let id = &alias.id;
        match self.service {
            ForwardingService::SimpleLogin => self.send(
                self.request(Method::PATCH, &format!("/api/aliases/{id}"))
                    .json(&json!({ "pinned": pinned })),
            )?,
            ForwardingService::Addy if pinned => self.send(
                self.request(Method::POST, "/api/v1/pinned-aliases")
                    .json(&json!({ "id": id })),
            )?,
            ForwardingService::Addy => {
                self.send(self.request(Method::DELETE, &format!("/api/v1/pinned-aliases/{id}")))?
            }
            ForwardingService::Proton | ForwardingService::Fastmail => unreachable!("Proton's and Fastmail's aliases go through their sessions"),
            ForwardingService::FirefoxRelay | ForwardingService::DuckDuckGo => {
                bail!(t!("sync-forwarding-firefox-relay-aliases-cant-be-pinned"))
            }
        };
        Ok(())
    }
    /// Chooses the mailboxes (or recipients) the alias forwards to.
    pub fn set_mailboxes(&self, alias: &Alias, ids: &[String]) -> Result<()> {
        use reqwest::Method;
        ensure!(!ids.is_empty(), t!("sync-forwarding-an-alias-needs-somewhere-to-forward"));
        match self.service {
            ForwardingService::SimpleLogin => {
                // SimpleLogin's ids are numbers.
                let ids: Vec<Value> = ids
                    .iter()
                    .map(|id| id.parse::<i64>().map_or_else(|_| json!(id), |n| json!(n)))
                    .collect();
                self.send(
                    self.request(Method::PATCH, &format!("/api/aliases/{}", alias.id))
                        .json(&json!({ "mailbox_ids": ids })),
                )?;
            }
            ForwardingService::Addy => {
                self.send(
                    self.request(Method::POST, "/api/v1/alias-recipients")
                        .json(&json!({ "alias_id": alias.id, "recipient_ids": ids })),
                )?;
            }
            ForwardingService::Proton | ForwardingService::Fastmail => unreachable!("Proton's and Fastmail's aliases go through their sessions"),
            ForwardingService::FirefoxRelay | ForwardingService::DuckDuckGo => {
                bail!(t!("sync-forwarding-firefox-relay-forwards-to-your-accounts"))
            }
        }
        Ok(())
    }
    /// SimpleLogin: encrypts the alias's forwarded mail with its mailboxes'
    /// PGP keys, or stops doing so.
    pub fn set_pgp(&self, alias: &Alias, enabled: bool) -> Result<()> {
        ensure!(
            self.service == ForwardingService::SimpleLogin,
            t!("sync-forwarding-only-simplelogin-encrypts-forwarded-mail-per")
        );
        self.send(
            self.request(reqwest::Method::PATCH, &format!("/api/aliases/{}", alias.id))
                .json(&json!({ "disable_pgp": !enabled })),
        )?;
        Ok(())
    }

    /// SimpleLogin: the reverse alias for writing to `contact` as `alias`,
    /// made if it does not exist yet.
    pub fn reverse_alias(&self, alias: &Alias, contact: &str) -> Result<String> {
        use reqwest::Method;
        ensure!(
            self.service == ForwardingService::SimpleLogin,
            t!("sync-forwarding-only-simplelogin-has-reverse-aliases")
        );
        let v = self.send(
            self.request(Method::POST, &format!("/api/aliases/{}/contacts", alias.id))
                .json(&json!({ "contact": contact })),
        )?;
        let address = str_of(&v["reverse_alias_address"]);
        ensure!(
            !address.is_empty(),
            t!("sync-forwarding-simplelogin-did-not-give-an-address-2", contact = contact)
        );
        Ok(address)
    }

    /// Deletes an alias. Mail sent to it afterwards is refused.
    pub fn delete(&self, alias: &Alias) -> Result<()> {
        use reqwest::Method;
        let id = &alias.id;
        let path = match self.service {
            ForwardingService::SimpleLogin => format!("/api/aliases/{id}"),
            ForwardingService::Addy => format!("/api/v1/aliases/{id}"),
            ForwardingService::Proton | ForwardingService::Fastmail => unreachable!("Proton's and Fastmail's aliases go through their sessions"),
            ForwardingService::FirefoxRelay => format!("/api/v1/relayaddresses/{id}/"),
            ForwardingService::DuckDuckGo => bail!(t!("masked-email-turn-duck-addresses-off-on-duckduckgo")),
        };
        self.send(self.request(Method::DELETE, &path))?;
        Ok(())
    }
}

fn str_of(v: &Value) -> String {
    match v {
        Value::String(s) => s.clone(),
        Value::Number(n) => n.to_string(),
        _ => String::new(),
    }
}
/// The message a JSON error reply carries, if any.
fn error_message(text: &str) -> Option<String> {
    let v: Value = serde_json::from_str(text).ok()?;
    ["error", "message", "detail"]
        .iter()
        .map(|k| str_of(&v[k]))
        .find(|m| !m.is_empty())
        .map(|m| m.chars().take(200).collect())
}
/// Whether `id` (an alias's or contact's, as the service gave it) is safe in
/// a request's path: numbers, UUIDs and the like. One with `/`, `..`, `?`
/// and so on would make the request another, sent with the account's key.
fn path_id(id: &str) -> bool {
    !id.is_empty()
        && id.len() <= 128
        && id.bytes().all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_'))
}
fn alias(id: &Value, email: &Value, enabled: Option<bool>, note: &Value) -> Option<Alias> {
    let email = str_of(email).trim().to_lowercase();
    let id = str_of(id);
    (!email.is_empty() && path_id(&id)).then(|| Alias {
        id,
        email,
        enabled: enabled.unwrap_or(true),
        note: str_of(note),
        ..Alias::default()
    })
}
/// A count from a reply; absent or null is none.
fn count(v: &Value) -> u64 {
    v.as_u64().unwrap_or(0)
}
/// The `id`s of a list of objects, such as an alias's mailboxes.
fn ids(v: &Value) -> Vec<String> {
    v.as_array()
        .into_iter()
        .flatten()
        .map(|m| str_of(&m["id"]))
        .filter(|id| !id.is_empty())
        .collect()
}
fn parse_simplelogin_alias(v: &Value) -> Option<Alias> {
    let mut a = alias(&v["id"], &v["email"], v["enabled"].as_bool(), &v["note"])?;
    a.name = str_of(&v["name"]);
    a.pinned = v["pinned"].as_bool().unwrap_or(false);
    a.stats = AliasStats {
        forwarded: count(&v["nb_forward"]),
        blocked: count(&v["nb_block"]),
        replied: count(&v["nb_reply"]),
        sent: None,
    };
    a.mailboxes = ids(&v["mailboxes"]);
    // PGP can only be turned on when one of its mailboxes has a key.
    a.pgp = (v["support_pgp"].as_bool() == Some(true))
        .then(|| v["disable_pgp"].as_bool() != Some(true));
    Some(a)
}
fn parse_simplelogin(v: &Value) -> Vec<Alias> {
    v["aliases"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(parse_simplelogin_alias)
        .collect()
}
fn parse_contacts(v: &Value) -> Vec<ReverseAlias> {
    v["contacts"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(parse_contact)
        .collect()
}
/// One contact. Older replies leave out `reverse_alias_address`; the
/// address is then the one in `reverse_alias`'s angle brackets.
fn parse_contact(c: &Value) -> Option<ReverseAlias> {
    let mut address = str_of(&c["reverse_alias_address"]).trim().to_lowercase();
    if address.is_empty() {
        let full = str_of(&c["reverse_alias"]);
        address = full
            .rsplit_once('<')
            .and_then(|(_, rest)| rest.split_once('>'))
            .map(|(inner, _)| inner.trim().to_lowercase())
            .unwrap_or_default();
    }
    let id = str_of(&c["id"]);
    (!address.is_empty() && address.contains('@') && path_id(&id)).then(|| ReverseAlias {
        id,
        contact: str_of(&c["contact"]).trim().to_owned(),
        address,
        blocked: c["block_forward"].as_bool().unwrap_or(false),
        last_sent: c["last_email_sent_timestamp"].as_i64(),
        stats: None,
    })
}
/// An alias's activity page. The contact is the sender of forwarded mail
/// and the recipient of a reply.
fn parse_activities(v: &Value) -> Vec<Activity> {
    v["activities"]
        .as_array()
        .into_iter()
        .flatten()
        .map(|a| {
            let kind = match str_of(&a["action"]).as_str() {
                "forward" => ActivityKind::Forward,
                "reply" => ActivityKind::Reply,
                _ => ActivityKind::Other,
            };
            let contact = match kind {
                ActivityKind::Reply => str_of(&a["to"]),
                _ => str_of(&a["from"]),
            };
            let mut reverse_alias = str_of(&a["reverse_alias_address"]).trim().to_lowercase();
            if reverse_alias.is_empty() {
                reverse_alias = str_of(&a["reverse_alias"])
                    .rsplit_once('<')
                    .and_then(|(_, rest)| rest.split_once('>'))
                    .map(|(inner, _)| inner.trim().to_lowercase())
                    .unwrap_or_default();
            }
            Activity {
                kind,
                reverse_alias,
                contact: contact.trim().to_lowercase(),
                timestamp: a["timestamp"].as_i64().unwrap_or(0),
            }
        })
        .collect()
}
/// Whether a service's reply about one alias shows it still in use.
/// addy.io keeps deleted aliases for a while, marked as deleted.
fn alias_listed(service: ForwardingService, v: &Value) -> bool {
    match service {
        ForwardingService::Addy => v["data"]["deleted_at"].is_null(),
        _ => true,
    }
}
fn parse_simplelogin_options(v: &Value) -> AliasOptions {
    let domains = v["suffixes"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|s| {
            let suffix = str_of(&s["suffix"]);
            (!suffix.is_empty() && !str_of(&s["signed_suffix"]).is_empty()).then(|| AliasDomain {
                suffix,
                kind: if s["is_custom"].as_bool() == Some(true) {
                    DomainKind::Custom
                } else if s["is_premium"].as_bool() == Some(true) {
                    DomainKind::Premium
                } else {
                    DomainKind::Shared
                },
                custom_prefix: true,
            })
        })
        .collect();
    AliasOptions {
        domains,
        prefix_suggestion: str_of(&v["prefix_suggestion"]),
        can_create: v["can_create"].as_bool().unwrap_or(true),
    }
}
/// The signed form of `suffix`. SimpleLogin's shared domains add a random
/// word that changes between requests, so the same domain will do.
fn simplelogin_signed_suffix(v: &Value, suffix: Option<&str>) -> Option<String> {
    let suffixes = v["suffixes"].as_array()?;
    let domain = |s: &str| s.rsplit_once('@').map(|(_, d)| d.to_lowercase());
    let found = match suffix {
        None => suffixes.first(),
        Some(want) => suffixes
            .iter()
            .find(|s| str_of(&s["suffix"]).eq_ignore_ascii_case(want))
            .or_else(|| {
                suffixes
                    .iter()
                    .find(|s| domain(&str_of(&s["suffix"])) == domain(want))
            }),
    }?;
    Some(str_of(&found["signed_suffix"])).filter(|s| !s.is_empty())
}
/// The SimpleLogin mailbox for `address`, else the default one.
fn simplelogin_mailbox(v: &Value, address: Option<&str>) -> Option<Value> {
    let mailboxes = v["mailboxes"].as_array()?;
    address
        .and_then(|a| {
            mailboxes
                .iter()
                .find(|m| str_of(&m["email"]).eq_ignore_ascii_case(a))
        })
        .or_else(|| mailboxes.iter().find(|m| m["default"].as_bool() == Some(true)))
        .or_else(|| mailboxes.first())
        .map(|m| m["id"].clone())
}
fn parse_addy_options(v: &Value, custom: &Value, username: &str) -> AliasOptions {
    let custom: std::collections::HashSet<String> = custom["data"]
        .as_array()
        .into_iter()
        .flatten()
        .map(|d| str_of(&d["domain"]).to_lowercase())
        .collect();
    let default = str_of(&v["defaultAliasDomain"]).to_lowercase();
    let username = username.to_lowercase();
    let mut domains: Vec<AliasDomain> = v["data"]
        .as_array()
        .into_iter()
        .flatten()
        .map(|d| str_of(d).to_lowercase())
        .filter(|d| !d.is_empty())
        .map(|d| {
            let kind = if custom.contains(&d) {
                DomainKind::Custom
            } else if !username.is_empty() && d.starts_with(&format!("{username}.")) {
                DomainKind::Username
            } else {
                DomainKind::Shared
            };
            AliasDomain {
                suffix: format!("@{d}"),
                kind,
                // Shared domains only take random aliases.
                custom_prefix: kind != DomainKind::Shared,
            }
        })
        .collect();
    if let Some(i) = domains.iter().position(|d| d.suffix[1..] == default) {
        let d = domains.remove(i);
        domains.insert(0, d);
    }
    AliasOptions {
        domains,
        prefix_suggestion: String::new(),
        can_create: true,
    }
}
fn parse_addy_alias(v: &Value) -> Option<Alias> {
    let mut a = alias(
        &v["id"],
        &v["email"],
        v["active"].as_bool(),
        &v["description"],
    )?;
    a.name = str_of(&v["from_name"]);
    a.pinned = v["pinned"].as_bool().unwrap_or(false);
    a.stats = AliasStats {
        forwarded: count(&v["emails_forwarded"]),
        blocked: count(&v["emails_blocked"]),
        replied: count(&v["emails_replied"]),
        sent: Some(count(&v["emails_sent"])),
    };
    a.mailboxes = ids(&v["recipients"]);
    Some(a)
}
fn parse_addy(v: &Value) -> Vec<Alias> {
    v.as_array()
        .into_iter()
        .flatten()
        // Deleted aliases are kept a while, marked; they no longer forward.
        .filter(|a| a["deleted_at"].is_null())
        .filter_map(parse_addy_alias)
        .collect()
}
fn parse_relay_alias(v: &Value) -> Option<Alias> {
    let mut a = alias(
        &v["id"],
        &v["full_address"],
        v["enabled"].as_bool(),
        &v["description"],
    )?;
    a.stats = AliasStats {
        forwarded: count(&v["num_forwarded"]),
        blocked: count(&v["num_blocked"]),
        replied: count(&v["num_replied"]),
        sent: None,
    };
    Some(a)
}
/// A service's mailboxes (SimpleLogin) or recipients (addy.io). Mailboxes
/// not yet verified can't receive aliases, so they are left out: SimpleLogin
/// marks them, and addy.io is asked for verified ones only.
fn parse_mailboxes(service: ForwardingService, v: &Value) -> Vec<ServiceMailbox> {
    let list = match service {
        ForwardingService::SimpleLogin => &v["mailboxes"],
        ForwardingService::Addy => &v["data"],
        ForwardingService::Proton | ForwardingService::Fastmail => unreachable!("Proton's and Fastmail's aliases go through their sessions"),
        ForwardingService::FirefoxRelay | ForwardingService::DuckDuckGo => return Vec::new(),
    };
    list.as_array()
        .into_iter()
        .flatten()
        .filter(|m| m["verified"].as_bool() != Some(false))
        .filter_map(|m| {
            let (id, email) = (str_of(&m["id"]), str_of(&m["email"]).trim().to_lowercase());
            (!id.is_empty() && !email.is_empty()).then_some(ServiceMailbox { id, email })
        })
        .collect()
}
/// A Duck Address just made: DuckDuckGo answers its local part alone
/// (`{"address": "abc123"}`), always at duck.com. The note is kept here.
fn parse_duck_alias(v: &Value, note: &str) -> Option<Alias> {
    let local = v["address"].as_str()?.trim().trim_end_matches("@duck.com").to_lowercase();
    if local.is_empty() || !local.chars().all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '-' | '_')) {
        return None;
    }
    let email = format!("{local}@duck.com");
    Some(Alias {
        id: email.clone(),
        email,
        enabled: true,
        note: note.trim().to_owned(),
        ..Alias::default()
    })
}
fn parse_relay(v: &Value) -> Vec<Alias> {
    v.as_array()
        .into_iter()
        .flatten()
        .filter_map(parse_relay_alias)
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reads_each_services_aliases() {
        let sl = json!({"aliases": [
            {"id": 12, "email": "Shop.Cat@simplelogin.com", "enabled": false, "note": "store"},
            {"id": 13, "email": "", "enabled": true}
        ]});
        let got = parse_simplelogin(&sl);
        assert_eq!(got.len(), 1);
        assert_eq!(got[0].id, "12");
        assert_eq!(got[0].email, "shop.cat@simplelogin.com");
        assert!(!got[0].enabled);
        assert_eq!(got[0].note, "store");

        let addy = json!([
            {"id": "50c9e585-e7f5", "email": "x1@anonaddy.me", "active": true, "description": null},
            {"id": "gone", "email": "x2@anonaddy.me", "active": false, "deleted_at": "2026-01-01 10:00:00"}
        ]);
        let got = parse_addy(&addy);
        assert_eq!(got.len(), 1, "deleted aliases are left out");
        assert!(!alias_listed(ForwardingService::Addy, &json!({"data": addy[1]})));
        assert!(alias_listed(ForwardingService::Addy, &json!({"data": addy[0]})));
        assert_eq!(got[0].id, "50c9e585-e7f5");
        assert!(got[0].enabled);
        assert_eq!(got[0].note, "");

        let relay = json!([{"id": 7, "full_address": "abc@mozmail.com", "enabled": true, "description": "news"}]);
        let got = parse_relay(&relay);
        assert_eq!(got[0].email, "abc@mozmail.com");
        assert_eq!(got[0].note, "news");
    }

    #[test]
    fn reads_names_pins_counts_and_mailboxes() {
        // As SimpleLogin's API documentation shows them.
        let sl = parse_simplelogin_alias(&json!({
            "id": 3, "email": "prefix1.cat@sl.lan", "name": "A Name", "enabled": true,
            "mailboxes": [{"email": "m1@cd.ef", "id": 2}, {"email": "john@wick.com", "id": 1}],
            "nb_block": 1, "nb_forward": 12, "nb_reply": 3, "note": null, "pinned": true,
            "support_pgp": true, "disable_pgp": false
        }))
        .unwrap();
        assert_eq!(sl.name, "A Name");
        assert!(sl.pinned);
        assert_eq!(sl.note, "");
        assert_eq!(sl.mailboxes, ["2", "1"]);
        assert_eq!(sl.pgp, Some(true));
        assert_eq!(sl.stats.summary(), "12 forwarded · 1 blocked · 3 replied");
        let no_key = parse_simplelogin_alias(&json!({"id": 4, "email": "x@sl.lan", "support_pgp": false}))
            .unwrap();
        assert_eq!(no_key.pgp, None, "PGP isn't offered without a key");

        let addy = parse_addy_alias(&json!({
            "id": "50c9e585", "email": "first@johndoe.anonaddy.com", "active": true, "pinned": true,
            "description": null, "from_name": "John", "emails_forwarded": 5, "emails_blocked": 0,
            "emails_replied": 0, "emails_sent": 2, "recipients": [{"id": "46eebc50", "email": "me@example.com"}]
        }))
        .unwrap();
        assert_eq!((addy.name.as_str(), addy.pinned), ("John", true));
        assert_eq!(addy.mailboxes, ["46eebc50"]);
        assert_eq!(addy.stats.sent, Some(2));
        assert_eq!(addy.pgp, None);

        let mailboxes = parse_mailboxes(
            ForwardingService::SimpleLogin,
            &json!({"mailboxes": [
                {"email": "a@b.c", "id": 1, "default": true, "verified": true},
                {"email": "m1@example.com", "id": 2, "default": false, "verified": false}
            ]}),
        );
        assert_eq!(
            mailboxes,
            [ServiceMailbox {
                id: "1".into(),
                email: "a@b.c".into()
            }],
            "unverified mailboxes can't be chosen"
        );
        let recipients = parse_mailboxes(
            ForwardingService::Addy,
            &json!({"data": [{"id": "46eebc50", "email": "Me@Example.com"}]}),
        );
        assert_eq!(recipients[0].email, "me@example.com");
        assert!(parse_mailboxes(ForwardingService::FirefoxRelay, &json!({})).is_empty());
    }

    #[test]
    fn reads_an_aliass_contacts_and_their_reverse_aliases() {
        let v = json!({"contacts": [
            {"id": 1, "contact": "ana@example.org", "reverse_alias_address": "RA+Ana.xyz@SimpleLogin.co",
             "block_forward": true, "last_email_sent_timestamp": 1700000000},
            {"id": 2, "contact": "bo@example.org", "reverse_alias_address": "ra+bo@simplelogin.co",
             "block_forward": false, "last_email_sent_timestamp": null},
            {"id": 3, "contact": "nobody", "reverse_alias_address": ""},
            // As SimpleLogin's documentation shows it: no reverse_alias_address.
            {"id": 4, "contact": "marketing@example.com", "block_forward": false,
             "reverse_alias": "marketing at example.com <reply+bzvpaz@sl.co>"}
        ]});
        let got = parse_contacts(&v);
        assert_eq!(got.len(), 3);
        assert_eq!(got[2].address, "reply+bzvpaz@sl.co");
        assert_eq!(got[2].id, "4");
        assert_eq!(got[0].id, "1");
        assert_eq!(got[0].contact, "ana@example.org");
        assert_eq!(got[0].address, "ra+ana.xyz@simplelogin.co");
        assert!(got[0].blocked);
        assert_eq!(got[0].last_sent, Some(1700000000));
        assert_eq!(got[1].last_sent, None);
    }

    #[test]
    fn reads_an_aliass_activity() {
        let v = json!({"activities": [
            {"action": "reply", "from": "me@sl.co", "to": "Ana@Example.org", "timestamp": 1700000000,
             "reverse_alias": "\"ana at example.org\" <ra+ana@sl.co>"},
            {"action": "forward", "from": "bo@example.org", "to": "me@sl.co", "timestamp": 1700000001,
             "reverse_alias_address": "RA+Bo@sl.co"},
            {"action": "block", "from": "spam@example.org", "to": "me@sl.co", "timestamp": 1}
        ]});
        let got = parse_activities(&v);
        assert_eq!(got.len(), 3);
        assert_eq!(got[0].kind, ActivityKind::Reply);
        assert_eq!(got[0].contact, "ana@example.org");
        assert_eq!(got[0].reverse_alias, "ra+ana@sl.co");
        assert_eq!(got[1].kind, ActivityKind::Forward);
        assert_eq!(got[1].contact, "bo@example.org");
        assert_eq!(got[1].reverse_alias, "ra+bo@sl.co");
        assert_eq!(got[2].kind, ActivityKind::Other);
    }

    #[test]
    fn reads_the_domains_aliases_can_use() {
        let sl = json!({"can_create": true, "prefix_suggestion": "shop", "suffixes": [
            {"suffix": "@me.org", "signed_suffix": "@me.org.X", "is_custom": true, "is_premium": false},
            {"suffix": ".cat@simplelogin.com", "signed_suffix": ".cat@simplelogin.com.Y", "is_custom": false, "is_premium": false},
            {"suffix": ".dog@slmail.me", "signed_suffix": ".dog@slmail.me.Z", "is_custom": false, "is_premium": true}
        ]});
        let got = parse_simplelogin_options(&sl);
        assert_eq!(got.prefix_suggestion, "shop");
        let kinds: Vec<_> = got.domains.iter().map(|d| d.kind).collect();
        assert_eq!(kinds, [DomainKind::Custom, DomainKind::Shared, DomainKind::Premium]);
        // A shared suffix's word changes between requests; its domain matches.
        assert_eq!(
            simplelogin_signed_suffix(&sl, Some(".bird@slmail.me")).as_deref(),
            Some(".dog@slmail.me.Z")
        );
        assert_eq!(
            simplelogin_signed_suffix(&sl, None).as_deref(),
            Some("@me.org.X")
        );
        let mailboxes = json!({"mailboxes": [
            {"id": 1, "email": "a@x.org", "default": false},
            {"id": 2, "email": "b@x.org", "default": true}
        ]});
        assert_eq!(simplelogin_mailbox(&mailboxes, Some("A@x.org")), Some(json!(1)));
        assert_eq!(simplelogin_mailbox(&mailboxes, None), Some(json!(2)));

        let addy = json!({"data": ["anonaddy.me", "jo.anonaddy.com", "me.org"], "defaultAliasDomain": "me.org"});
        let custom = json!({"data": [{"domain": "me.org"}]});
        let got = parse_addy_options(&addy, &custom, "Jo");
        let listed: Vec<_> = got
            .domains
            .iter()
            .map(|d| (d.suffix.as_str(), d.kind, d.custom_prefix))
            .collect();
        assert_eq!(
            listed,
            [
                ("@me.org", DomainKind::Custom, true),
                ("@anonaddy.me", DomainKind::Shared, false),
                ("@jo.anonaddy.com", DomainKind::Username, true),
            ]
        );
    }

    #[test]
    fn reads_a_new_duck_address() {
        let a = parse_duck_alias(&json!({ "address": "Quiet-Fox7" }), " shop ").unwrap();
        assert_eq!((a.id.as_str(), a.email.as_str(), a.note.as_str()), ("quiet-fox7@duck.com", "quiet-fox7@duck.com", "shop"));
        assert!(a.enabled);
        assert!(parse_duck_alias(&json!({ "address": "x@evil.example" }), "").is_none());
        assert!(parse_duck_alias(&json!({}), "").is_none());
    }

    #[test]
    fn servers_must_be_secure_unless_local() {
        assert_eq!(
            server_url(ForwardingService::SimpleLogin, "").unwrap(),
            "https://app.simplelogin.io"
        );
        assert_eq!(
            server_url(ForwardingService::Addy, "https://mail.example.org/").unwrap(),
            "https://mail.example.org"
        );
        assert!(server_url(ForwardingService::Addy, "http://mail.example.org").is_err());
        assert!(server_url(ForwardingService::Addy, "http://localhost:8000").is_ok());
        assert!(server_url(ForwardingService::Addy, "not a url").is_err());
    }

    #[test]
    fn error_replies_name_the_problem() {
        assert_eq!(
            error_message(r#"{"error":"Alias limit reached"}"#).as_deref(),
            Some("Alias limit reached")
        );
        assert_eq!(error_message("<html>"), None);
    }
}
