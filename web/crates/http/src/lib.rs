//! The part of reqwest's blocking client that Picacho uses, for the browser.
//!
//! Picacho's protocol code (JMAP, the Gmail and Graph APIs, CalDAV, images in
//! emails) is written against `reqwest::blocking` and runs off the UI thread.
//! In the browser GPUI runs that work in Web Workers, where a synchronous
//! `XMLHttpRequest` is allowed, so the same code works there unchanged: the
//! browser build names this crate `reqwest`.
//!
//! - **Origin.** Requests to the page's own origin go straight there, with
//!   its cookies. Requests to any other host go through the site's relay
//!   ([`set_relay`]; `/relay?url=…` on mail.pinal.tech), since a page can't
//!   read other sites' answers unless they allow it (CORS). The relay
//!   follows redirects itself and names the final address in
//!   `X-Relay-Url`.
//! - **What a page can't control:** TLS (the browser's own), DNS, proxies,
//!   connection pools, and some headers (`User-Agent`, `Cookie`, `Host`…),
//!   which the builder methods below accept and ignore.
//! - **Main thread.** Browsers refuse binary synchronous requests on the
//!   page's main thread; there the body is read as `x-user-defined` text,
//!   one byte per character.
use std::fmt;
use std::io::Read;
use std::sync::{Arc, OnceLock, RwLock};
use std::time::Duration;
use wasm_bindgen::JsCast;

pub use http::{Method, StatusCode, Version};
pub use url::Url;

pub mod header {
    pub use http::header::*;
}

static ORIGIN: OnceLock<String> = OnceLock::new();
static RELAY: RwLock<Option<String>> = RwLock::new(None);

/// The page's origin (`https://mail.pinal.tech`). Set once at start-up on
/// the main thread: workers spawned from blob URLs can't be relied on for it.
pub fn set_origin(origin: &str) {
    let _ = ORIGIN.set(origin.trim_end_matches('/').to_owned());
}
pub fn origin() -> &'static str {
    ORIGIN.get().map(String::as_str).unwrap_or("")
}
/// Where requests to other hosts go: a path on the page's origin that takes
/// `?url=<address>` (`/relay`). Without one they're sent as they are, and
/// work only with hosts that allow this page (CORS).
pub fn set_relay(path: Option<&str>) {
    *RELAY.write().unwrap() = path.map(str::to_owned);
}

// ── Errors ──────────────────────────────────────────────────────────────────

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Kind {
    Builder,
    Connect,
    Timeout,
    Status(StatusCode),
    Body,
    Decode,
    Redirect,
}

pub struct Error {
    kind: Kind,
    url: Option<Url>,
    message: String,
}
impl Error {
    fn new(kind: Kind, url: Option<&Url>, message: impl Into<String>) -> Self {
        Self { kind, url: url.cloned(), message: message.into() }
    }
    pub fn is_timeout(&self) -> bool {
        self.kind == Kind::Timeout
    }
    pub fn is_connect(&self) -> bool {
        self.kind == Kind::Connect
    }
    pub fn is_request(&self) -> bool {
        matches!(self.kind, Kind::Connect | Kind::Timeout)
    }
    pub fn is_builder(&self) -> bool {
        self.kind == Kind::Builder
    }
    pub fn is_status(&self) -> bool {
        matches!(self.kind, Kind::Status(_))
    }
    pub fn is_body(&self) -> bool {
        self.kind == Kind::Body
    }
    pub fn is_decode(&self) -> bool {
        self.kind == Kind::Decode
    }
    pub fn is_redirect(&self) -> bool {
        self.kind == Kind::Redirect
    }
    pub fn status(&self) -> Option<StatusCode> {
        match self.kind {
            Kind::Status(s) => Some(s),
            _ => None,
        }
    }
    pub fn url(&self) -> Option<&Url> {
        self.url.as_ref()
    }
    pub fn without_url(mut self) -> Self {
        self.url = None;
        self
    }
}
impl fmt::Debug for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "reqwest::Error {{ kind: {:?}, message: {:?} }}", self.kind, self.message)
    }
}
impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match &self.url {
            Some(url) => write!(f, "{} ({})", self.message, url.host_str().unwrap_or("")),
            None => f.write_str(&self.message),
        }
    }
}
impl std::error::Error for Error {}
pub type Result<T> = std::result::Result<T, Error>;

/// Anything that names an address: `&str`, `String`, `Url`.
pub trait IntoUrl {
    fn into_url(self) -> Result<Url>;
}
impl IntoUrl for Url {
    fn into_url(self) -> Result<Url> {
        Ok(self)
    }
}
impl IntoUrl for &Url {
    fn into_url(self) -> Result<Url> {
        Ok(self.clone())
    }
}
impl IntoUrl for &str {
    fn into_url(self) -> Result<Url> {
        Url::parse(self).map_err(|e| Error::new(Kind::Builder, None, format!("Invalid address: {e}")))
    }
}
impl IntoUrl for String {
    fn into_url(self) -> Result<Url> {
        self.as_str().into_url()
    }
}
impl IntoUrl for &String {
    fn into_url(self) -> Result<Url> {
        self.as_str().into_url()
    }
}

// ── What the browser decides ────────────────────────────────────────────────

pub mod redirect {
    //! Redirects: the browser (or the relay) follows them; a policy is kept
    //! only so code that sets one compiles.
    use super::Url;
    pub struct Policy(());
    impl Policy {
        pub fn none() -> Self {
            Self(())
        }
        pub fn limited(_max: usize) -> Self {
            Self(())
        }
        pub fn custom<F>(_policy: F) -> Self
        where
            F: Fn(Attempt<'_>) -> Action + Send + Sync + 'static,
        {
            Self(())
        }
    }
    impl Default for Policy {
        fn default() -> Self {
            Self(())
        }
    }
    pub struct Attempt<'a> {
        url: &'a Url,
        previous: &'a [Url],
    }
    impl<'a> Attempt<'a> {
        pub fn url(&self) -> &Url {
            self.url
        }
        pub fn previous(&self) -> &[Url] {
            self.previous
        }
        pub fn status(&self) -> super::StatusCode {
            super::StatusCode::FOUND
        }
        pub fn follow(self) -> Action {
            Action(())
        }
        pub fn stop(self) -> Action {
            Action(())
        }
        pub fn error<E: Into<Box<dyn std::error::Error + Send + Sync>>>(self, _error: E) -> Action {
            Action(())
        }
    }
    pub struct Action(());
}

pub mod tls {
    //! The browser's TLS, which a page can't configure.
    #[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
    pub struct Version(u8);
    impl Version {
        pub const TLS_1_0: Version = Version(0);
        pub const TLS_1_1: Version = Version(1);
        pub const TLS_1_2: Version = Version(2);
        pub const TLS_1_3: Version = Version(3);
    }
    /// Never present: a page can't see the server's certificate.
    #[derive(Debug, Clone)]
    pub struct TlsInfo(());
    impl TlsInfo {
        pub fn peer_certificate(&self) -> Option<&[u8]> {
            None
        }
    }
    #[derive(Debug, Clone)]
    pub struct Certificate(());
    impl Certificate {
        pub fn from_pem(_pem: &[u8]) -> super::Result<Self> {
            Ok(Self(()))
        }
        pub fn from_der(_der: &[u8]) -> super::Result<Self> {
            Ok(Self(()))
        }
    }
}
pub use tls::Certificate;

pub mod dns {
    //! Name resolution is the browser's; resolvers are accepted and unused.
    use std::net::SocketAddr;
    use std::pin::Pin;
    pub struct Name(String);
    impl Name {
        pub fn as_str(&self) -> &str {
            &self.0
        }
    }
    pub type Addrs = Box<dyn Iterator<Item = SocketAddr> + Send>;
    pub type Resolving = Pin<Box<dyn Future<Output = Result<Addrs, Box<dyn std::error::Error + Send + Sync>>> + Send>>;
    pub trait Resolve: Send + Sync {
        fn resolve(&self, name: Name) -> Resolving;
    }
}

#[derive(Debug, Clone)]
pub struct Proxy(());
impl Proxy {
    pub fn all<U: IntoUrl>(_url: U) -> Result<Self> {
        Ok(Self(()))
    }
    pub fn http<U: IntoUrl>(_url: U) -> Result<Self> {
        Ok(Self(()))
    }
    pub fn https<U: IntoUrl>(_url: U) -> Result<Self> {
        Ok(Self(()))
    }
}

// ── The client ──────────────────────────────────────────────────────────────

pub mod blocking {
    use super::*;

    #[derive(Clone)]
    pub struct Client {
        inner: Arc<Config>,
    }
    struct Config {
        timeout: Option<Duration>,
        headers: header::HeaderMap,
    }

    pub struct ClientBuilder {
        timeout: Option<Duration>,
        headers: header::HeaderMap,
        error: Option<Error>,
    }
    impl Default for ClientBuilder {
        fn default() -> Self {
            Self::new()
        }
    }
    impl ClientBuilder {
        pub fn new() -> Self {
            Self { timeout: Some(Duration::from_secs(30)), headers: header::HeaderMap::new(), error: None }
        }
        pub fn build(self) -> Result<Client> {
            if let Some(e) = self.error {
                return Err(e);
            }
            Ok(Client { inner: Arc::new(Config { timeout: self.timeout, headers: self.headers }) })
        }
        pub fn timeout<T: Into<Option<Duration>>>(mut self, timeout: T) -> Self {
            self.timeout = timeout.into();
            self
        }
        pub fn default_headers(mut self, headers: header::HeaderMap) -> Self {
            for (name, value) in headers.iter() {
                self.headers.insert(name.clone(), value.clone());
            }
            self
        }
        /// Kept: the browser may refuse to send it, which is harmless.
        pub fn user_agent<V>(mut self, value: V) -> Self
        where
            V: TryInto<header::HeaderValue>,
        {
            if let Ok(v) = value.try_into() {
                self.headers.insert(header::USER_AGENT, v);
            }
            self
        }
        pub fn connect_timeout(self, _timeout: Duration) -> Self {
            self
        }
        pub fn redirect(self, _policy: redirect::Policy) -> Self {
            self
        }
        pub fn https_only(self, _enabled: bool) -> Self {
            self
        }
        pub fn use_preconfigured_tls<T: std::any::Any>(self, _tls: T) -> Self {
            self
        }
        pub fn tls_info(self, _enabled: bool) -> Self {
            self
        }
        pub fn min_tls_version(self, _version: tls::Version) -> Self {
            self
        }
        pub fn max_tls_version(self, _version: tls::Version) -> Self {
            self
        }
        pub fn add_root_certificate(self, _cert: tls::Certificate) -> Self {
            self
        }
        pub fn danger_accept_invalid_certs(self, _accept: bool) -> Self {
            self
        }
        pub fn danger_accept_invalid_hostnames(self, _accept: bool) -> Self {
            self
        }
        pub fn dns_resolver<R: dns::Resolve + 'static>(self, _resolver: Arc<R>) -> Self {
            self
        }
        pub fn proxy(self, _proxy: Proxy) -> Self {
            self
        }
        pub fn no_proxy(self) -> Self {
            self
        }
        pub fn pool_max_idle_per_host(self, _max: usize) -> Self {
            self
        }
        pub fn pool_idle_timeout<T: Into<Option<Duration>>>(self, _timeout: T) -> Self {
            self
        }
        pub fn tcp_keepalive<T: Into<Option<Duration>>>(self, _keepalive: T) -> Self {
            self
        }
        pub fn referer(self, _enabled: bool) -> Self {
            self
        }
        pub fn gzip(self, _enabled: bool) -> Self {
            self
        }
        pub fn http1_only(self) -> Self {
            self
        }
        pub fn local_address<T: Into<Option<std::net::IpAddr>>>(self, _address: T) -> Self {
            self
        }
        pub fn resolve(self, _domain: &str, _address: std::net::SocketAddr) -> Self {
            self
        }
    }

    impl Default for Client {
        fn default() -> Self {
            Self::new()
        }
    }
    impl Client {
        pub fn new() -> Self {
            ClientBuilder::new().build().expect("a client with no settings")
        }
        pub fn builder() -> ClientBuilder {
            ClientBuilder::new()
        }
        pub fn request<U: IntoUrl>(&self, method: Method, url: U) -> RequestBuilder {
            let request = url.into_url().map(|url| Request {
                method,
                url,
                headers: self.inner.headers.clone(),
                body: None,
                timeout: self.inner.timeout,
            });
            RequestBuilder { client: self.clone(), request }
        }
        pub fn get<U: IntoUrl>(&self, url: U) -> RequestBuilder {
            self.request(Method::GET, url)
        }
        pub fn post<U: IntoUrl>(&self, url: U) -> RequestBuilder {
            self.request(Method::POST, url)
        }
        pub fn put<U: IntoUrl>(&self, url: U) -> RequestBuilder {
            self.request(Method::PUT, url)
        }
        pub fn patch<U: IntoUrl>(&self, url: U) -> RequestBuilder {
            self.request(Method::PATCH, url)
        }
        pub fn delete<U: IntoUrl>(&self, url: U) -> RequestBuilder {
            self.request(Method::DELETE, url)
        }
        pub fn head<U: IntoUrl>(&self, url: U) -> RequestBuilder {
            self.request(Method::HEAD, url)
        }
        pub fn execute(&self, request: Request) -> Result<Response> {
            super::xhr::send(request)
        }
    }

    pub struct Body(Vec<u8>);
    impl Body {
        /// Read now: a synchronous request sends its body whole.
        pub fn new<R: Read + Send + 'static>(mut reader: R) -> Self {
            let mut bytes = Vec::new();
            let _ = reader.read_to_end(&mut bytes);
            Self(bytes)
        }
        pub fn sized<R: Read + Send + 'static>(reader: R, _len: u64) -> Self {
            Self::new(reader)
        }
        pub fn as_bytes(&self) -> Option<&[u8]> {
            Some(&self.0)
        }
        pub fn len(&self) -> Option<u64> {
            Some(self.0.len() as u64)
        }
        pub fn try_clone(&self) -> Option<Body> {
            Some(Body(self.0.clone()))
        }
    }
    impl From<Vec<u8>> for Body {
        fn from(v: Vec<u8>) -> Self {
            Self(v)
        }
    }
    impl From<String> for Body {
        fn from(v: String) -> Self {
            Self(v.into_bytes())
        }
    }
    impl From<&'static str> for Body {
        fn from(v: &'static str) -> Self {
            Self(v.as_bytes().to_vec())
        }
    }
    impl From<&'static [u8]> for Body {
        fn from(v: &'static [u8]) -> Self {
            Self(v.to_vec())
        }
    }
    impl From<bytes::Bytes> for Body {
        fn from(v: bytes::Bytes) -> Self {
            Self(v.to_vec())
        }
    }
    impl From<std::fs::File> for Body {
        fn from(f: std::fs::File) -> Self {
            Self::new(f)
        }
    }

    pub struct Request {
        pub(crate) method: Method,
        pub(crate) url: Url,
        pub(crate) headers: header::HeaderMap,
        pub(crate) body: Option<Body>,
        pub(crate) timeout: Option<Duration>,
    }
    impl Request {
        pub fn new(method: Method, url: Url) -> Self {
            Self { method, url, headers: header::HeaderMap::new(), body: None, timeout: None }
        }
        pub fn method(&self) -> &Method {
            &self.method
        }
        pub fn url(&self) -> &Url {
            &self.url
        }
        pub fn headers(&self) -> &header::HeaderMap {
            &self.headers
        }
        pub fn headers_mut(&mut self) -> &mut header::HeaderMap {
            &mut self.headers
        }
        pub fn body(&self) -> Option<&Body> {
            self.body.as_ref()
        }
        pub fn timeout(&self) -> Option<&Duration> {
            self.timeout.as_ref()
        }
        pub fn try_clone(&self) -> Option<Request> {
            Some(Request {
                method: self.method.clone(),
                url: self.url.clone(),
                headers: self.headers.clone(),
                body: self.body.as_ref().and_then(Body::try_clone),
                timeout: self.timeout,
            })
        }
    }

    pub struct RequestBuilder {
        client: Client,
        request: Result<Request>,
    }
    impl RequestBuilder {
        fn with(mut self, f: impl FnOnce(&mut Request) -> Result<()>) -> Self {
            if let Ok(request) = &mut self.request
                && let Err(e) = f(request)
            {
                self.request = Err(e);
            }
            self
        }
        pub fn header<K, V>(self, name: K, value: V) -> Self
        where
            K: TryInto<header::HeaderName>,
            V: TryInto<header::HeaderValue>,
        {
            self.with(|r| {
                let name = name.try_into().map_err(|_| Error::new(Kind::Builder, Some(&r.url), "Invalid header name"))?;
                let value = value.try_into().map_err(|_| Error::new(Kind::Builder, Some(&r.url), "Invalid header value"))?;
                r.headers.append(name, value);
                Ok(())
            })
        }
        pub fn headers(self, headers: header::HeaderMap) -> Self {
            self.with(|r| {
                for (name, value) in headers.iter() {
                    r.headers.insert(name.clone(), value.clone());
                }
                Ok(())
            })
        }
        pub fn bearer_auth<T: fmt::Display>(self, token: T) -> Self {
            self.header(header::AUTHORIZATION, format!("Bearer {token}"))
        }
        pub fn basic_auth<U: fmt::Display, P: fmt::Display>(self, username: U, password: Option<P>) -> Self {
            use base64::Engine as _;
            let pair = match password {
                Some(p) => format!("{username}:{p}"),
                None => format!("{username}:"),
            };
            let encoded = base64::engine::general_purpose::STANDARD.encode(pair);
            self.header(header::AUTHORIZATION, format!("Basic {encoded}"))
        }
        pub fn body<T: Into<Body>>(self, body: T) -> Self {
            self.with(|r| {
                r.body = Some(body.into());
                Ok(())
            })
        }
        pub fn json<T: serde::Serialize + ?Sized>(self, value: &T) -> Self {
            self.with(|r| {
                let body = serde_json::to_vec(value).map_err(|e| Error::new(Kind::Builder, Some(&r.url), e.to_string()))?;
                if !r.headers.contains_key(header::CONTENT_TYPE) {
                    r.headers.insert(header::CONTENT_TYPE, header::HeaderValue::from_static("application/json"));
                }
                r.body = Some(Body(body));
                Ok(())
            })
        }
        pub fn form<T: serde::Serialize + ?Sized>(self, value: &T) -> Self {
            self.with(|r| {
                let body = serde_urlencoded::to_string(value).map_err(|e| Error::new(Kind::Builder, Some(&r.url), e.to_string()))?;
                r.headers.insert(
                    header::CONTENT_TYPE,
                    header::HeaderValue::from_static("application/x-www-form-urlencoded"),
                );
                r.body = Some(Body(body.into_bytes()));
                Ok(())
            })
        }
        pub fn query<T: serde::Serialize + ?Sized>(self, value: &T) -> Self {
            self.with(|r| {
                let query = serde_urlencoded::to_string(value).map_err(|e| Error::new(Kind::Builder, Some(&r.url), e.to_string()))?;
                if !query.is_empty() {
                    let joined = match r.url.query() {
                        Some(q) if !q.is_empty() => format!("{q}&{query}"),
                        _ => query,
                    };
                    r.url.set_query(Some(&joined));
                }
                Ok(())
            })
        }
        pub fn timeout(self, timeout: Duration) -> Self {
            self.with(|r| {
                r.timeout = Some(timeout);
                Ok(())
            })
        }
        pub fn version(self, _version: Version) -> Self {
            self
        }
        pub fn try_clone(&self) -> Option<Self> {
            let request = match &self.request {
                Ok(r) => Ok(r.try_clone()?),
                Err(e) => Err(Error::new(e.kind, e.url.as_ref(), e.message.clone())),
            };
            Some(Self { client: self.client.clone(), request })
        }
        pub fn build(self) -> Result<Request> {
            self.request
        }
        pub fn build_split(self) -> (Client, Result<Request>) {
            (self.client, self.request)
        }
        pub fn send(self) -> Result<Response> {
            self.client.execute(self.request?)
        }
    }

    pub struct Response {
        pub(crate) status: StatusCode,
        pub(crate) url: Url,
        pub(crate) headers: header::HeaderMap,
        pub(crate) body: std::io::Cursor<Vec<u8>>,
        pub(crate) extensions: http::Extensions,
    }
    impl Response {
        pub fn status(&self) -> StatusCode {
            self.status
        }
        pub fn headers(&self) -> &header::HeaderMap {
            &self.headers
        }
        pub fn headers_mut(&mut self) -> &mut header::HeaderMap {
            &mut self.headers
        }
        pub fn url(&self) -> &Url {
            &self.url
        }
        pub fn version(&self) -> Version {
            Version::HTTP_11
        }
        pub fn remote_addr(&self) -> Option<std::net::SocketAddr> {
            None
        }
        pub fn extensions(&self) -> &http::Extensions {
            &self.extensions
        }
        pub fn extensions_mut(&mut self) -> &mut http::Extensions {
            &mut self.extensions
        }
        pub fn content_length(&self) -> Option<u64> {
            Some(self.body.get_ref().len() as u64)
        }
        fn rest(self) -> Vec<u8> {
            let at = self.body.position() as usize;
            let mut all = self.body.into_inner();
            all.drain(..at.min(all.len()));
            all
        }
        pub fn bytes(self) -> Result<bytes::Bytes> {
            Ok(bytes::Bytes::from(self.rest()))
        }
        pub fn text(self) -> Result<String> {
            Ok(String::from_utf8_lossy(&self.rest()).into_owned())
        }
        pub fn text_with_charset(self, _default: &str) -> Result<String> {
            self.text()
        }
        pub fn json<T: serde::de::DeserializeOwned>(self) -> Result<T> {
            let url = self.url.clone();
            serde_json::from_slice(&self.rest()).map_err(|e| Error::new(Kind::Decode, Some(&url), e.to_string()))
        }
        pub fn copy_to<W: std::io::Write + ?Sized>(&mut self, w: &mut W) -> Result<u64> {
            std::io::copy(&mut self.body, w).map_err(|e| Error::new(Kind::Body, Some(&self.url), e.to_string()))
        }
        pub fn error_for_status(self) -> Result<Self> {
            if self.status.is_client_error() || self.status.is_server_error() {
                return Err(Error::new(Kind::Status(self.status), Some(&self.url), format!("HTTP status {}", self.status)));
            }
            Ok(self)
        }
        pub fn error_for_status_ref(&self) -> Result<&Self> {
            if self.status.is_client_error() || self.status.is_server_error() {
                return Err(Error::new(Kind::Status(self.status), Some(&self.url), format!("HTTP status {}", self.status)));
            }
            Ok(self)
        }
    }
    impl Read for Response {
        fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
            self.body.read(buf)
        }
    }
    impl fmt::Debug for Response {
        fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
            f.debug_struct("Response").field("url", &self.url.as_str()).field("status", &self.status).finish()
        }
    }
}

// ── XMLHttpRequest ──────────────────────────────────────────────────────────

mod xhr {
    use super::blocking::{Request, Response};
    use super::*;
    use wasm_bindgen::JsValue;
    use web_sys::{XmlHttpRequest, XmlHttpRequestResponseType};

    /// Headers a page may not set (the Fetch standard's forbidden names);
    /// trying throws in some browsers, so they're left out.
    fn forbidden(name: &str) -> bool {
        matches!(
            name,
            "accept-charset"
                | "accept-encoding"
                | "access-control-request-headers"
                | "access-control-request-method"
                | "connection"
                | "content-length"
                | "cookie"
                | "cookie2"
                | "date"
                | "dnt"
                | "expect"
                | "host"
                | "keep-alive"
                | "origin"
                | "referer"
                | "te"
                | "trailer"
                | "transfer-encoding"
                | "upgrade"
                | "user-agent"
                | "via"
        ) || name.starts_with("proxy-")
            || name.starts_with("sec-")
    }

    fn js_message(e: &JsValue) -> String {
        if let Some(d) = e.dyn_ref::<web_sys::DomException>() {
            return format!("{}: {}", d.name(), d.message());
        }
        e.as_string().unwrap_or_else(|| format!("{e:?}"))
    }

    fn on_main_thread() -> bool {
        js_sys::global().dyn_into::<web_sys::Window>().is_ok()
    }

    /// Where the request really goes: the page's own origin directly, other
    /// hosts through the relay.
    fn target(url: &Url) -> (String, bool) {
        let own = origin();
        if own.is_empty() {
            return (url.as_str().to_owned(), false);
        }
        if url.origin().ascii_serialization() == own {
            return (url.as_str().to_owned(), false);
        }
        // The page's own host and port by another scheme (`https://` for a
        // page served over plain HTTP in development) is the page's.
        if let Ok(page) = Url::parse(own)
            && page.host_str() == url.host_str()
            && page.port_or_known_default() == url.port_or_known_default()
        {
            let mut local = url.clone();
            let _ = local.set_scheme(page.scheme());
            return (local.as_str().to_owned(), false);
        }
        match RELAY.read().unwrap().as_deref() {
            Some(relay) => {
                let encoded: String = url::form_urlencoded::byte_serialize(url.as_str().as_bytes()).collect();
                (format!("{own}{relay}?url={encoded}"), true)
            }
            None => (url.as_str().to_owned(), false),
        }
    }

    pub(super) fn send(request: Request) -> Result<Response> {
        let url = request.url.clone();
        let fail = |kind: Kind, e: &JsValue| Error::new(kind, Some(&url), js_message(e));
        let xhr = XmlHttpRequest::new().map_err(|e| fail(Kind::Builder, &e))?;
        let (address, relayed) = target(&url);
        xhr.open_with_async(request.method.as_str(), &address, false).map_err(|e| fail(Kind::Builder, &e))?;
        let main = on_main_thread();
        if main {
            // Binary answers to synchronous requests are refused here; text
            // in this charset keeps each byte as one character.
            xhr.override_mime_type("text/plain; charset=x-user-defined").map_err(|e| fail(Kind::Builder, &e))?;
        } else {
            xhr.set_response_type(XmlHttpRequestResponseType::Arraybuffer);
            if let Some(t) = request.timeout {
                xhr.set_timeout(t.as_millis().min(u32::MAX as u128) as u32);
            }
        }
        for (name, value) in request.headers.iter() {
            let name = name.as_str();
            if forbidden(name) {
                // The relay forwards it (a server may expect its own User-Agent).
                if relayed && name == "user-agent" {
                    if let Ok(v) = value.to_str() {
                        let _ = xhr.set_request_header("X-Relay-User-Agent", v);
                    }
                }
                continue;
            }
            if let Ok(v) = value.to_str() {
                xhr.set_request_header(name, v).map_err(|e| fail(Kind::Builder, &e))?;
            }
        }
        let sent = match request.body.as_ref().and_then(|b| b.as_bytes()).filter(|b| !b.is_empty()) {
            // A copy outside the module's (shared) memory: XHR refuses views of a SharedArrayBuffer.
            Some(bytes) => {
                let array = js_sys::Uint8Array::new_with_length(bytes.len() as u32);
                array.copy_from(bytes);
                xhr.send_with_opt_buffer_source(Some(&array))
            }
            None => xhr.send(),
        };
        if let Err(e) = sent {
            let text = js_message(&e);
            let kind = if text.contains("Timeout") { Kind::Timeout } else { Kind::Connect };
            return Err(Error::new(kind, Some(&url), format!("Could not reach {} ({text})", url.host_str().unwrap_or("the server"))));
        }
        let status = xhr.status().map_err(|e| fail(Kind::Connect, &e))?;
        if status == 0 {
            return Err(Error::new(Kind::Connect, Some(&url), format!("Could not reach {}", url.host_str().unwrap_or("the server"))));
        }
        let status = StatusCode::from_u16(status).map_err(|_| Error::new(Kind::Decode, Some(&url), "Invalid status"))?;
        let mut headers = header::HeaderMap::new();
        let mut final_url = None;
        for line in xhr.get_all_response_headers().unwrap_or_default().split("\r\n") {
            let Some((name, value)) = line.split_once(':') else { continue };
            let (name, value) = (name.trim(), value.trim());
            if relayed && name.eq_ignore_ascii_case("x-relay-url") {
                final_url = Url::parse(value).ok();
                continue;
            }
            if let (Ok(n), Ok(v)) = (header::HeaderName::from_bytes(name.as_bytes()), header::HeaderValue::from_str(value)) {
                headers.append(n, v);
            }
        }
        let body = if main {
            let text = xhr.response_text().ok().flatten().unwrap_or_default();
            text.chars().map(|c| c as u32 as u8).collect()
        } else {
            xhr.response()
                .ok()
                .and_then(|b| b.dyn_into::<js_sys::ArrayBuffer>().ok())
                .map(|b| js_sys::Uint8Array::new(&b).to_vec())
                .unwrap_or_default()
        };
        let url = final_url.unwrap_or_else(|| {
            if relayed {
                url.clone()
            } else {
                Url::parse(&xhr.response_url()).unwrap_or_else(|_| url.clone())
            }
        });
        Ok(Response {
            status,
            url,
            headers,
            body: std::io::Cursor::new(body),
            extensions: http::Extensions::new(),
        })
    }
}
