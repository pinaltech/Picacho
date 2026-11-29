//! Verified IMAP connections, stable identities, and remote folder resolution.
use super::{
    sasl::{self, Mechanism},
    stream::ImapStream,
    wire::Wire,
};
use crate::manage::model::*;
use anyhow::{Context, Result, bail, ensure};
use web_time::Instant;
use std::{
    net::{TcpStream, ToSocketAddrs},
    time::Duration,
};
pub(crate) type ImapSession = imap::Session<ImapStream>;
pub(crate) fn tcp(host: &str, port: u16) -> Result<Wire> {
    let addrs = (host, port)
        .to_socket_addrs()
        .context(super::retry::Unreachable(
            t!("sync-imap-server-hostname-could-not-be-resolved").into(),
        ))?;
    let mut last = None;
    let deadline = Instant::now() + Duration::from_secs(12);
    for addr in addrs {
        let Some(remaining) = deadline.checked_duration_since(Instant::now()) else {
            break;
        };
        match TcpStream::connect_timeout(&addr, remaining.min(Duration::from_secs(3))) {
            Ok(s) => {
                s.set_read_timeout(Some(Duration::from_secs(30)))?;
                s.set_write_timeout(Some(Duration::from_secs(30)))?;
                return Ok(Wire::new(s));
            }
            Err(e) => last = Some(e),
        }
    }
    Err(super::retry::Unreachable(t!("sync-imap-could-not-connect-to", host = host, port = port, error = last.map(|e| e.to_string()).unwrap_or_default()))
    .into())
}
pub(crate) fn imap_login(
    a: &Account,
    s: &Secret,
    tls: &native_tls::TlsConnector,
) -> Result<ImapSession> {
    imap_login_interruptible(a, s, tls).map(|(session, ..)| session)
}
/// Signs in, also returning a copy of what the server sends when asked
/// (see `Tap`), for response codes the imap crate drops (COPYUID,
/// APPENDUID in a tagged OK).
pub(crate) fn imap_login_tapped(
    a: &Account,
    s: &Secret,
    tls: &native_tls::TlsConnector,
) -> Result<(ImapSession, super::stream::Tap)> {
    imap_login_interruptible(a, s, tls).map(|(session, _, tap)| (session, tap))
}
/// The new UIDs a server gave copied or moved messages (UIDPLUS's
/// `[COPYUID validity from to]`): the target's UIDVALIDITY, and each
/// source UID with its new one.
pub(crate) fn copy_uids(heard: &[u8]) -> Option<(u32, Vec<(u32, u32)>)> {
    let text = String::from_utf8_lossy(heard);
    let start = text.find("[COPYUID ")? + "[COPYUID ".len();
    let end = start + text[start..].find(']')?;
    let mut words = text[start..end].split_ascii_whitespace();
    let validity = words.next()?.parse().ok()?;
    let from = uid_set_list(words.next()?)?;
    let to = uid_set_list(words.next()?)?;
    (from.len() == to.len()).then(|| (validity, from.into_iter().zip(to).collect()))
}
/// The UID a server gave an appended message (`[APPENDUID validity uid]`).
pub(crate) fn append_uid(heard: &[u8]) -> Option<(u32, u32)> {
    let text = String::from_utf8_lossy(heard);
    let start = text.find("[APPENDUID ")? + "[APPENDUID ".len();
    let end = start + text[start..].find(']')?;
    let mut words = text[start..end].split_ascii_whitespace();
    let validity = words.next()?.parse().ok()?;
    let uid = words.next()?;
    // One message appended: one UID (`append_uids` reads several).
    uid.parse().ok().map(|uid| (validity, uid))
}
/// The UIDs a server gave messages appended together (MULTIAPPEND's
/// `[APPENDUID validity 4:6]`), in order.
pub(crate) fn append_uids(heard: &[u8]) -> Option<(u32, Vec<u32>)> {
    let text = String::from_utf8_lossy(heard);
    let start = text.rfind("[APPENDUID ")? + "[APPENDUID ".len();
    let end = start + text[start..].find(']')?;
    let mut words = text[start..end].split_ascii_whitespace();
    let validity = words.next()?.parse().ok()?;
    Some((validity, uid_set_list(words.next()?)?))
}
/// A UID set ("4,7:9") in order, as COPYUID pairs them: a range counts
/// from its first number to its second, either way.
fn uid_set_list(set: &str) -> Option<Vec<u32>> {
    // At most this many in all, not only in each range: a short reply of
    // ranges repeated ("1:100000,1:100000,…") asked for gigabytes.
    const MOST: u64 = 1_000_000;
    let mut out = Vec::new();
    for part in set.split(',') {
        match part.split_once(':') {
            Some((a, b)) => {
                let (a, b): (u32, u32) = (a.parse().ok()?, b.parse().ok()?);
                if out.len() as u64 + u64::from(b.abs_diff(a)) >= MOST {
                    return None;
                }
                if a <= b {
                    out.extend(a..=b);
                } else {
                    out.extend((b..=a).rev());
                }
            }
            None => out.push(part.parse().ok()?),
        }
    }
    Some(out)
}
/// Signs in, also returning a handle that closes the connection from
/// another thread (to end a session waiting in IDLE), and one that copies
/// what the server sends (to see what woke an IDLE).
pub(crate) fn imap_login_interruptible(
    a: &Account,
    s: &Secret,
    tls: &native_tls::TlsConnector,
) -> Result<(ImapSession, TcpStream, super::stream::Tap)> {
    let mut socket = tcp(&a.incoming_host, a.incoming_port)?;
    if a.incoming_starttls {
        // The imap crate's secure() only accepts TcpStream. Perform the small
        // plaintext upgrade here so bounded I/O also covers STARTTLS sessions.
        starttls(&mut socket)?;
    }
    let mut stream = ImapStream::new(
        tls.connect(&a.incoming_host, socket)
            .map_err(|e| anyhow::anyhow!(t!("sync-imap-imap-tls-handshake-failed", error = e.to_string())))?,
    );
    let compressing = stream.compression_switch();
    let interrupter = stream.interrupter()?;
    let tap = stream.tap();
    // What the server offers for signing in, asked before the imap crate
    // takes the stream (it has no CAPABILITY before login). IMAP sends no
    // second greeting after STARTTLS.
    let caps = pre_auth_capabilities(&mut stream, !a.incoming_starttls)?;
    let binding = stream.binding();
    let mut client = imap::Client::new(stream);
    client.greeting_read = true;
    let offered = auth_mechanisms(&caps);
    let initial_response = initial_response_allowed(&caps);
    let credentials = |user: &str, secret: &str| sasl::Credentials {
        user: user.to_owned(),
        secret: secret.to_owned(),
        host: a.incoming_host.clone(),
        port: a.incoming_port,
        binding: binding.clone(),
        service: "imap",
    };
    let authenticate = |client, mechanism, credentials| {
        authenticate(client, mechanism, credentials, initial_response)
    };
    let session = if a.kerberos {
        // Kerberos only: never a password, and never another mechanism.
        // Bound to the TLS channel (GS2-KRB5-PLUS) where there is one, as
        // SMTP and ManageSieve do.
        match Mechanism::choose_bound(&sasl::KERBEROS_ORDER, offered.iter().map(String::as_str), !binding.is_empty()) {
            Some(mechanism) => authenticate(client, mechanism, credentials(a.login(), "")),
            None => bail!(
                t!("sync-imap-doesnt-offer-kerberos-sign-in-auth", host = a.incoming_host)
            ),
        }
    } else if a.oauth {
        // XOAUTH2 when the server lists neither: Gmail and Outlook take it.
        let mechanism = Mechanism::choose(&sasl::TOKEN_ORDER, offered.iter().map(String::as_str))
            .unwrap_or(Mechanism::XOAuth2);
        // An organization's servers may know people by a user name.
        let user = if a.sso.is_some() { a.login() } else { &a.email };
        authenticate(client, mechanism, credentials(user, &s.access_token))
    } else if let Some(mechanism) = Mechanism::choose_bound(
        &sasl::SCRAM_ORDER,
        offered.iter().map(String::as_str),
        !binding.is_empty(),
    ) {
        authenticate(client, mechanism, credentials(a.login(), &s.password))
    } else if !caps.iter().any(|c| c == "LOGINDISABLED") {
        client
            .login(a.login(), &s.password)
            .map_err(|(e, _)| e.into())
    } else {
        match Mechanism::choose(
            &[Mechanism::Plain, Mechanism::Login, Mechanism::CramMd5],
            offered.iter().map(String::as_str),
        ) {
            Some(mechanism) => authenticate(client, mechanism, credentials(a.login(), &s.password)),
            None => bail!(
                t!("sync-imap-offers-no-sign-in-method-picacho", host = a.incoming_host)
            ),
        }
    };
    let mut session = session.map_err(|e| {
        let rejected = e
            .downcast_ref::<imap::Error>()
            .is_some_and(|e| matches!(e, imap::Error::No(_) | imap::Error::Bad(_)));
        let error = e.context(t!("sync-imap-imap-authentication-failed"));
        if rejected {
            error.context(crate::manage::status::AccessFailure::Authentication)
        } else {
            error
        }
    })?;
    prepare(&mut session, &compressing)?;
    Ok((session, interrupter, tap))
}
/// What the app tells servers that ask who is connecting (ID, RFC 2971).
const CLIENT_ID: &str = concat!(
    "ID (\"name\" \"Picacho\" \"version\" \"",
    env!("CARGO_PKG_VERSION"),
    "\" \"vendor\" \"Pinal\")"
);
/// After signing in: says who is connecting where the server asks (ID),
/// and compresses the session where it can (COMPRESS=DEFLATE). Neither is
/// required; a server that refuses one is used without it.
fn prepare(session: &mut ImapSession, compressing: &std::sync::atomic::AtomicBool) -> Result<()> {
    let caps = session.capabilities()?;
    let (id, deflate) = (caps.has_str("ID"), caps.has_str("COMPRESS=DEFLATE"));
    drop(caps);
    if id {
        optional(session.run_command_and_check_ok(CLIENT_ID))?;
    }
    if deflate && optional(session.run_command_and_check_ok("COMPRESS DEFLATE"))? {
        // Both directions are compressed from the next byte on.
        compressing.store(true, std::sync::atomic::Ordering::Release);
    }
    Ok(())
}
/// An optional command's result: whether the server accepted it. A refusal
/// is no error; a broken connection is.
pub(crate) fn optional(result: imap::error::Result<()>) -> Result<bool> {
    match result {
        Ok(()) => Ok(true),
        Err(imap::error::Error::No(_) | imap::error::Error::Bad(_)) => Ok(false),
        Err(e) => Err(e.into()),
    }
}
/// A SASL exchange as the imap crate drives it: each challenge in, each
/// answer out. A failed step answers with nothing, which the server refuses;
/// the step's own error is kept to say why.
struct Sasl {
    exchange: std::cell::RefCell<sasl::Exchange>,
    failed: std::cell::RefCell<Option<anyhow::Error>>,
}
impl imap::Authenticator for Sasl {
    type Response = Vec<u8>;
    fn process(&self, challenge: &[u8]) -> Vec<u8> {
        match self.exchange.borrow_mut().step(challenge) {
            Ok(answer) => answer,
            Err(e) => {
                *self.failed.borrow_mut() = Some(e);
                Vec::new()
            }
        }
    }
}
/// Signs in with AUTHENTICATE and a SASL mechanism.
fn authenticate(
    client: imap::Client<ImapStream>,
    mechanism: Mechanism,
    credentials: sasl::Credentials,
    initial_response: bool,
) -> Result<ImapSession> {
    let auth = Sasl {
        exchange: std::cell::RefCell::new(sasl::Exchange::new(mechanism, credentials)),
        failed: std::cell::RefCell::new(None),
    };
    // With SASL-IR the client's first message follows the mechanism's name
    // ("=" when empty); the imap crate sends the command as given.
    let command = match initial_response
        .then(|| auth.exchange.borrow_mut().initial())
        .flatten()
    {
        Some(first) if first.is_empty() => format!("{} =", mechanism.name()),
        Some(first) => format!("{} {}", mechanism.name(), sasl::encode(&first)),
        None => mechanism.name().to_owned(),
    };
    let result = client.authenticate(command, &auth);
    if let Some(e) = auth.failed.borrow_mut().take() {
        return Err(e.context(crate::manage::status::AccessFailure::Authentication));
    }
    let mut session = match result {
        Ok(session) => session,
        Err((e, _)) => {
            let reason = auth.exchange.borrow().refusal().map(str::to_owned);
            let e = anyhow::Error::new(e);
            return Err(match reason {
                Some(reason) => e.context(t!("sync-imap-the-server-refused-the-token", reason = reason)),
                None => e,
            });
        }
    };
    // SCRAM: the server must also have proved it knows the password.
    if let Err(e) = auth.exchange.borrow_mut().finish(None) {
        let _ = session.logout();
        return Err(e.context(crate::manage::status::AccessFailure::Authentication));
    }
    Ok(session)
}
/// The greeting (unless already read, after STARTTLS) and CAPABILITY,
/// before signing in, read straight from the stream so nothing is left
/// buffered for the imap crate. Capabilities in uppercase.
fn pre_auth_capabilities(stream: &mut ImapStream, greeting: bool) -> Result<Vec<String>> {
    use std::io::Write;
    let words = |text: &str| -> Vec<String> {
        text.split_ascii_whitespace()
            .map(str::to_ascii_uppercase)
            .collect()
    };
    if greeting {
        let hello = read_line(stream)?;
        ensure!(
            hello.starts_with("* OK") && !hello.starts_with("* OKAY"),
            t!("sync-imap-imap-server-rejected-connection")
        );
        // Servers often list their capabilities in the greeting.
        if let Some((listed, _)) = hello
            .split_once("[CAPABILITY ")
            .and_then(|(_, rest)| rest.split_once(']'))
        {
            return Ok(words(listed));
        }
    }
    stream.write_all(b"p0 CAPABILITY\r\n")?;
    stream.flush()?;
    let mut caps = Vec::new();
    loop {
        let reply = read_line(stream)?;
        if let Some(rest) = reply.strip_prefix("p0 ") {
            ensure!(rest.starts_with("OK"), t!("sync-imap-the-imap-server-refused-capability"));
            return Ok(caps);
        }
        if let Some(listed) = reply.strip_prefix("* CAPABILITY ") {
            caps.extend(words(listed));
        }
    }
}
/// One line from the server, a byte at a time so nothing past it is read.
fn read_line(stream: &mut impl std::io::Read) -> Result<String> {
    let mut bytes = Vec::new();
    let mut byte = [0u8; 1];
    while !bytes.ends_with(b"\r\n") {
        ensure!(bytes.len() <= 8192, t!("sync-imap-the-imap-servers-reply-is-too"));
        let n = stream.read(&mut byte)?;
        ensure!(n == 1, t!("sync-imap-the-imap-server-closed-the-connection"));
        bytes.push(byte[0]);
    }
    Ok(String::from_utf8_lossy(&bytes).trim_end().to_owned())
}
/// Whether the first SASL message may go with AUTHENTICATE, saving a
/// round trip (SASL-IR, RFC 4959). IMAP4rev2 has it built in (RFC 9051
/// §6.2.2: rev2 servers accept an initial response), so a server listing
/// IMAP4rev2 takes it even where it doesn't list SASL-IR.
fn initial_response_allowed(caps: &[String]) -> bool {
    caps.iter().any(|c| c == "SASL-IR" || c == "IMAP4REV2")
}
/// The SASL mechanisms in a capability list ("AUTH=PLAIN"…).
fn auth_mechanisms(caps: &[String]) -> Vec<String> {
    caps.iter()
        .filter_map(|c| c.strip_prefix("AUTH="))
        .map(str::to_owned)
        .collect()
}
pub(crate) fn same_validity(a: &Mail, b: &Mail) -> bool {
    a.id.rsplit(':').nth(1) == b.id.rsplit(':').nth(1)
}
pub(crate) fn uid_set(uids: &[u32]) -> String {
    uids.iter()
        .map(u32::to_string)
        .collect::<Vec<_>>()
        .join(",")
}
#[derive(Clone)]
pub(crate) struct Name {
    pub(crate) name: String,
    attributes: Vec<String>,
    delimiter: Option<String>,
}
impl Name {
    /// Whether the server gave this mailbox `attribute`. Attributes are
    /// case-insensitive (\\Noselect, \\NoSelect…).
    pub(crate) fn has(&self, attribute: &str) -> bool {
        // Whole attributes only: `\Sent` is not `\SentArchive`.
        let attribute = attribute.trim_start_matches('\\');
        self.attributes
            .iter()
            .any(|a| a.trim_start_matches('\\').eq_ignore_ascii_case(attribute))
    }
    pub(crate) fn delimiter(&self) -> Option<&str> {
        self.delimiter.as_deref().filter(|d| !d.is_empty())
    }
    /// A mailbox as LIST would give it, for tests elsewhere.
    #[cfg(test)]
    pub(crate) fn for_test(name: &str, delimiter: &str, attributes: &[&str]) -> Self {
        Self {
            name: name.to_owned(),
            attributes: attributes.iter().map(|a| (*a).to_owned()).collect(),
            delimiter: Some(delimiter.to_owned()),
        }
    }
    /// Whether folders can be made inside this one: the server has a
    /// hierarchy and has not marked it \Noinferiors.
    fn nestable(&self) -> bool {
        self.delimiter().is_some() && !self.has("NoInferiors") && !self.has("Noinferiors")
    }
}
/// What a listing asks for besides the names.
#[derive(Clone, Copy, Debug, Default)]
pub(crate) struct ListOptions {
    /// Standard folders by role (SPECIAL-USE).
    pub(crate) special_use: bool,
    /// Each folder's counters in the same reply (LIST-STATUS, RFC 5819),
    /// with HIGHESTMODSEQ where the server has CONDSTORE.
    pub(crate) list_status: bool,
    pub(crate) condstore: bool,
    /// Only subscribed folders are shown: the others get `HIDDEN`, unless
    /// none of the account's own folders is subscribed (a server or person
    /// that doesn't use subscriptions).
    pub(crate) subscribed_only: bool,
    /// RETURN options may be used (LIST-EXTENDED, RFC 5258).
    pub(crate) list_extended: bool,
}

/// A folder's counters from the listing (LIST-STATUS).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) struct FolderStatus {
    pub(crate) validity: u32,
    pub(crate) uid_next: u32,
    pub(crate) messages: u32,
    pub(crate) modseq: Option<u64>,
}

/// Picacho's own mark on a listed folder that isn't shown (an
/// unsubscribed one): never an attribute a server sends.
const HIDDEN: &str = "\\PicachoHidden";

/// Every mailbox on the server, also in the namespaces `others` names
/// (other users' and shared folders, where the server doesn't list them
/// with the rest), with what `options` asks for. Names as the cache keeps
/// them; counters by name too.
pub(crate) fn list_full(
    session: &mut ImapSession,
    options: &ListOptions,
    others: &[String],
    utf8: bool,
) -> Result<(Vec<Name>, std::collections::HashMap<String, FolderStatus>)> {
    // RETURN options are LIST-EXTENDED syntax (RFC 5258), which LIST-STATUS
    // implies (RFC 5819). Without it, SPECIAL-USE attributes come in the
    // plain LIST reply (RFC 6154 §2) and subscriptions from LSUB.
    let extended = options.list_extended || options.list_status;
    let mut returns = Vec::new();
    if options.special_use && extended {
        returns.push("SPECIAL-USE".to_owned());
    }
    if options.subscribed_only && extended {
        returns.push("SUBSCRIBED".to_owned());
    }
    if options.list_status {
        returns.push(format!(
            "STATUS (UIDVALIDITY UIDNEXT MESSAGES{})",
            if options.condstore { " HIGHESTMODSEQ" } else { "" }
        ));
    }
    let returns = returns.join(" ");
    let (mut names, mut status) = list_pattern(session, "*", &returns)?;
    for prefix in others {
        if prefix.is_empty() || names.iter().any(|n| n.name.starts_with(prefix.as_str())) {
            continue;
        }
        // A namespace the server lists apart; one it refuses is skipped.
        let pattern = format!("{prefix}*");
        let Ok((more, counted)) = list_pattern(session, &pattern, &returns) else {
            continue;
        };
        for n in more {
            if !names.iter().any(|m| m.name == n.name) {
                names.push(n);
            }
        }
        status.extend(counted);
    }
    if options.subscribed_only {
        let subscribed: std::collections::HashSet<String> = if extended {
            names
                .iter()
                .filter(|n| n.has("\\Subscribed"))
                .map(|n| n.name.clone())
                .collect()
        } else {
            session
                .lsub(Some(""), Some("*"))?
                .iter()
                .map(|n| n.name().to_owned())
                .collect()
        };
        let any = custom_folders(&names)
            .iter()
            .any(|f| subscribed.contains(&f.name));
        if any {
            for n in &mut names {
                if !subscribed.contains(&n.name) && !n.name.eq_ignore_ascii_case("INBOX") {
                    n.attributes.push(HIDDEN.to_owned());
                }
            }
        }
    }
    let cache = |name: &str| super::imap_ext::cache_name(name, utf8);
    Ok((
        names
            .into_iter()
            .map(|n| Name {
                name: cache(&n.name),
                ..n
            })
            .collect(),
        status.into_iter().map(|(k, v)| (cache(&k), v)).collect(),
    ))
}

/// A LIST attribute as the server spelled it (`\Noselect`, `\Sent`…).
fn attribute_text(a: &imap::types::NameAttribute<'_>) -> String {
    use imap::types::NameAttribute as A;
    match a {
        A::NoInferiors => "\\Noinferiors".into(),
        A::NoSelect => "\\Noselect".into(),
        A::Marked => "\\Marked".into(),
        A::Unmarked => "\\Unmarked".into(),
        A::Custom(c) => c.to_string(),
    }
}
/// The mailboxes `pattern` matches, with `returns` (RETURN options, empty
/// for none) and the counters LIST-STATUS sends with them. Wire names.
fn list_pattern(
    session: &mut ImapSession,
    pattern: &str,
    returns: &str,
) -> Result<(Vec<Name>, std::collections::HashMap<String, FolderStatus>)> {
    let mut status = std::collections::HashMap::new();
    if returns.is_empty() {
        return Ok((
            session
                .list(Some(""), Some(pattern))?
                .iter()
                .map(|n| Name {
                    name: n.name().into(),
                    attributes: n.attributes().iter().map(attribute_text).collect(),
                    delimiter: n.delimiter().map(Into::into),
                })
                .collect(),
            status,
        ));
    }
    let data = session.run_command_and_read_response(format!(
        "LIST \"\" {} RETURN ({returns})",
        quote(pattern)?
    ))?;
    let mut names = Vec::new();
    for response in responses(&data)? {
        match response {
            imap_proto::Response::MailboxData(imap_proto::MailboxDatum::List {
                flags,
                delimiter,
                name,
            }) => names.push(Name {
                name: name.into(),
                attributes: flags.iter().map(|f| (*f).into()).collect(),
                delimiter: delimiter.map(Into::into),
            }),
            imap_proto::Response::MailboxData(imap_proto::MailboxDatum::Status {
                mailbox,
                status: attributes,
            }) => {
                let mut s = FolderStatus::default();
                for a in attributes {
                    match a {
                        imap_proto::StatusAttribute::UidValidity(v) => s.validity = v,
                        imap_proto::StatusAttribute::UidNext(v) => s.uid_next = v,
                        imap_proto::StatusAttribute::Messages(v) => s.messages = v,
                        imap_proto::StatusAttribute::HighestModSeq(v) => s.modseq = Some(v),
                        _ => {}
                    }
                }
                status.insert(mailbox.to_owned(), s);
            }
            _ => {}
        }
    }
    Ok((names, status))
}
const STANDARD_ATTRIBUTES: [&str; 8] = [
    "Sent",
    "Drafts",
    "Trash",
    "Junk",
    "All",
    "Archive",
    "Flagged",
    "Important",
];
const STANDARD_NAMES: [&str; 14] = [
    "INBOX",
    "Sent",
    "Sent Items",
    "Sent Mail",
    "Drafts",
    "Trash",
    "Deleted Items",
    "Deleted",
    "Junk",
    "Junk Email",
    "Spam",
    "Archive",
    "Archives",
    "Outbox",
];
/// Folders shown beneath the inbox: everything selectable that is not one of
/// the standard mailboxes, nested by the server's hierarchy delimiter.
pub(crate) fn custom_folders(names: &[Name]) -> Vec<RemoteFolder> {
    let mut out: Vec<RemoteFolder> = names
        .iter()
        // Placeholders in the hierarchy can't be opened: \\Noselect, and
        // \\NonExistent from servers with LIST-EXTENDED.
        .filter(|n| !n.has("NoSelect") && !n.has("NonExistent") && !n.has(HIDDEN))
        .filter(|n| !STANDARD_ATTRIBUTES.iter().any(|a| n.has(a)))
        .filter(|n| !gmail_system(&n.name))
        .filter_map(|n| {
            let delimiter = n.delimiter.as_deref().filter(|d| !d.is_empty());
            let mut parts: Vec<&str> = match delimiter {
                Some(d) => n.name.split(d).collect(),
                None => vec![n.name.as_str()],
            };
            if parts.len() > 1 && parts[0].eq_ignore_ascii_case("INBOX") {
                parts.remove(0);
            }
            let leaf = parts.last()?;
            if parts.len() == 1 && STANDARD_NAMES.iter().any(|s| s.eq_ignore_ascii_case(leaf)) {
                return None;
            }
            Some(RemoteFolder {
                name: n.name.clone(),
                label: decode_name(leaf),
                depth: parts.len() - 1,
                nestable: n.nestable(),
            })
        })
        .collect();
    out.sort_by_key(|f| f.name.to_lowercase());
    // A folder whose parents aren't listed (another user's or a shared
    // folder, under a namespace that can't be opened, or one inside a
    // hidden folder) sits under the nearest one that is, its label naming
    // the path between: "alice/Projects" rather than an orphan "Projects".
    let delimiters: std::collections::HashMap<&str, &str> = names
        .iter()
        .filter_map(|n| Some((n.name.as_str(), n.delimiter()?)))
        .collect();
    let mut placed: std::collections::HashMap<String, usize> = std::collections::HashMap::new();
    let mut by_length: Vec<usize> = (0..out.len()).collect();
    by_length.sort_by_key(|&i| out[i].name.len());
    for i in by_length {
        let name = out[i].name.clone();
        let Some(d) = delimiters.get(name.as_str()).copied() else {
            placed.insert(name, out[i].depth);
            continue;
        };
        let parts: Vec<&str> = name.split(d).collect();
        let first = usize::from(parts.len() > 1 && parts[0].eq_ignore_ascii_case("INBOX"));
        let parent = (first + 1..parts.len()).rev().find_map(|end| {
            let ancestor = parts[..end].join(d);
            placed.get(&ancestor).map(|&depth| (end, depth))
        });
        let (from, depth) = match parent {
            Some((end, depth)) => (end, depth + 1),
            None => (first, 0),
        };
        if from + 1 < parts.len() || depth != out[i].depth {
            out[i].depth = depth;
            out[i].label = parts[from..]
                .iter()
                .map(|p| decode_name(p))
                .collect::<Vec<_>>()
                .join("/");
        }
        placed.insert(name, depth);
    }
    out
}
/// Whether `name` is Gmail's system container ("[Gmail]", or "[Google
/// Mail]" in some countries) or a mailbox inside it. The container can't be
/// opened, everything in it is a standard mailbox, and Gmail allows no
/// labels of one's own there, so none of it is listed as a folder.
pub(crate) fn gmail_system(name: &str) -> bool {
    ["[Gmail]", "[Google Mail]"].iter().any(|root| {
        name.get(..root.len())
            .is_some_and(|start| start.eq_ignore_ascii_case(root))
            && matches!(name.as_bytes().get(root.len()), None | Some(b'/' | b'.'))
    })
}
/// Whether a server folder may be deleted: one of the account's own
/// folders (not the inbox, a standard mailbox, or Gmail's system labels)
/// without subfolders, which servers treat differently (some refuse, some
/// leave them behind).
pub(crate) fn deletable(names: &[Name], provider: Provider, name: &str) -> Result<()> {
    let Some(folder) = names.iter().find(|n| n.name == name) else {
        bail!(t!("sync-imap-is-no-longer-on-the-server", name = name));
    };
    ensure!(
        custom_folders(names).iter().any(|f| f.name == name)
            && !(provider == Provider::Gmail && name.starts_with("[Gmail]")),
        t!("sync-imap-is-one-of-the-mailboxs-standard", name = name)
    );
    let delimiter = folder.delimiter.as_deref().filter(|d| !d.is_empty());
    if let Some(d) = delimiter {
        let prefix = format!("{name}{d}");
        ensure!(
            !names.iter().any(|n| n.name.starts_with(&prefix)),
            t!("sync-imap-has-folders-inside-it-delete-those", name = name)
        );
    }
    Ok(())
}
/// The server's hierarchy delimiter, as the inbox (or else any folder) reports it.
fn hierarchy(names: &[Name]) -> Option<&str> {
    names
        .iter()
        .find(|n| n.name.eq_ignore_ascii_case("INBOX"))
        .and_then(Name::delimiter)
        .or_else(|| names.iter().find_map(Name::delimiter))
}
/// Where top-level folders go. Some servers (Courier, older Cyrus) keep
/// every folder inside the inbox ("INBOX.Receipts"); new ones follow suit.
fn top_prefix(names: &[Name]) -> String {
    let Some(d) = hierarchy(names) else {
        return String::new();
    };
    let prefix = format!("INBOX{d}");
    let mut others = names
        .iter()
        .filter(|n| !n.name.eq_ignore_ascii_case("INBOX"))
        .peekable();
    let inside = others.peek().is_some()
        && others.all(|n| {
            n.name.len() > prefix.len()
                && n.name.is_char_boundary(prefix.len())
                && n.name[..prefix.len()].eq_ignore_ascii_case(&prefix)
        });
    if inside {
        names
            .iter()
            .find(|n| n.name.eq_ignore_ascii_case("INBOX"))
            .map_or(prefix, |n| format!("{}{d}", n.name))
    } else {
        String::new()
    }
}
/// A folder name as typed, checked for what servers refuse or would
/// misread (wildcards, the hierarchy delimiter), and encoded for IMAP.
fn leaf_name(leaf: &str, delimiter: Option<&str>) -> Result<String> {
    let leaf = leaf.trim();
    ensure!(!leaf.is_empty(), t!("sync-imap-enter-a-name-for-the-folder"));
    ensure!(
        !leaf.chars().any(char::is_control),
        t!("sync-imap-folder-names-cant-contain-line-breaks")
    );
    ensure!(
        !leaf.contains(['*', '%']),
        t!("sync-imap-folder-names-cant-contain-or")
    );
    if let Some(d) = delimiter {
        ensure!(!leaf.contains(d), t!("sync-imap-folder-names-cant-contain", delimiter = d));
    }
    let encoded = encode_name(leaf);
    ensure!(encoded.len() <= 200, t!("sync-imap-that-folder-name-is-too-long"));
    Ok(encoded)
}
/// Whether `prefix` puts folders at the top of the folder list: nothing,
/// the inbox's own (on servers that keep everything inside it), or the
/// personal namespace's.
fn at_top(prefix: &str, namespace: Option<&str>) -> bool {
    prefix.is_empty()
        || namespace == Some(prefix)
        || (prefix.chars().count() == 6
            && prefix
                .get(..5)
                .is_some_and(|p| p.eq_ignore_ascii_case("INBOX")))
}
/// Refuses a full folder name that the server already has, or that would
/// be taken for one of the standard mailboxes.
fn check_new_name(
    names: &[Name],
    provider: Provider,
    prefix: &str,
    leaf: &str,
    top: bool,
) -> Result<String> {
    let name = format!("{prefix}{leaf}");
    let label = decode_name(leaf);
    ensure!(
        !(top
            && (leaf.eq_ignore_ascii_case("INBOX")
                || STANDARD_NAMES.iter().any(|s| s.eq_ignore_ascii_case(leaf))
                || (provider == Provider::Gmail && leaf.eq_ignore_ascii_case("[Gmail]")))),
        t!("sync-imap-is-the-name-of-a-standard", label = label)
    );
    ensure!(
        !names.iter().any(|n| n.name == name
            || (n.name.eq_ignore_ascii_case("INBOX") && name.eq_ignore_ascii_case("INBOX"))),
        t!("sync-imap-theres-already-a-folder-named-there", label = label)
    );
    Ok(name)
}
/// The server name for a new folder called `leaf`: inside `parent` (one of
/// the account's own folders) or at the top level, which is the personal
/// namespace's prefix where the server reports one (NAMESPACE, RFC 2342).
pub(crate) fn new_folder_name(
    names: &[Name],
    provider: Provider,
    parent: Option<&str>,
    leaf: &str,
    namespace: Option<&str>,
) -> Result<String> {
    let prefix = match parent {
        None => namespace.map_or_else(|| top_prefix(names), str::to_owned),
        Some(parent) => {
            let Some(folder) = names.iter().find(|n| n.name == parent) else {
                bail!(t!("sync-imap-is-no-longer-on-the-server-2", folder = decode_name(parent)));
            };
            ensure!(
                custom_folders(names).iter().any(|f| f.name == parent)
                    && !(provider == Provider::Gmail && parent.starts_with("[Gmail]")),
                t!("sync-imap-folders-cant-be-made-inside", folder = decode_name(parent))
            );
            let Some(d) = folder.delimiter().filter(|_| folder.nestable()) else {
                bail!(
                    t!("sync-imap-the-server-doesnt-allow-folders-inside", folder = decode_name(parent))
                );
            };
            format!("{parent}{d}")
        }
    };
    // The delimiter of where it goes: its parent's, or that of the
    // folders already in the prefix's namespace (RFC 2342 §5: each
    // namespace has its own), else the server's.
    let delimiter = match parent {
        Some(parent) => names.iter().find(|n| n.name == parent).and_then(Name::delimiter),
        None if !prefix.is_empty() => names
            .iter()
            .filter(|n| n.name.starts_with(prefix.as_str()))
            .find_map(Name::delimiter),
        None => None,
    };
    let leaf = leaf_name(leaf, delimiter.or_else(|| hierarchy(names)))?;
    let top = at_top(&prefix, namespace);
    check_new_name(names, provider, &prefix, &leaf, top)
}
/// The server name a folder would have as `leaf`, in the same parent, if
/// it may be renamed: one of the account's own folders, as for deleting.
/// The folder's own subfolders move with it.
pub(crate) fn renamed_folder_name(
    names: &[Name],
    provider: Provider,
    name: &str,
    leaf: &str,
    namespace: Option<&str>,
) -> Result<String> {
    let Some(folder) = names.iter().find(|n| n.name == name) else {
        bail!(t!("sync-imap-is-no-longer-on-the-server-2", folder = decode_name(name)));
    };
    ensure!(
        custom_folders(names).iter().any(|f| f.name == name)
            && !(provider == Provider::Gmail && name.starts_with("[Gmail]")),
        t!("sync-imap-is-one-of-the-mailboxs-standard-2", folder = decode_name(name))
    );
    let delimiter = folder.delimiter().or_else(|| hierarchy(names));
    let prefix = delimiter
        .and_then(|d| name.rfind(d).map(|i| &name[..i + d.len()]))
        .unwrap_or_default();
    let leaf = leaf_name(leaf, delimiter)?;
    if format!("{prefix}{leaf}") == name {
        return Ok(name.into());
    }
    let top = at_top(prefix, namespace);
    check_new_name(names, provider, prefix, &leaf, top)
}
/// A folder and the folders inside it, which move or go with it.
pub(crate) fn folder_and_inside(names: &[Name], name: &str) -> Vec<String> {
    let delimiter = names
        .iter()
        .find(|n| n.name == name)
        .and_then(Name::delimiter)
        .or_else(|| hierarchy(names));
    let mut out = vec![name.to_owned()];
    if let Some(d) = delimiter {
        let prefix = format!("{name}{d}");
        out.extend(
            names
                .iter()
                .filter(|n| n.name.starts_with(&prefix))
                .map(|n| n.name.clone()),
        );
    }
    out
}
/// A mailbox name as people read it. IMAP sends names in modified UTF-7
/// (RFC 3501, 5.1.3); a name that isn't valid is shown as it is.
pub(crate) fn decode_name(name: &str) -> String {
    use base64::Engine as _;
    if !name.contains('&') {
        return name.into();
    }
    let mut out = String::new();
    let mut rest = name;
    while let Some(start) = rest.find('&') {
        out.push_str(&rest[..start]);
        let after = &rest[start + 1..];
        let Some(end) = after.find('-') else {
            return name.into();
        };
        let encoded = &after[..end];
        if encoded.is_empty() {
            out.push('&');
        } else {
            let Ok(bytes) =
                base64::engine::general_purpose::STANDARD_NO_PAD.decode(encoded.replace(',', "/"))
            else {
                return name.into();
            };
            if bytes.len() % 2 != 0 {
                return name.into();
            }
            let units: Vec<u16> = bytes
                .chunks(2)
                .map(|p| u16::from_be_bytes([p[0], p[1]]))
                .collect();
            let Ok(text) = String::from_utf16(&units) else {
                return name.into();
            };
            out.push_str(&text);
        }
        rest = &after[end + 1..];
    }
    out.push_str(rest);
    out
}
/// A name as IMAP's modified UTF-7, the form servers expect in commands.
pub(crate) fn encode_name(name: &str) -> String {
    use base64::Engine as _;
    let mut out = String::new();
    let mut pending: Vec<u16> = Vec::new();
    let flush = |pending: &mut Vec<u16>, out: &mut String| {
        if pending.is_empty() {
            return;
        }
        let bytes: Vec<u8> = pending.iter().flat_map(|u| u.to_be_bytes()).collect();
        out.push('&');
        out.push_str(
            &base64::engine::general_purpose::STANDARD_NO_PAD
                .encode(bytes)
                .replace('/', ","),
        );
        out.push('-');
        pending.clear();
    };
    for c in name.chars() {
        if (' '..='~').contains(&c) {
            flush(&mut pending, &mut out);
            if c == '&' {
                out.push_str("&-");
            } else {
                out.push(c);
            }
        } else {
            let mut units = [0u16; 2];
            pending.extend_from_slice(c.encode_utf16(&mut units));
        }
    }
    flush(&mut pending, &mut out);
    out
}
pub(crate) fn resolve_in(names: &[Name], provider: Provider, folder: Folder) -> Result<String> {
    // All Mail is every mailbox at once, not a server folder.
    ensure!(folder != Folder::All, t!("sync-imap-all-mail-is-not-a-folder"));
    if folder == Folder::Inbox {
        return Ok("INBOX".into());
    }
    let special = match folder {
        Folder::Sent => "\\Sent",
        Folder::Drafts => "\\Drafts",
        Folder::Trash => "\\Trash",
        Folder::Junk => "\\Junk",
        Folder::Archive => {
            if provider == Provider::Gmail {
                "\\All"
            } else {
                "\\Archive"
            }
        }
        _ => "",
    };
    if !special.is_empty()
        && let Some(name) = names
            .iter()
            .find(|n| n.has(special.trim_start_matches('\\')))
    {
        return Ok(name.name.clone());
    }
    let candidates: &[&str] = match folder {
        Folder::Sent => &["[Gmail]/Sent Mail", "Sent", "Sent Items", "INBOX.Sent"],
        Folder::Drafts => &["[Gmail]/Drafts", "Drafts", "INBOX.Drafts"],
        Folder::Trash => &[
            "[Gmail]/Trash",
            "Trash",
            "Deleted Items",
            "Deleted",
            "INBOX.Trash",
        ],
        Folder::Junk => &["[Gmail]/Spam", "Junk", "Junk Email", "Spam", "INBOX.Junk"],
        Folder::Archive => &["[Gmail]/All Mail", "Archive", "Archives", "INBOX.Archive"],
        _ => &["INBOX"],
    };
    for c in candidates {
        if let Some(n) = names.iter().find(|n| n.name.eq_ignore_ascii_case(c)) {
            return Ok(n.name.clone());
        }
    }
    bail!(t!("sync-imap-the-server-has-no-folder", label = folder.label()))
}

fn starttls(socket: &mut Wire) -> Result<()> {
    use std::io::{BufRead, BufReader, Read, Write};
    let mut reader = BufReader::new(socket);
    let line = |reader: &mut BufReader<&mut Wire>| -> Result<String> {
        let mut line = String::new();
        reader.take(8193).read_line(&mut line)?;
        ensure!(
            line.len() <= 8192 && line.ends_with("\r\n"),
            t!("sync-imap-invalid-imap-starttls-response")
        );
        Ok(line)
    };
    let greeting = line(&mut reader)?;
    ensure!(
        greeting.starts_with("* OK ") || greeting == "* OK\r\n",
        t!("sync-imap-imap-server-rejected-connection")
    );
    reader.get_mut().write_all(b"p1 STARTTLS\r\n")?;
    reader.get_mut().flush()?;
    loop {
        let response = line(&mut reader)?;
        if response.starts_with("p1 ") {
            ensure!(
                response.starts_with("p1 OK ") || response == "p1 OK\r\n",
                t!("sync-imap-imap-starttls-was-rejected-credentials-were")
            );
            ensure!(
                reader.buffer().is_empty(),
                t!("sync-imap-unexpected-data-following-starttls")
            );
            return Ok(());
        }
        ensure!(
            response.starts_with("* ") && !response.starts_with("* BYE"),
            t!("sync-imap-invalid-imap-starttls-response")
        );
    }
}

/// Header fields the message list shows. Full headers carry Received, DKIM
/// and ARC chains that are often several times larger, and are only needed
/// once a message is opened (its whole source is downloaded then). Reply-To
/// and Cc are small and let the list be searched by them (`reply-to:`);
/// References and In-Reply-To join conversations before bodies download,
/// and Disposition-Notification-To says the sender asks for a read receipt.
/// Auto-Submitted, X-Autoreply, X-Autorespond and Precedence tell automatic
/// answers from people's (a follow-up reminder waits on a person's).
pub(crate) const LIST_HEADERS: &str =
    "BODY.PEEK[HEADER.FIELDS (FROM REPLY-TO TO CC SUBJECT DATE MESSAGE-ID REFERENCES IN-REPLY-TO CONTENT-TYPE LIST-UNSUBSCRIBE LIST-UNSUBSCRIBE-POST DISPOSITION-NOTIFICATION-TO LIST-ID LIST-HELP LIST-SUBSCRIBE LIST-POST LIST-OWNER LIST-ARCHIVE AUTO-SUBMITTED X-AUTOREPLY X-AUTORESPOND PRECEDENCE)]";

/// Extensions beyond IMAP4rev1 that the app uses where a server has them.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) struct Extensions {
    /// RFC 7162: per-message change counters (MODSEQ) and CHANGEDSINCE.
    pub(crate) condstore: bool,
    /// Gmail's X-GM-EXT-1, including permanent message ids and labels.
    pub(crate) gmail: bool,
    /// RFC 6851: atomic moves (UID MOVE).
    pub(crate) moves: bool,
    /// RFC 4315: UID EXPUNGE, removing only the messages named.
    pub(crate) uidplus: bool,
    /// RFC 2177: the server tells the session about new mail (IDLE).
    pub(crate) idle: bool,
    /// RFC 2342: where personal folders go (NAMESPACE).
    pub(crate) namespace: bool,
    /// RFC 9208 (2087): storage limits (GETQUOTAROOT).
    pub(crate) quota: bool,
    /// RFC 4314 (2086): access rights (MYRIGHTS).
    pub(crate) acl: bool,
    /// RFC 6154: standard folders marked by role in LIST.
    pub(crate) special_use: bool,
    /// RFC 7889: the largest message the server accepts (APPENDLIMIT).
    pub(crate) append_limit: Option<u64>,
    /// RFC 7889 §3: APPENDLIMIT listed without a number: each mailbox says
    /// its own, in STATUS.
    pub(crate) append_limit_status: bool,
    /// RFC 7162: removed UIDs reported on SELECT (VANISHED), QRESYNC.
    pub(crate) qresync: bool,
    /// RFC 4731: compact search results (ESEARCH, `RETURN (ALL)`).
    pub(crate) esearch: bool,
    /// RFC 5256: server-side ordering (SORT) and threads (THREAD=REFERENCES).
    pub(crate) sort: bool,
    pub(crate) thread: bool,
    /// RFC 6855: UTF-8 mailbox names and headers (UTF8=ACCEPT).
    pub(crate) utf8_accept: bool,
    /// RFC 5161: ENABLE, needed for QRESYNC and UTF8=ACCEPT.
    pub(crate) enable: bool,
    /// RFC 5465: changes in every mailbox over one connection (NOTIFY).
    pub(crate) notify: bool,
    /// RFC 5464: annotations on mailboxes and the server (METADATA).
    pub(crate) metadata: bool,
    /// RFC 8474: permanent message and thread ids (OBJECTID).
    pub(crate) objectid: bool,
    /// RFC 8970: a short preview of each message (PREVIEW).
    pub(crate) preview: bool,
    /// RFC 8514: when a message was saved in its mailbox (SAVEDATE).
    pub(crate) savedate: bool,
    /// RFC 3516: parts decoded by the server (BINARY).
    pub(crate) binary: bool,
    /// RFC 7888: literals that need no go-ahead (LITERAL+ or LITERAL-).
    pub(crate) literal_plus: bool,
    /// Only LITERAL- (RFC 7888 §5, and IMAP4rev2's base): such literals
    /// may be at most 4096 bytes.
    pub(crate) literal_minus: bool,
    /// RFC 6855 §7: the server takes only UTF-8 (UTF8=ONLY).
    pub(crate) utf8_only: bool,
    /// RFC 5464: server annotations (METADATA-SERVER), which needn't come
    /// with mailbox ones (`metadata`).
    pub(crate) metadata_server: bool,
    /// RFC 5258: LIST with selection and RETURN options (LIST-EXTENDED).
    pub(crate) list_extended: bool,
    /// RFC 9051: the server speaks only IMAP4rev2, whose base protocol has
    /// MOVE, UIDPLUS, ESEARCH, NAMESPACE, SPECIAL-USE, LIST-STATUS… without
    /// listing them (they are set here too), and answers SEARCH with
    /// ESEARCH.
    pub(crate) rev2: bool,
    /// RFC 5819: folder counts in the listing (LIST … RETURN (STATUS)).
    pub(crate) list_status: bool,
    /// RFC 9394: results a page at a time (PARTIAL).
    pub(crate) partial: bool,
    /// RFC 9586: messages named by UID alone, once enabled (UIDONLY).
    pub(crate) uidonly: bool,
    /// RFC 3691: leaving a mailbox without expunging it (UNSELECT).
    pub(crate) unselect: bool,
    /// RFC 8508: a message replaced by a new version in one step (REPLACE).
    pub(crate) replace: bool,
    /// RFC 3502: several messages in one APPEND (MULTIAPPEND).
    pub(crate) multiappend: bool,
    /// RFC 4469: a message put together from parts of others (CATENATE).
    pub(crate) catenate: bool,
    /// RFC 4467: URLs that let another server read a message (URLAUTH).
    pub(crate) urlauth: bool,
    /// RFC 6154: making a folder for a role (CREATE … (USE (\\Sent))).
    pub(crate) create_special_use: bool,
    /// RFC 8438: mailbox sizes in STATUS (STATUS=SIZE).
    pub(crate) status_size: bool,
    /// RFC 5182: a search's result kept for the next command ($).
    pub(crate) searchres: bool,
    /// RFC 7889's APPENDLIMIT and others aside: Gmail's own search language
    /// (X-GM-RAW), from X-GM-EXT-1.
    pub(crate) gmail_raw: bool,
    /// The server lists IMAP4rev2 beside IMAP4rev1: a session may ENABLE
    /// rev2 (RFC 9051 §6.3.1), and then has its folded-in extensions.
    pub(crate) offers_rev2: bool,
    /// RFC 5032: YOUNGER and OLDER search keys (WITHIN).
    pub(crate) within: bool,
    /// RFC 6203: approximate matching (SEARCH=FUZZY).
    pub(crate) fuzzy: bool,
    /// RFC 5267: SORT with ESEARCH's RETURN (ESORT), so a sorted search can
    /// ask for one page (PARTIAL) and a count.
    pub(crate) esort: bool,
    /// RFC 7377: one ESEARCH across several mailboxes (MULTISEARCH).
    pub(crate) multisearch: bool,
    /// RFC 9585: progress reports for long commands (INPROGRESS), kept
    /// alive rather than timed out.
    pub(crate) inprogress: bool,
    /// RFC 9698: the server says which JMAP server has the same mail
    /// (JMAPACCESS).
    pub(crate) jmapaccess: bool,
}
/// Whether the IMAP parser reads STATUS=SIZE replies (Picacho-Patches'
/// imap-proto 0007). Without it, such a reply ends the session in a way
/// the imap crate can't recover from, so the size isn't asked.
pub(crate) fn reads_status_size() -> bool {
    matches!(
        imap_proto::parse_response(b"* STATUS INBOX (SIZE 1)\r\n"),
        Ok((_, imap_proto::Response::MailboxData(_)))
    )
}
/// Whether the IMAP parser reads APPENDLIMIT in STATUS replies (RFC 7889
/// §4; docs/imap-proto-status-appendlimit.patch). Without it such a reply
/// ends the session, so a mailbox's own limit isn't asked.
pub(crate) fn reads_status_appendlimit() -> bool {
    matches!(
        imap_proto::parse_response(b"* STATUS INBOX (APPENDLIMIT 1)\r\n"),
        Ok((_, imap_proto::Response::MailboxData(_)))
    )
}
/// APPENDLIMIT in a STATUS reply: `* STATUS "Sent" (APPENDLIMIT 1048576)`.
/// `Some(None)` where it says NIL (no limit there), `None` where it
/// doesn't say.
pub(crate) fn status_append_limit(heard: &[u8]) -> Option<Option<u64>> {
    let text = String::from_utf8_lossy(heard);
    text.lines().find_map(|line| {
        let rest = line.strip_prefix("* ")?;
        if !rest.get(..7)?.eq_ignore_ascii_case("STATUS ") {
            return None;
        }
        // The list is the line's last parenthesized group.
        let open = rest.rfind('(')?;
        let list = rest[open + 1..].trim_end().strip_suffix(')')?;
        let words: Vec<&str> = list.split_ascii_whitespace().collect();
        let value = words
            .chunks(2)
            .find(|c| c.len() == 2 && c[0].eq_ignore_ascii_case("APPENDLIMIT"))?[1];
        if value.eq_ignore_ascii_case("NIL") {
            Some(None)
        } else {
            value.parse().ok().map(Some)
        }
    })
}
/// Whether the IMAP parser keeps GENURLAUTH replies (imap-proto 0007).
pub(crate) fn reads_urlauth() -> bool {
    matches!(
        imap_proto::parse_response(b"* GENURLAUTH \"imap://a@b/c;urlauth=submit+a:internal:0\"\r\n"),
        Ok((_, imap_proto::Response::Other(_)))
    )
}
pub(crate) fn extensions(session: &mut ImapSession) -> Result<Extensions> {
    let caps = session.capabilities()?;
    let atoms: Vec<&str> = caps
        .iter()
        .filter_map(|c| match c {
            imap_proto::Capability::Atom(atom) => Some(*atom),
            _ => None,
        })
        .collect();
    let with = |prefix: &str| {
        atoms.iter().find_map(|a| {
            a.get(..prefix.len())
                .filter(|p| p.eq_ignore_ascii_case(prefix))
                .map(|_| &a[prefix.len()..])
        })
    };
    let append_limit = with("APPENDLIMIT=").and_then(|n| n.parse::<u64>().ok());
    // A server that speaks only IMAP4rev2 runs its sessions as rev2 from
    // the start, with its folded-in extensions. One offering IMAP4rev1 too
    // starts rev1, with what it lists, until ENABLE IMAP4rev2 (`enable`,
    // then `Extensions::as_rev2`).
    let rev2 = caps.has_str("IMAP4rev2") && !caps.has_str("IMAP4rev1");
    let offers_rev2 = caps.has_str("IMAP4rev2") && caps.has_str("IMAP4rev1");
    Ok(Extensions {
        condstore: caps.has_str("CONDSTORE"),
        gmail: caps.has_str("X-GM-EXT-1"),
        moves: rev2 || caps.has_str("MOVE"),
        uidplus: rev2 || caps.has_str("UIDPLUS"),
        idle: rev2 || caps.has_str("IDLE"),
        namespace: rev2 || caps.has_str("NAMESPACE"),
        quota: caps.has_str("QUOTA") || with("QUOTA=").is_some(),
        acl: caps.has_str("ACL"),
        special_use: rev2 || caps.has_str("SPECIAL-USE"),
        append_limit,
        append_limit_status: atoms.iter().any(|a| a.eq_ignore_ascii_case("APPENDLIMIT")),
        qresync: caps.has_str("QRESYNC"),
        esearch: rev2 || caps.has_str("ESEARCH"),
        sort: caps.has_str("SORT"),
        thread: caps.has_str("THREAD=REFERENCES"),
        utf8_accept: caps.has_str("UTF8=ACCEPT") || caps.has_str("UTF8=ONLY"),
        enable: rev2 || caps.has_str("ENABLE"),
        notify: caps.has_str("NOTIFY"),
        metadata: caps.has_str("METADATA"),
        // METADATA has the server's annotations too (RFC 5464 §1).
        metadata_server: caps.has_str("METADATA") || caps.has_str("METADATA-SERVER"),
        list_extended: rev2 || caps.has_str("LIST-EXTENDED"),
        utf8_only: caps.has_str("UTF8=ONLY"),
        literal_minus: !caps.has_str("LITERAL+")
            && (rev2 || caps.has_str("LITERAL-")),
        objectid: caps.has_str("OBJECTID"),
        preview: caps.has_str("PREVIEW"),
        savedate: caps.has_str("SAVEDATE"),
        binary: rev2 || caps.has_str("BINARY"),
        literal_plus: rev2 || caps.has_str("LITERAL+") || caps.has_str("LITERAL-"),
        rev2,
        list_status: rev2 || caps.has_str("LIST-STATUS"),
        unselect: rev2 || caps.has_str("UNSELECT"),
        replace: caps.has_str("REPLACE"),
        multiappend: caps.has_str("MULTIAPPEND"),
        catenate: caps.has_str("CATENATE"),
        urlauth: caps.has_str("URLAUTH"),
        create_special_use: caps.has_str("CREATE-SPECIAL-USE"),
        status_size: rev2 || caps.has_str("STATUS=SIZE"),
        searchres: rev2 || caps.has_str("SEARCHRES"),
        gmail_raw: caps.has_str("X-GM-EXT-1"),
        partial: caps.has_str("PARTIAL"),
        uidonly: caps.has_str("UIDONLY"),
        offers_rev2,
        within: caps.has_str("WITHIN"),
        fuzzy: caps.has_str("SEARCH=FUZZY"),
        esort: caps.has_str("ESORT"),
        multisearch: caps.has_str("MULTISEARCH"),
        inprogress: caps.has_str("INPROGRESS"),
        jmapaccess: caps.has_str("JMAPACCESS"),
    })
}
impl Extensions {
    /// What a session has once ENABLE IMAP4rev2 succeeded: rev2's base
    /// protocol folds these in (RFC 9051 Appendix E).
    pub(crate) fn as_rev2(mut self) -> Self {
        self.rev2 = true;
        self.moves = true;
        self.uidplus = true;
        self.idle = true;
        self.namespace = true;
        self.special_use = true;
        self.esearch = true;
        self.enable = true;
        self.binary = true;
        // rev2 has LITERAL- (RFC 9051 §4.3), not unbounded LITERAL+.
        if !self.literal_plus {
            self.literal_minus = true;
        }
        self.literal_plus = true;
        self.list_extended = true;
        self.list_status = true;
        self.unselect = true;
        self.status_size = true;
        self.searchres = true;
        self
    }
}

/// The untagged lines of an extension's reply that start with `name`, as
/// text after it (NAMESPACE, QUOTA…; see the vendored parser's `resp_other`).
pub(crate) fn other_lines<'a>(data: &'a [u8], name: &str) -> Result<Vec<&'a str>> {
    let mut out = Vec::new();
    for response in responses(data)? {
        match response {
            imap_proto::Response::Other(line) => out.extend(
                line.get(..name.len())
                    .filter(|n| n.eq_ignore_ascii_case(name))
                    .map(|_| line[name.len()..].trim_start()),
            ),
            // A reply of this name the stream couldn't make readable (a
            // literal with a line break; see `stream::Framer`).
            imap_proto::Response::Data {
                status: imap_proto::Status::No,
                information: Some(text),
                ..
            } if unreadable_reply(text).is_some_and(|n| n.eq_ignore_ascii_case(name)) => {
                bail!("{}", text.split_once("] ").map_or(text, |(_, t)| t))
            }
            _ => {}
        }
    }
    Ok(out)
}
/// The reply's name in a `* NO [PICACHO-UNREADABLE name] …` line.
fn unreadable_reply(information: &str) -> Option<&str> {
    let rest = information.strip_prefix('[')?.strip_prefix(super::stream::UNREADABLE)?;
    rest.strip_prefix(' ')?.split(']').next()
}
/// Words, quoted strings, NIL and parentheses in an extension's reply.
#[derive(Debug, PartialEq)]
pub(crate) enum Token {
    Open,
    Close,
    Nil,
    Text(String),
}
pub(crate) fn tokens(line: &str) -> Vec<Token> {
    let mut out = Vec::new();
    let mut chars = line.chars().peekable();
    while let Some(&c) = chars.peek() {
        match c {
            ' ' => {
                chars.next();
            }
            '(' => {
                chars.next();
                out.push(Token::Open);
            }
            ')' => {
                chars.next();
                out.push(Token::Close);
            }
            '"' => {
                chars.next();
                let mut text = String::new();
                while let Some(c) = chars.next() {
                    match c {
                        '\\' => text.extend(chars.next()),
                        '"' => break,
                        c => text.push(c),
                    }
                }
                out.push(Token::Text(text));
            }
            // A literal (`{n}` then CRLF then n bytes; RFC 9051 §4.3), as
            // the reply's lines keep it: its bytes are the string.
            '{' => {
                let mut digits = String::new();
                let mut probe = chars.clone();
                probe.next();
                while let Some(&d) = probe.peek() {
                    if d.is_ascii_digit() || d == '+' {
                        digits.push(d);
                        probe.next();
                    } else {
                        break;
                    }
                }
                let n = digits.trim_end_matches('+').parse::<usize>().ok();
                if probe.next() == Some('}')
                    && let Some(n) = n
                {
                    // The line break after it, then the literal's bytes.
                    if probe.peek() == Some(&'\r') {
                        probe.next();
                    }
                    if probe.peek() == Some(&'\n') {
                        probe.next();
                    }
                    let mut text = String::new();
                    let mut bytes = 0;
                    while bytes < n {
                        let Some(c) = probe.next() else { break };
                        bytes += c.len_utf8();
                        text.push(c);
                    }
                    chars = probe;
                    out.push(Token::Text(text));
                } else {
                    let mut word = String::new();
                    while let Some(&c) = chars.peek() {
                        if matches!(c, ' ' | '(' | ')') {
                            break;
                        }
                        word.push(c);
                        chars.next();
                    }
                    out.push(Token::Text(word));
                }
            }
            _ => {
                let mut word = String::new();
                while let Some(&c) = chars.peek() {
                    if matches!(c, ' ' | '(' | ')') {
                        break;
                    }
                    word.push(c);
                    chars.next();
                }
                out.push(if word.eq_ignore_ascii_case("NIL") {
                    Token::Nil
                } else {
                    Token::Text(word)
                });
            }
        }
    }
    out
}
/// One namespace from a NAMESPACE reply (RFC 2342 §5): where its
/// mailboxes start, and its own hierarchy delimiter (NIL for a flat one).
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) struct Namespace {
    pub(crate) prefix: String,
    pub(crate) delimiter: Option<String>,
}
/// A NAMESPACE reply's three groups: personal, other users', shared.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) struct Namespaces {
    pub(crate) personal: Vec<Namespace>,
    pub(crate) other_users: Vec<Namespace>,
    pub(crate) shared: Vec<Namespace>,
}
impl Namespaces {
    /// Where new folders go: the first personal namespace's prefix (RFC
    /// 2342 §5: the first is the default), if the server says.
    pub(crate) fn default_prefix(&self) -> Option<String> {
        self.personal.first().map(|n| n.prefix.clone())
    }
    /// The prefixes listed apart from the rest: personal namespaces after
    /// the first, other users' and shared ones.
    pub(crate) fn listed_apart(&self) -> Vec<String> {
        self.personal
            .iter()
            .skip(1)
            .chain(&self.other_users)
            .chain(&self.shared)
            .map(|n| n.prefix.clone())
            .collect()
    }
}
/// A NAMESPACE reply: `(("" "/")("#mh/" "/")) (("~" "/")) NIL`. Each group
/// is NIL or a list of (prefix delimiter extension…).
fn parse_namespaces(line: &str) -> Namespaces {
    let tokens = tokens(line);
    let mut groups: Vec<Vec<Namespace>> = Vec::new();
    let mut i = 0;
    while i < tokens.len() && groups.len() < 3 {
        match &tokens[i] {
            Token::Nil => {
                groups.push(Vec::new());
                i += 1;
            }
            Token::Open => {
                let mut depth = 0;
                let mut group = Vec::new();
                while i < tokens.len() {
                    match &tokens[i] {
                        Token::Open => {
                            depth += 1;
                            if depth == 2
                                && let Some(Token::Text(prefix)) = tokens.get(i + 1)
                            {
                                let delimiter = match tokens.get(i + 2) {
                                    Some(Token::Text(d)) => Some(d.clone()),
                                    _ => None,
                                };
                                group.push(Namespace {
                                    prefix: prefix.clone(),
                                    delimiter,
                                });
                            }
                        }
                        Token::Close => {
                            depth -= 1;
                            if depth == 0 {
                                i += 1;
                                break;
                            }
                        }
                        _ => {}
                    }
                    i += 1;
                }
                groups.push(group);
            }
            _ => i += 1,
        }
    }
    let mut groups = groups.into_iter();
    Namespaces {
        personal: groups.next().unwrap_or_default(),
        other_users: groups.next().unwrap_or_default(),
        shared: groups.next().unwrap_or_default(),
    }
}
/// The server's namespaces (NAMESPACE, RFC 2342).
pub(crate) fn namespaces(session: &mut ImapSession) -> Result<Namespaces> {
    let data = session.run_command_and_read_response("NAMESPACE")?;
    let lines = other_lines(&data, "NAMESPACE")?;
    Ok(lines.first().map(|line| parse_namespaces(line)).unwrap_or_default())
}
/// How much of a mailbox's storage is used and allowed, in KiB.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct Quota {
    pub used_kib: u64,
    pub limit_kib: u64,
    /// Messages kept and allowed (RFC 9208 §5.2's MESSAGE), where the
    /// server limits their number.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub messages: Option<(u64, u64)>,
    /// Storage that deleted mail still takes and allows, in KiB (RFC 9208
    /// §5.5's DELETED-STORAGE): what emptying deleted mail would free.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub deleted_kib: Option<(u64, u64)>,
}
impl Quota {
    /// How full it is, 0 to 1 and more: the fuller of storage and messages.
    pub fn share(&self) -> f64 {
        let storage = self.used_kib as f64 / self.limit_kib.max(1) as f64;
        let messages = self.messages.map_or(0., |(used, limit)| used as f64 / limit.max(1) as f64);
        if self.limit_kib == 0 { messages } else { storage.max(messages) }
    }
}
/// A QUOTA reply's resources (RFC 9208 §5): `"" (STORAGE 10 512 MESSAGE
/// 4 1000 DELETED-STORAGE 2 512)`. STORAGE, MESSAGE and DELETED-STORAGE
/// are kept; others (MAILBOX, ANNOTATION-STORAGE…) aren't about mail.
fn storage_quota(line: &str) -> Option<Quota> {
    let tokens = tokens(line);
    let start = tokens.iter().position(|t| *t == Token::Open)?;
    let words: Vec<&str> = tokens[start + 1..]
        .iter()
        .take_while(|t| **t != Token::Close)
        .filter_map(|t| match t {
            Token::Text(w) => Some(w.as_str()),
            _ => None,
        })
        .collect();
    let mut quota = Quota::default();
    let mut any = false;
    for c in words.chunks(3) {
        let [resource, used, limit] = c else { continue };
        let (Ok(used), Ok(limit)) = (used.parse::<u64>(), limit.parse::<u64>()) else {
            continue;
        };
        match resource.to_ascii_uppercase().as_str() {
            "STORAGE" => (quota.used_kib, quota.limit_kib) = (used, limit),
            "MESSAGE" => quota.messages = Some((used, limit)),
            "DELETED-STORAGE" => quota.deleted_kib = Some((used, limit)),
            _ => continue,
        }
        any = true;
    }
    any.then_some(quota)
}
/// The account's storage quota, if the server limits it. The inbox's
/// quota roots (GETQUOTAROOT) come first; other roots whose STORAGE the
/// server reports for `mailboxes` (a separate archive's limit, say) count
/// too, and the fullest is shown, since that is the one about to refuse
/// mail.
/// `mailboxes` are quoted as the session takes them.
pub(crate) fn quota_of(session: &mut ImapSession, mailboxes: &[String]) -> Result<Option<Quota>> {
    let data = session.run_command_and_read_response("GETQUOTAROOT INBOX")?;
    let mut found: Vec<Quota> = quotas_in(&data)?;
    for mailbox in mailboxes {
        match session.run_command_and_read_response(format!("GETQUOTAROOT {mailbox}")) {
            Ok(data) => found.extend(quotas_in(&data)?),
            // A folder without quotas of its own, or not allowed.
            Err(imap::error::Error::No(_) | imap::error::Error::Bad(_)) => {}
            Err(e) => return Err(e.into()),
        }
    }
    found.dedup();
    Ok(found.into_iter().max_by(|a, b| a.share().total_cmp(&b.share())))
}
fn quotas_in(data: &[u8]) -> Result<Vec<Quota>> {
    Ok(other_lines(data, "QUOTA")?
        .into_iter()
        // QUOTAROOT lines start with "QUOTA" too; they have no list.
        .filter(|line| !line.to_ascii_uppercase().starts_with("ROOT"))
        .filter_map(storage_quota)
        .collect())
}
/// Where the same mail is over JMAP (GETJMAPACCESS, RFC 9698): the
/// session URL, if the server says.
pub(crate) fn jmap_access(session: &mut ImapSession) -> Result<Option<String>> {
    let data = match session.run_command_and_read_response("GETJMAPACCESS") {
        Ok(data) => data,
        Err(imap::error::Error::No(_) | imap::error::Error::Bad(_)) => return Ok(None),
        Err(e) => return Err(e.into()),
    };
    Ok(other_lines(&data, "JMAPACCESS")?
        .into_iter()
        .find_map(|line| match tokens(line).first() {
            Some(Token::Text(url)) if url.starts_with("https://") => Some(url.clone()),
            _ => None,
        }))
}
/// What this sign-in may do in a mailbox (MYRIGHTS), as RFC 4314 letters.
pub(crate) fn my_rights(session: &mut ImapSession, mailbox: &str) -> Result<Option<String>> {
    let data = match session.run_command_and_read_response(format!("MYRIGHTS {}", quote(mailbox)?))
    {
        Ok(data) => data,
        // Not every mailbox answers (shared or virtual ones); no answer is
        // no restriction known.
        Err(imap::error::Error::No(_) | imap::error::Error::Bad(_)) => return Ok(None),
        Err(e) => return Err(e.into()),
    };
    Ok(other_lines(&data, "MYRIGHTS")?
        .first()
        .and_then(|line| match tokens(line).as_slice() {
            [_, Token::Text(rights)] => Some(rights.clone()),
            _ => None,
        }))
}
/// Who may do what in a mailbox (GETACL, RFC 4314 §3.3): each identifier
/// ("anyone", a user, or one negated with "-") with its rights' letters.
pub(crate) fn get_acl(session: &mut ImapSession, mailbox: &str) -> Result<Vec<(String, String)>> {
    let data = session.run_command_and_read_response(format!("GETACL {}", quote(mailbox)?))?;
    Ok(other_lines(&data, "ACL")?
        .into_iter()
        .flat_map(|line| acl_entries(line))
        .collect())
}
/// `"INBOX" Fred rwipslxetad "-Bob" lr`: the mailbox, then pairs.
fn acl_entries(line: &str) -> Vec<(String, String)> {
    let words: Vec<String> = tokens(line)
        .into_iter()
        .filter_map(|t| match t {
            Token::Text(w) => Some(w),
            _ => None,
        })
        .collect();
    words
        .get(1..)
        .unwrap_or_default()
        .chunks(2)
        .filter_map(|c| match c {
            [who, rights] => Some((who.clone(), rights.clone())),
            _ => None,
        })
        .collect()
}
/// Gives `identifier` `rights` in a mailbox (SETACL, RFC 4314 §3.1):
/// letters to set, or with a leading `+` or `-`, to add or take away.
pub(crate) fn set_acl(session: &mut ImapSession, mailbox: &str, identifier: &str, rights: &str) -> Result<()> {
    ensure!(
        rights
            .trim_start_matches(['+', '-'])
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit()),
        t!("sync-imap-rights-are-written-as-letters-rfc")
    );
    session.run_command_and_check_ok(format!(
        "SETACL {} {} {}",
        quote(mailbox)?,
        quote(identifier)?,
        quote(rights)?
    ))?;
    Ok(())
}
/// Takes `identifier`'s entry out of a mailbox's ACL (DELETEACL, RFC 4314
/// §3.2).
pub(crate) fn delete_acl(session: &mut ImapSession, mailbox: &str, identifier: &str) -> Result<()> {
    session.run_command_and_check_ok(format!("DELETEACL {} {}", quote(mailbox)?, quote(identifier)?))?;
    Ok(())
}
/// The rights `identifier` may be given in a mailbox (LISTRIGHTS, RFC
/// 4314 §3.4): those it always has, then the groups of letters that can
/// be granted (each group only together).
pub(crate) fn list_rights(session: &mut ImapSession, mailbox: &str, identifier: &str) -> Result<Option<(String, Vec<String>)>> {
    let data = session.run_command_and_read_response(format!(
        "LISTRIGHTS {} {}",
        quote(mailbox)?,
        quote(identifier)?
    ))?;
    Ok(other_lines(&data, "LISTRIGHTS")?.first().and_then(|line| listed_rights(line)))
}
/// `"~/Mail/saved" smith la r swicdkxte`: mailbox, identifier, required
/// rights, then each optional group.
fn listed_rights(line: &str) -> Option<(String, Vec<String>)> {
    let words: Vec<String> = tokens(line)
        .into_iter()
        .filter_map(|t| match t {
            Token::Text(w) => Some(w),
            Token::Nil => Some(String::new()),
            _ => None,
        })
        .collect();
    let required = words.get(2)?.clone();
    Some((required, words[3..].to_vec()))
}
/// Whether `rights` (from MYRIGHTS) lacks one of `needed`. RFC 2086's
/// older letters count too: c for creating (k), d for deleting (x, t, e).
pub(crate) fn lacks_rights(rights: &str, needed: &str) -> Option<char> {
    needed.chars().find(|r| {
        let older = match r {
            'k' => Some('c'),
            'x' | 't' | 'e' => Some('d'),
            _ => None,
        };
        !rights.contains(*r) && !older.is_some_and(|o| rights.contains(o))
    })
}
/// Keywords that mark messages for mail apps and servers, not labels a
/// person set; these aren't shown.
const SYSTEM_KEYWORDS: [&str; 16] = [
    "$Forwarded",
    "$MDNSent",
    "$Junk",
    "$NotJunk",
    "Junk",
    "NonJunk",
    "NotJunk",
    "$Phishing",
    "$NotPhishing",
    "$SubmitPending",
    "$Submitted",
    "$HasAttachment",
    "$HasNoAttachment",
    "$AutoJunk",
    "$AutoNotJunk",
    "$Important",
];
/// Whether a JMAP keyword is a label a person set: not IMAP's system flags
/// (`$seen`, `$flagged`, `$answered`, `$draft`, which JMAP spells as
/// keywords) nor `SYSTEM_KEYWORDS`.
pub(crate) fn label_keyword(k: &str) -> bool {
    !["$seen", "$flagged", "$answered", "$draft", "$recent"]
        .iter()
        .chain(SYSTEM_KEYWORDS.iter())
        .any(|s| s.eq_ignore_ascii_case(k))
}
/// A label as an IMAP keyword: an atom, which can't hold spaces or IMAP's
/// special characters.
pub(crate) fn keyword(label: &str) -> Result<String> {
    let label = label.trim();
    ensure!(!label.is_empty(), t!("sync-imap-enter-a-name-for-the-label"));
    ensure!(
        label.bytes().all(|b| b > b' '
            && b < 0x7f
            && !matches!(b, b'(' | b')' | b'{' | b'}' | b'%' | b'*' | b'"' | b'\\' | b']')),
        t!("sync-imap-labels-on-this-server-cant-contain", suggestion = label
            .chars()
            .map(|c| if c.is_ascii_alphanumeric() || "-_.$".contains(c) {
                c
            } else {
                '_'
            })
            .collect::<String>())
    );
    ensure!(
        !SYSTEM_KEYWORDS
            .iter()
            .any(|k| k.eq_ignore_ascii_case(label)),
        t!("sync-imap-is-used-by-mail-apps-themselves", label = label)
    );
    Ok(label.into())
}
/// A label for Gmail's X-GM-LABELS, as Gmail names it (modified UTF-7,
/// see `encode_name`), quoted.
pub(crate) fn gmail_label(label: &str) -> Result<String> {
    let label = label.trim();
    ensure!(!label.is_empty(), t!("sync-imap-enter-a-name-for-the-label"));
    ensure!(
        !label.starts_with('\\'),
        t!("sync-imap-is-one-of-gmails-own-labels", label = decode_name(label))
    );
    quote(label)
}

/// What SELECT reported about a mailbox.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) struct Selected {
    pub(crate) name: String,
    pub(crate) exists: u32,
    pub(crate) validity: u32,
    pub(crate) uid_next: Option<u32>,
    /// HIGHESTMODSEQ, when the server tracks changes for this mailbox.
    pub(crate) modseq: Option<u64>,
    /// Whether new keywords may be set here (PERMANENTFLAGS has \\*).
    pub(crate) keywords: bool,
    /// `[ALERT]` texts the server sent, which must be shown to the person
    /// (RFC 3501 §7.1).
    pub(crate) alerts: Vec<String>,
    /// The mailbox was opened read-only ([READ-ONLY]).
    pub(crate) read_only: bool,
    /// RFC 8474 §4.1: the mailbox's permanent id ([MAILBOXID (...)]),
    /// which a rename keeps; empty where the server has no OBJECTID.
    pub(crate) mailbox_id: String,
}

/// A mailbox name as an IMAP quoted string.
pub(crate) fn quote(name: &str) -> Result<String> {
    ensure!(
        !name.contains(['\r', '\n', '\0']),
        t!("sync-imap-invalid-mailbox-name-from-the-server")
    );
    Ok(format!(
        "\"{}\"",
        name.replace('\\', "\\\\").replace('"', "\\\"")
    ))
}

/// SELECT, asking for change tracking when the server supports it. The imap
/// crate's own SELECT discards HIGHESTMODSEQ, so this reads the response here.
pub(crate) fn select(
    session: &mut ImapSession,
    name: &str,
    condstore: bool,
    utf8: bool,
) -> Result<Selected> {
    let command = format!(
        "SELECT {}{}",
        quote(&super::imap_ext::wire_name(name, utf8))?,
        if condstore { " (CONDSTORE)" } else { "" }
    );
    let data = session.run_command_and_read_response(command)?;
    selected_from(&data, name, condstore)
}
/// What a SELECT's reply says about the mailbox `name`.
pub(crate) fn selected_from(data: &[u8], name: &str, condstore: bool) -> Result<Selected> {
    let mut selected = Selected {
        name: name.into(),
        ..Default::default()
    };
    let mut validity = None;
    for response in responses(data)? {
        use imap_proto::{MailboxDatum, Response, ResponseCode};
        match response {
            Response::Data {
                code: Some(code),
                information,
                ..
            } => match code {
                ResponseCode::Alert => {
                    selected.alerts.extend(information.map(|t| t.trim().to_owned()))
                }
                ResponseCode::ReadOnly => selected.read_only = true,
                ResponseCode::UidValidity(v) => validity = Some(v),
                ResponseCode::UidNext(n) => selected.uid_next = Some(n),
                // 0 is no mod-sequence (RFC 7162 §3.1.2.1).
                ResponseCode::HighestModSeq(m) if condstore && m > 0 => {
                    selected.modseq = Some(m)
                }
                ResponseCode::PermanentFlags(flags) => {
                    selected.keywords = flags.contains(&"\\*");
                }
                _ => {}
            },
            Response::MailboxData(MailboxDatum::Exists(n)) => selected.exists = n,
            _ => {}
        }
    }
    selected.mailbox_id = mailbox_id(data).unwrap_or_default();
    selected.validity = validity
        .filter(|v| *v > 0)
        .with_context(|| t!("sync-imap-the-server-did-not-supply-a"))?;
    // UIDNEXT 0 is not a valid UID; treat it as missing.
    selected.uid_next = selected.uid_next.filter(|n| *n > 0);
    Ok(selected)
}

/// RFC 8474 §4.1: the MAILBOXID response code a SELECT's reply carries
/// (`* OK [MAILBOXID (F2212ea87-6097-4256-9d51-71338625)] Ok`). The IMAP
/// parser passes response codes it doesn't know through as text, so it is
/// read from that text. The id is 1 to 255 characters from objectid's
/// alphabet (letters, digits, '-' and '_', §4).
pub(crate) fn mailbox_id(data: &[u8]) -> Option<String> {
    let text = String::from_utf8_lossy(data);
    text.lines().find_map(|line| {
        let upper = line.to_ascii_uppercase();
        let at = upper.find("[MAILBOXID (")? + "[MAILBOXID (".len();
        let rest = &line[at..];
        let id = &rest[..rest.find(')')?];
        (!id.is_empty()
            && id.len() <= 255
            && id.chars().all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_'))
        .then(|| id.to_owned())
    })
}

/// Whether a SELECT's tagged reply, in `heard` (all the server sent for
/// it), says the mailbox was opened read-only (RFC 9051 §6.3.2:
/// `tag OK [READ-ONLY]`). The last line is the tagged one.
pub(crate) fn opened_read_only(heard: &[u8]) -> bool {
    let text = String::from_utf8_lossy(heard);
    text.lines().rev().find(|l| !l.trim().is_empty()).is_some_and(|tagged| {
        !tagged.starts_with("* ")
            && tagged
                .split_once(' ')
                .is_some_and(|(_, rest)| rest.to_ascii_uppercase().starts_with("OK [READ-ONLY]"))
    })
}

/// One message from a UID FETCH, with only the attributes that were asked for.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) struct Row {
    pub(crate) uid: u32,
    pub(crate) flags: Option<Vec<String>>,
    pub(crate) size: Option<u32>,
    pub(crate) internal_date: Option<i64>,
    pub(crate) header: Option<Vec<u8>>,
    pub(crate) gmail_id: Option<u64>,
    pub(crate) gmail_labels: Option<Vec<String>>,
    /// The server's thread: Gmail's X-GM-THRID or OBJECTID's THREADID.
    pub(crate) thread: Option<String>,
    /// OBJECTID's EMAILID: the same message in every mailbox.
    pub(crate) email_id: Option<String>,
    /// PREVIEW's text.
    pub(crate) preview: Option<String>,
    /// SAVEDATE: when it was put in this mailbox.
    pub(crate) save_date: Option<i64>,
    /// MODSEQ, with CONDSTORE.
    pub(crate) modseq: Option<u64>,
}
impl Row {
    fn flag(&self, name: &str) -> bool {
        self.flags
            .iter()
            .flatten()
            .any(|f| f.eq_ignore_ascii_case(name))
    }
    pub(crate) fn seen(&self) -> bool {
        self.flag("\\Seen")
    }
    pub(crate) fn flagged(&self) -> bool {
        self.flag("\\Flagged")
    }
    /// Replied to (\\Answered).
    pub(crate) fn answered(&self) -> bool {
        self.flag("\\Answered")
    }
    /// Forwarded ($Forwarded, RFC 5550).
    pub(crate) fn forwarded(&self) -> bool {
        self.flag("$Forwarded")
    }
    /// A read receipt was sent or declined ($MDNSent, RFC 3503).
    pub(crate) fn mdn_sent(&self) -> bool {
        self.flag("$MDNSent")
    }
    /// The labels a person set, when this row says: Gmail's labels (where
    /// asked for, `gmail`), else the keywords among its flags.
    pub(crate) fn labels(&self, gmail: bool) -> Option<Vec<String>> {
        let mut labels: Vec<String> = if gmail {
            self.gmail_labels
                .as_ref()?
                .iter()
                .filter(|l| !l.starts_with('\\'))
                .cloned()
                .collect()
        } else {
            self.flags
                .as_ref()?
                .iter()
                .filter(|f| {
                    !f.starts_with('\\')
                        && !SYSTEM_KEYWORDS.iter().any(|k| k.eq_ignore_ascii_case(f))
                })
                .cloned()
                .collect()
        };
        labels.sort();
        labels.dedup();
        Some(labels)
    }
}
/// A quoted string's text as imap-proto leaves it: escapes still in.
pub(crate) fn unescape(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut chars = text.chars();
    while let Some(c) = chars.next() {
        if c == '\\' {
            out.extend(chars.next());
        } else {
            out.push(c);
        }
    }
    out
}

/// UID FETCH that also understands MODSEQ and Gmail's X-GM-MSGID. Rows can
/// include unsolicited updates for other messages; callers filter by UID.
pub(crate) fn uid_fetch_rows(
    session: &mut ImapSession,
    set: &str,
    items: &str,
) -> Result<Vec<Row>> {
    ensure!(
        !set.contains(['\r', '\n']) && !items.contains(['\r', '\n']),
        t!("sync-imap-invalid-imap-fetch")
    );
    let data = session.run_command_and_read_response(format!("UID FETCH {set} {items}"))?;
    rows_from(&data)
}
/// The FETCH rows in a reply (with a UID; others are skipped).
pub(crate) fn rows_from(data: &[u8]) -> Result<Vec<Row>> {
    let mut rows = Vec::new();
    for response in responses(data)? {
        let imap_proto::Response::Fetch(_, attributes) = response else {
            continue;
        };
        let mut row = Row::default();
        for attribute in attributes {
            use imap_proto::AttributeValue as A;
            match attribute {
                A::Uid(uid) => row.uid = uid,
                A::Flags(flags) => row.flags = Some(flags.iter().map(|f| (*f).into()).collect()),
                A::Rfc822Size(size) => row.size = Some(size),
                A::InternalDate(date) => row.internal_date = internal_date(date),
                A::GmailMsgId(id) => row.gmail_id = Some(id),
                A::GmailThrId(id) => row.thread = Some(format!("gm:{id}")),
                A::ThreadId(Some(id)) => row.thread = Some(format!("oid:{id}")),
                A::EmailId(id) => row.email_id = Some(id.to_owned()),
                A::Preview(Some(text)) => {
                    row.preview = Some(String::from_utf8_lossy(text).trim().to_owned())
                }
                A::SaveDate(Some(date)) => row.save_date = internal_date(date),
                A::ModSeq(m) => row.modseq = Some(m),
                A::GmailLabels(labels) => {
                    row.gmail_labels = Some(
                        labels
                            .iter()
                            .map(|l| {
                                if l.starts_with('\\') {
                                    (*l).into()
                                } else {
                                    unescape(l)
                                }
                            })
                            .collect(),
                    )
                }
                A::BodySection {
                    data: Some(data), ..
                }
                | A::Rfc822Header(Some(data)) => row.header = Some(data.to_vec()),
                _ => {}
            }
        }
        if row.uid > 0 {
            rows.push(row);
        }
    }
    Ok(rows)
}
pub(crate) fn internal_date(date: &str) -> Option<i64> {
    chrono::DateTime::parse_from_str(date.trim(), "%d-%b-%Y %H:%M:%S %z")
        .ok()
        .map(|d| d.timestamp())
}
/// Untagged responses that the imap crate has already read and validated.
pub(crate) fn responses(data: &[u8]) -> Result<Vec<imap_proto::Response<'_>>> {
    let mut rest = data;
    let mut out = Vec::new();
    while !rest.is_empty() {
        match imap_proto::parse_response(rest) {
            Ok((next, response)) => {
                out.push(response);
                rest = next;
            }
            Err(_) => bail!(t!("sync-imap-invalid-imap-response")),
        }
    }
    Ok(out)
}

/// Compact UID set for a command ("1:4,7"), from UIDs in any order.
pub(crate) fn uid_ranges(uids: &[u32]) -> String {
    let mut sorted = uids.to_vec();
    sorted.sort_unstable();
    sorted.dedup();
    let mut out = Vec::new();
    let mut i = 0;
    while i < sorted.len() {
        let start = sorted[i];
        while i + 1 < sorted.len() && sorted[i + 1] == sorted[i] + 1 {
            i += 1;
        }
        out.push(if sorted[i] == start {
            start.to_string()
        } else {
            format!("{start}:{}", sorted[i])
        });
        i += 1;
    }
    out.join(",")
}

/// The `[ALERT]` texts in what the server sent (RFC 3501 §7.1: these must
/// be shown to the person), from lines the imap crate otherwise drops.
pub(crate) fn alerts_in(heard: &[u8]) -> Vec<String> {
    String::from_utf8_lossy(heard)
        .lines()
        .filter_map(|line| {
            let at = line.to_ascii_uppercase().find("[ALERT]")?;
            let text = line[at + 7..].trim();
            (!text.is_empty()).then(|| text.to_owned())
        })
        .collect()
}
/// What an IMAP refusal's response code (RFC 5530, RFC 9051 §7.1) means,
/// for the codes a person can do something about. `None` for others.
pub(crate) fn response_code_meaning(error: &anyhow::Error) -> Option<&'static str> {
    let text = format!("{error:#}").to_ascii_uppercase();
    let code = text.split('[').nth(1)?.split([']', ' ']).next()?;
    Some(match code {
        "TOOBIG" => t!("sync-imap-the-message-is-too-large-for"),
        "ALREADYEXISTS" => t!("sync-imap-a-folder-with-that-name-already"),
        "NONEXISTENT" => t!("sync-imap-that-folder-doesnt-exist-on-the"),
        "TRYCREATE" => t!("sync-imap-the-folder-doesnt-exist-on-the"),
        "NOPERM" => t!("sync-imap-this-account-isnt-allowed-to-do"),
        "INUSE" => t!("sync-imap-someone-or-something-else-is-using"),
        "CANNOT" => t!("sync-imap-the-server-cant-do-that-its"),
        "LIMIT" => t!("sync-imap-that-goes-past-one-of-the"),
        "EXPUNGEISSUED" => t!("sync-imap-some-of-those-messages-were-deleted"),
        "CORRUPTION" => t!("sync-imap-the-server-says-that-folder-is"),
        "SERVERBUG" => t!("sync-imap-the-server-failed-try-again-later"),
        "PRIVACYREQUIRED" => t!("sync-imap-the-server-wants-an-encrypted-connection"),
        "CONTACTADMIN" => t!("sync-imap-the-server-asks-you-to-contact"),
        "HASCHILDREN" => t!("sync-imap-delete-the-folders-inside-it-first"),
        "READ-ONLY" => t!("sync-imap-that-folder-can-only-be-read"),
        "UIDNOTSTICKY" => t!("sync-imap-this-folder-cant-keep-message-numbers"),
        "BADCHARSET" => t!("sync-imap-the-server-cant-search-for-text"),
        _ => return None,
    })
}
/// Whether a refusal says the mailbox or account is full ([OVERQUOTA],
/// RFC 9208 §4.3): no waiting helps; the person must make room.
pub(crate) fn over_quota(error: &anyhow::Error) -> bool {
    format!("{error:#}").to_ascii_lowercase().contains("[overquota]")
}
/// Servers say this when an account is over its bandwidth or connection
/// limits; Gmail uses several of these. Retrying immediately makes it worse.
/// A full mailbox ([OVERQUOTA]) is not a limit on the rate: see
/// `over_quota`.
pub(crate) fn throttled(error: &anyhow::Error) -> bool {
    let text = format!("{error:#}").to_ascii_lowercase();
    if text.contains("[overquota]") {
        return false;
    }
    [
        "[throttled]",
        "[limit]",
        "bandwidth limits",
        "too many simultaneous connections",
        "account exceeded command",
        "[unavailable]",
    ]
    .iter()
    .any(|needle| text.contains(needle))
}

#[cfg(test)]
mod extension_tests {
    use super::*;
    #[test]
    fn parses_condstore_and_gmail_fetch_rows() {
        let data = b"* 3 FETCH (X-GM-MSGID 1278455344230334865 UID 77 MODSEQ (12) FLAGS (\\Seen \\Flagged) RFC822.SIZE 420 INTERNALDATE \" 7-Jul-2026 02:44:25 -0700\" BODY[HEADER.FIELDS (SUBJECT)] {15}\r\nSubject: Hi\r\n\r\n)\r\n";
        let responses = responses(data).unwrap();
        assert_eq!(responses.len(), 1);
        let imap_proto::Response::Fetch(_, attributes) = &responses[0] else {
            panic!("not a fetch")
        };
        assert!(attributes.contains(&imap_proto::AttributeValue::GmailMsgId(1278455344230334865)));
        assert!(attributes.contains(&imap_proto::AttributeValue::ModSeq(12)));
        assert_eq!(
            internal_date(" 7-Jul-2026 02:44:25 -0700"),
            Some(1783417465)
        );
    }
    #[test]
    fn only_own_leaf_folders_can_be_deleted() {
        let name = |name: &str, attributes: &[&str]| Name {
            name: name.into(),
            attributes: attributes.iter().map(|a| (*a).into()).collect(),
            delimiter: Some("/".into()),
        };
        let names = [
            name("INBOX", &[]),
            name("Sent", &["Sent"]),
            name("Receipts", &[]),
            name("Projects", &[]),
            name("Projects/2024", &[]),
            name("[Gmail]", &["NoSelect"]),
            name("[Gmail]/Starred", &[]),
        ];
        // Gmail's container and its mailboxes are never listed as folders,
        // however the server marks them.
        let listed: Vec<String> = custom_folders(&[
            name("[Gmail]", &["\\HasChildren"]),
            name("[Google Mail]/Important", &[]),
            name("Placeholder", &["\\NONEXISTENT"]),
            name("Old", &["\\noselect"]),
            name("[Gmail] Receipts", &[]),
            name("Receipts", &[]),
        ])
        .into_iter()
        .map(|f| f.name)
        .collect();
        assert_eq!(listed, ["[Gmail] Receipts", "Receipts"]);
        assert!(deletable(&names, Provider::Imap, "Receipts").is_ok());
        assert!(deletable(&names, Provider::Imap, "Projects/2024").is_ok());
        let refused = |n: &str, provider| {
            deletable(&names, provider, n).unwrap_err().to_string()
        };
        assert!(refused("INBOX", Provider::Imap).contains("standard"));
        assert!(refused("Sent", Provider::Imap).contains("standard"));
        assert!(refused("Projects", Provider::Imap).contains("folders inside"));
        assert!(refused("[Gmail]/Starred", Provider::Gmail).contains("standard"));
        assert!(refused("Gone", Provider::Imap).contains("no longer"));
    }
    #[test]
    fn folder_names_are_modified_utf7() {
        for (text, wire) in [
            ("Receipts", "Receipts"),
            ("Tom & Jerry", "Tom &- Jerry"),
            ("Café", "Caf&AOk-"),
            ("日本語", "&ZeVnLIqe-"),
            ("~peter/mail/台北/日本語", "~peter/mail/&U,BTFw-/&ZeVnLIqe-"),
        ] {
            assert_eq!(encode_name(text), wire);
            assert_eq!(decode_name(wire), text);
        }
        assert_eq!(decode_name("Broken &AOk"), "Broken &AOk");
    }
    #[test]
    fn new_and_renamed_folders_are_named_like_their_neighbours() {
        let name = |name: &str, attributes: &[&str], d: Option<&str>| Name {
            name: name.into(),
            attributes: attributes.iter().map(|a| (*a).into()).collect(),
            delimiter: d.map(Into::into),
        };
        let slash = [
            name("INBOX", &[], Some("/")),
            name("Sent", &["Sent"], Some("/")),
            name("Receipts", &[], Some("/")),
            name("Projects", &[], Some("/")),
            name("Projects/2024", &[], Some("/")),
            name("Flat", &["NoInferiors"], Some("/")),
        ];
        let new = |parent, leaf: &str| new_folder_name(&slash, Provider::Imap, parent, leaf, None);
        assert_eq!(new(None, " Travel ").unwrap(), "Travel");
        assert_eq!(new(Some("Projects"), "2025").unwrap(), "Projects/2025");
        assert_eq!(new(None, "Café").unwrap(), "Caf&AOk-");
        assert!(
            new(Some("Projects"), "2024")
                .unwrap_err()
                .to_string()
                .contains("already")
        );
        assert!(
            new(None, "sent")
                .unwrap_err()
                .to_string()
                .contains("standard")
        );
        assert!(new(None, "a/b").unwrap_err().to_string().contains("“/”"));
        assert!(new(None, "  ").unwrap_err().to_string().contains("Enter"));
        assert!(
            new(Some("Flat"), "x")
                .unwrap_err()
                .to_string()
                .contains("doesn't allow")
        );
        assert!(new(Some("Sent"), "x").is_err());
        let rename = |n, leaf: &str| renamed_folder_name(&slash, Provider::Imap, n, leaf, None);
        assert_eq!(rename("Projects/2024", "Old").unwrap(), "Projects/Old");
        assert_eq!(rename("Receipts", "Bills").unwrap(), "Bills");
        assert_eq!(rename("Receipts", "Receipts").unwrap(), "Receipts");
        assert!(
            rename("Receipts", "Projects")
                .unwrap_err()
                .to_string()
                .contains("already")
        );
        assert!(
            rename("Sent", "Posted")
                .unwrap_err()
                .to_string()
                .contains("standard")
        );
        assert_eq!(
            folder_and_inside(&slash, "Projects"),
            ["Projects", "Projects/2024"]
        );
        // Servers that keep every folder inside the inbox.
        let dotted = [
            name("INBOX", &[], Some(".")),
            name("INBOX.Sent", &["Sent"], Some(".")),
            name("INBOX.Receipts", &[], Some(".")),
        ];
        assert_eq!(
            new_folder_name(&dotted, Provider::Imap, None, "Travel", None).unwrap(),
            "INBOX.Travel"
        );
        assert!(
            new_folder_name(&dotted, Provider::Imap, None, "Trash", None)
                .unwrap_err()
                .to_string()
                .contains("standard")
        );
        assert_eq!(
            renamed_folder_name(&dotted, Provider::Imap, "INBOX.Receipts", "Bills", None).unwrap(),
            "INBOX.Bills"
        );
        // RFC 2342 §5: a namespace with its own delimiter ("." where the
        // rest has "/"): a new folder there can't hold its "." but may "/".
        let mixed = [
            name("INBOX", &[], Some("/")),
            name("Work", &[], Some("/")),
            name("#news.comp", &[], Some(".")),
        ];
        assert!(new_folder_name(&mixed, Provider::Imap, None, "a.b", Some("#news.")).is_err());
        assert_eq!(
            new_folder_name(&mixed, Provider::Imap, None, "a/b", Some("#news.")).unwrap(),
            "#news.a/b"
        );
        // Without a hierarchy, folders can't be nested.
        let flat = [name("INBOX", &[], None), name("Receipts", &[], None)];
        assert!(new_folder_name(&flat, Provider::Imap, Some("Receipts"), "x", None).is_err());
        assert_eq!(
            new_folder_name(&flat, Provider::Imap, None, "a/b", None).unwrap(),
            "a/b"
        );
    }
    #[test]
    fn extension_replies_are_read() {
        let personal = |line: &str| parse_namespaces(line).default_prefix();
        assert_eq!(personal(r#"(("INBOX." ".")) NIL NIL"#).as_deref(), Some("INBOX."));
        assert_eq!(personal(r#"(("" "/")) (("Other Users/" "/")) NIL"#).as_deref(), Some(""));
        assert_eq!(personal("NIL NIL NIL"), None);
        // RFC 2342 §5.4: several personal namespaces, each its delimiter.
        let several = parse_namespaces(r##"(("" "/")("#mh/" "/" "X-PARAM" ("FLAG1" "FLAG2"))("#news." ".")) (("~" "/")) (("#shared/" "/")("#public/" NIL))"##);
        assert_eq!(several.default_prefix().as_deref(), Some(""));
        assert_eq!(several.listed_apart(), ["#mh/", "#news.", "~", "#shared/", "#public/"]);
        assert_eq!(several.personal[2], Namespace { prefix: "#news.".into(), delimiter: Some(".".into()) });
        assert_eq!(several.shared[1].delimiter, None);
        assert_eq!(
            copy_uids(b"* OK [COPYUID 38505 304,319:320 3956:3958] Done\r\n"),
            Some((38505, vec![(304, 3956), (319, 3957), (320, 3958)]))
        );
        assert_eq!(copy_uids(b"a3 OK [COPYUID 9 1:2 5] Odd\r\n"), None);
        assert_eq!(
            append_uid(b"a4 OK [APPENDUID 38505 3955] APPEND completed\r\n"),
            Some((38505, 3955))
        );
        assert_eq!(
            parse_namespaces(r#"(("" "/")) (("Other Users/" "/")) (("Shared/" "/") ("Public/" "/"))"#).listed_apart(),
            ["Other Users/", "Shared/", "Public/"]
        );
        assert!(parse_namespaces(r#"(("INBOX." ".")) NIL NIL"#).listed_apart().is_empty());
        assert_eq!(
            storage_quota(r#""" (MESSAGE 4 1000 STORAGE 10 512)"#),
            Some(Quota {
                used_kib: 10,
                limit_kib: 512,
                messages: Some((4, 1000)),
                ..Quota::default()
            })
        );
        // RFC 9208: a limit on messages alone, and deleted mail's storage.
        let messages_only = storage_quota(r#""" (MESSAGE 990 1000)"#).unwrap();
        assert_eq!((messages_only.limit_kib, messages_only.messages), (0, Some((990, 1000))));
        assert!(messages_only.share() > 0.98);
        let deleted = storage_quota(r#""" (STORAGE 100 1000 DELETED-STORAGE 40 1000 MAILBOX 3 10)"#).unwrap();
        assert_eq!(deleted.deleted_kib, Some((40, 1000)));
        assert_eq!(storage_quota(r#""" (MAILBOX 3 10)"#), None);
        // Saved quotas from before read as they were.
        let old: Quota = serde_json::from_str(r#"{"used_kib":1,"limit_kib":2}"#).unwrap();
        assert_eq!(old, Quota { used_kib: 1, limit_kib: 2, ..Quota::default() });
        // RFC 4314 rights, and RFC 2086's older letters.
        assert_eq!(lacks_rights("lrswipkxte", "kxte"), None);
        assert_eq!(lacks_rights("lrswi", "te"), Some('t'));
        assert_eq!(lacks_rights("lrswicd", "kxte"), None);
        // RFC 4314 §3.6–3.7: GETACL's and LISTRIGHTS' replies.
        assert_eq!(
            acl_entries(r#""INBOX" Fred rwipslxetad "-Bob Smith" lr"#),
            [("Fred".to_owned(), "rwipslxetad".to_owned()), ("-Bob Smith".to_owned(), "lr".to_owned())]
        );
        assert_eq!(
            listed_rights(r#""~/Mail/saved" smith la r swicdkxte"#),
            Some(("la".to_owned(), vec!["r".to_owned(), "swicdkxte".to_owned()]))
        );
        assert_eq!(listed_rights(r#"INBOX anyone "" l r"#), Some((String::new(), vec!["l".to_owned(), "r".to_owned()])));
        // Untagged extension data reaches the client as text.
        let data = b"* NAMESPACE ((\"\" \"/\")) NIL NIL\r\n* MYRIGHTS \"INBOX\" lrswi\r\n";
        assert_eq!(other_lines(data, "MYRIGHTS").unwrap(), [r#""INBOX" lrswi"#]);
    }
    #[test]
    fn labels_are_gmail_labels_or_keywords() {
        let data = b"* 1 FETCH (UID 7 FLAGS (\\Seen $Forwarded Work) X-GM-LABELS (\\Inbox \"Tax \\\"24\\\"\" Caf&AOk-))\r\n";
        let imap_proto::Response::Fetch(_, attributes) = &responses(data).unwrap()[0] else {
            panic!("not a fetch")
        };
        assert!(
            attributes
                .iter()
                .any(|a| matches!(a, imap_proto::AttributeValue::GmailLabels(l) if l.len() == 3))
        );
        let row = Row {
            flags: Some(vec!["\\Seen".into(), "$Forwarded".into(), "Work".into()]),
            gmail_labels: Some(vec!["\\Inbox".into(), "Tax \"24\"".into()]),
            ..Row::default()
        };
        assert_eq!(row.labels(false).unwrap(), ["Work"]);
        assert_eq!(row.labels(true).unwrap(), ["Tax \"24\""]);
        assert_eq!(Row::default().labels(true), None);
        assert_eq!(keyword(" Work ").unwrap(), "Work");
        assert!(keyword("two words").is_err());
        // Each character the message names is refused.
        for refused in ["a(b", "a)b", "a{b", "a}b", "a%b", "a*b", "a\"b", "a\\b", "a]b", "café"] {
            assert!(keyword(refused).is_err(), "{refused}");
        }
        assert!(keyword("$MDNSent").is_err());
        assert_eq!(gmail_label("Caf&AOk-").unwrap(), "\"Caf&AOk-\"");
        assert!(gmail_label("\\Starred").is_err());
    }
    #[test]
    fn initial_responses_go_with_sasl_ir_or_rev2() {
        let caps = |list: &str| list.split(' ').map(str::to_owned).collect::<Vec<_>>();
        assert!(initial_response_allowed(&caps("IMAP4REV1 SASL-IR AUTH=PLAIN")));
        assert!(initial_response_allowed(&caps("IMAP4REV2 AUTH=PLAIN")));
        assert!(!initial_response_allowed(&caps("IMAP4REV1 AUTH=PLAIN")));
    }
    #[test]
    fn mailbox_append_limits_are_read() {
        assert_eq!(status_append_limit(b"* STATUS \"Sent\" (APPENDLIMIT 1048576)\r\na1 OK\r\n"), Some(Some(1048576)));
        assert_eq!(status_append_limit(b"* STATUS Archive (MESSAGES 2 APPENDLIMIT NIL)\r\n"), Some(None));
        assert_eq!(status_append_limit(b"* STATUS INBOX (MESSAGES 2)\r\n"), None);
    }
    #[test]
    fn read_only_selects_are_recognized() {
        assert!(opened_read_only(b"* 1 EXISTS\r\na3 OK [READ-ONLY] EXAMINE done\r\n"));
        // RFC 8474 §4.1.
        assert_eq!(
            mailbox_id(b"* 2 EXISTS\r\n* OK [MAILBOXID (F2212ea87-6097_x)] Ok\r\na1 OK done\r\n").as_deref(),
            Some("F2212ea87-6097_x")
        );
        assert_eq!(mailbox_id(b"* OK [UIDVALIDITY 3] Ok\r\n"), None);
        assert_eq!(mailbox_id(b"* OK [MAILBOXID (bad id!)] Ok\r\n"), None);
        assert!(opened_read_only(b"a3 ok [read-only] done\r\n"));
        assert!(!opened_read_only(b"* OK [READ-ONLY] old\r\na3 OK [READ-WRITE] done\r\n"));
        assert!(!opened_read_only(b""));
    }
    #[test]
    fn uid_ranges_are_compact() {
        assert_eq!(uid_ranges(&[9, 1, 2, 3, 7, 3]), "1:3,7,9");
        assert_eq!(uid_ranges(&[]), "");
    }
    #[test]
    fn gmail_limits_are_recognized() {
        assert!(throttled(&anyhow::anyhow!(
            "NO [ALERT] Account exceeded command or bandwidth limits. (Failure)"
        )));
        assert!(throttled(&anyhow::anyhow!("NO [THROTTLED] slow down")));
        assert!(!throttled(&anyhow::anyhow!(
            "NO [AUTHENTICATIONFAILED] bad"
        )));
    }
}

#[cfg(test)]
mod token_tests {
    use super::*;
    #[test]
    fn tokens_read_literals() {
        assert_eq!(
            tokens("(\"a\" {5}\r\nb c d NIL)"),
            vec![Token::Open, Token::Text("a".into()), Token::Text("b c d".into()), Token::Nil, Token::Close]
        );
        assert_eq!(tokens("{x}"), vec![Token::Text("{x}".into())]);
    }
    /// A reply the stream couldn't make readable fails the command that
    /// asked for it, and only for that reply's name.
    #[test]
    fn unreadable_replies_are_errors() {
        let data = b"* NO [PICACHO-UNREADABLE NAMESPACE] The server's NAMESPACE reply has a string with a line break.\r\n* MYRIGHTS INBOX lr\r\n";
        let e = other_lines(data, "NAMESPACE").unwrap_err();
        assert!(e.to_string().starts_with("The server's NAMESPACE reply"), "{e}");
        assert_eq!(other_lines(data, "MYRIGHTS").unwrap(), ["INBOX lr"]);
    }
}

#[cfg(test)]
mod scram_tests {
    use super::*;
    use crate::sync::sasl::ScramServer;
    use base64::{Engine as _, engine::general_purpose::STANDARD};
    use std::io::{BufRead, BufReader, Write};

    /// How the mock server ends a SCRAM exchange that checked out.
    #[derive(Clone, Copy)]
    enum Ending {
        /// RFC 9051 §6.2.2: the server-final message as a `+` challenge,
        /// answered with an empty line, then the tagged OK.
        Challenge,
        /// RFC 4959 §4 lets protocols carry the success data in the OK
        /// itself; IMAP does not (RFC 9051 §6.2.2 has it sent as a
        /// challenge), so a client may refuse this.
        OkOnly,
    }
    /// A loopback IMAP server speaking SCRAM-SHA-256 as `server` does.
    fn imap_server(mut server: ScramServer, sasl_ir: bool, ending: Ending) -> (u16, Vec<u8>, crate::sys::thread::JoinHandle<Vec<String>>) {
        let (cert, acceptor) = crate::manage::backend::protocol_tests_tls().unwrap();
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let handle = crate::sys::thread::spawn(move || {
            let mut seen = Vec::new();
            let (socket, _) = listener.accept().unwrap();
            socket.set_read_timeout(Some(Duration::from_secs(10))).unwrap();
            let mut r = BufReader::new(acceptor.accept(socket).unwrap());
            let ir = if sasl_ir { " SASL-IR" } else { "" };
            write!(r.get_mut(), "* OK [CAPABILITY IMAP4rev1{ir} AUTH=SCRAM-SHA-256 LOGINDISABLED] ready\r\n").unwrap();
            let read = |r: &mut BufReader<_>| {
                let mut line = String::new();
                // A client that hung up reads as an empty line.
                let _ = r.read_line(&mut line);
                line.trim_end().to_owned()
            };
            let command = read(&mut r);
            seen.push(command.clone());
            let mut words = command.split(' ');
            let tag = words.next().unwrap().to_owned();
            assert_eq!(words.next(), Some("AUTHENTICATE"));
            assert_eq!(words.next(), Some("SCRAM-SHA-256"));
            let client_first = match words.next() {
                Some(initial) => STANDARD.decode(initial).unwrap(),
                None => {
                    write!(r.get_mut(), "+ \r\n").unwrap();
                    STANDARD.decode(read(&mut r)).unwrap()
                }
            };
            let first = server.first(&client_first);
            write!(r.get_mut(), "+ {}\r\n", STANDARD.encode(first)).unwrap();
            let client_final = STANDARD.decode(read(&mut r)).unwrap();
            let Some(last) = server.last(&client_final) else {
                write!(r.get_mut(), "{tag} NO [AUTHENTICATIONFAILED] wrong\r\n").unwrap();
                return seen;
            };
            match ending {
                Ending::Challenge => {
                    write!(r.get_mut(), "+ {}\r\n", STANDARD.encode(last)).unwrap();
                    let empty = read(&mut r);
                    assert_eq!(empty, "", "the server-final challenge is answered with nothing");
                    write!(r.get_mut(), "{tag} OK signed in\r\n").unwrap();
                }
                Ending::OkOnly => {
                    write!(r.get_mut(), "{tag} OK signed in\r\n").unwrap();
                }
            }
            // ID, COMPRESS, LOGOUT…: whatever follows signing in.
            loop {
                let line = read(&mut r);
                if line.is_empty() {
                    return seen;
                }
                seen.push(line.clone());
                let (tag, command) = line.split_once(' ').unwrap();
                if command.eq_ignore_ascii_case("CAPABILITY") {
                    write!(r.get_mut(), "* CAPABILITY IMAP4rev1\r\n").unwrap();
                }
                let _ = write!(r.get_mut(), "{tag} OK done\r\n");
                if command.eq_ignore_ascii_case("LOGOUT") {
                    return seen;
                }
            }
        });
        (port, cert, handle)
    }
    fn sign_in(port: u16, cert: &[u8], password: &str) -> Result<ImapSession> {
        let mut a = Account::new(Provider::Imap);
        a.email = "user@example.com".into();
        a.incoming_host = "localhost".into();
        a.incoming_port = port;
        let tls = native_tls::TlsConnector::builder()
            .add_root_certificate(native_tls::Certificate::from_pem(cert)?)
            .build()?;
        let secret = Secret {
            password: password.into(),
            ..Default::default()
        };
        imap_login(&a, &secret, &tls)
    }

    /// RFC 5802 §5 and RFC 9051 §6.2.2: the server's signature, sent as the
    /// last challenge, reaches the exchange and is checked, with SASL-IR
    /// (RFC 4959) and without it.
    #[test]
    fn scram_server_signature_is_checked_over_imap() {
        for sasl_ir in [true, false] {
            let (port, cert, server) = imap_server(ScramServer::new("pencil"), sasl_ir, Ending::Challenge);
            let mut session = sign_in(port, &cert, "pencil").unwrap_or_else(|e| panic!("{e:#}"));
            session.logout().unwrap();
            let seen = server.join().unwrap();
            assert_eq!(
                seen[0].split(' ').count(),
                if sasl_ir { 4 } else { 3 },
                "the first message goes with the command only with SASL-IR: {}",
                seen[0]
            );
            // A server that doesn't know the password can't sign: not signed
            // in, though it said OK.
            let mut forged = ScramServer::new("pencil");
            forged.forged = Some("guess".into());
            let (port, cert, server) = imap_server(forged, sasl_ir, Ending::Challenge);
            let Err(error) = sign_in(port, &cert, "pencil") else { panic!("signed in") };
            assert!(format!("{error:#}").contains("SCRAM signature mismatch"), "{error:#}");
            assert!(error.downcast_ref::<crate::manage::status::AccessFailure>().is_some());
            server.join().unwrap();
        }
        // A server that says OK without ever signing isn't trusted either.
        let (port, cert, server) = imap_server(ScramServer::new("pencil"), true, Ending::OkOnly);
        let Err(error) = sign_in(port, &cert, "pencil") else { panic!("signed in") };
        assert!(format!("{error:#}").contains("no SCRAM signature"), "{error:#}");
        server.join().unwrap();
        // A wrong password is the server's refusal.
        let (port, cert, server) = imap_server(ScramServer::new("pencil"), true, Ending::Challenge);
        assert!(sign_in(port, &cert, "wrong").is_err());
        server.join().unwrap();
    }
}
