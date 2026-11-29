//! native-tls's types, for Picacho built for the browser.
//!
//! A web page can't open sockets, so IMAP, POP, SMTP and the rest never
//! connect there: every connection fails with [`Error`], which says so.
//! The types exist so that the code that speaks those protocols compiles
//! unchanged; the browser build offers only accounts that work over HTTP
//! (see `web/README.md`).
use std::fmt;
use std::io::{self, Read, Write};

const UNAVAILABLE: &str = "This connection isn't available in the browser. Use Picacho on your computer or phone for this account.";

#[derive(Debug, Clone)]
pub struct Error;
impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(UNAVAILABLE)
    }
}
impl std::error::Error for Error {}
pub type Result<T> = std::result::Result<T, Error>;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub enum Protocol {
    Sslv3,
    Tlsv10,
    Tlsv11,
    Tlsv12,
    Tlsv13,
}

#[derive(Clone)]
pub struct Certificate(Vec<u8>);
impl Certificate {
    pub fn from_der(der: &[u8]) -> Result<Self> {
        Ok(Self(der.to_vec()))
    }
    pub fn from_pem(pem: &[u8]) -> Result<Self> {
        Ok(Self(pem.to_vec()))
    }
    pub fn to_der(&self) -> Result<Vec<u8>> {
        Ok(self.0.clone())
    }
}

#[derive(Clone)]
pub struct Identity;
impl Identity {
    pub fn from_pkcs12(_der: &[u8], _password: &str) -> Result<Self> {
        Err(Error)
    }
    pub fn from_pkcs8(_pem: &[u8], _key: &[u8]) -> Result<Self> {
        Err(Error)
    }
}

#[derive(Clone, Default)]
pub struct TlsConnector;
pub struct TlsConnectorBuilder;
impl TlsConnector {
    pub fn new() -> Result<Self> {
        Ok(Self)
    }
    pub fn builder() -> TlsConnectorBuilder {
        TlsConnectorBuilder
    }
    pub fn connect<S: Read + Write>(&self, _domain: &str, stream: S) -> std::result::Result<TlsStream<S>, HandshakeError<S>> {
        drop(stream);
        Err(HandshakeError::Failure(Error))
    }
}
impl TlsConnectorBuilder {
    pub fn identity(&mut self, _identity: Identity) -> &mut Self {
        self
    }
    pub fn add_root_certificate(&mut self, _cert: Certificate) -> &mut Self {
        self
    }
    pub fn min_protocol_version(&mut self, _p: Option<Protocol>) -> &mut Self {
        self
    }
    pub fn max_protocol_version(&mut self, _p: Option<Protocol>) -> &mut Self {
        self
    }
    pub fn danger_accept_invalid_certs(&mut self, _accept: bool) -> &mut Self {
        self
    }
    pub fn danger_accept_invalid_hostnames(&mut self, _accept: bool) -> &mut Self {
        self
    }
    pub fn disable_built_in_roots(&mut self, _disable: bool) -> &mut Self {
        self
    }
    pub fn use_sni(&mut self, _use: bool) -> &mut Self {
        self
    }
    pub fn request_alpns(&mut self, _protocols: &[&str]) -> &mut Self {
        self
    }
    pub fn build(&self) -> Result<TlsConnector> {
        Ok(TlsConnector)
    }
}

#[derive(Clone)]
pub struct TlsAcceptor;
impl TlsAcceptor {
    pub fn new(_identity: Identity) -> Result<Self> {
        Err(Error)
    }
    pub fn accept<S: Read + Write>(&self, stream: S) -> std::result::Result<TlsStream<S>, HandshakeError<S>> {
        drop(stream);
        Err(HandshakeError::Failure(Error))
    }
}

/// Never made: every handshake fails.
pub struct TlsStream<S>(S);
impl<S> TlsStream<S> {
    pub fn get_ref(&self) -> &S {
        &self.0
    }
    pub fn get_mut(&mut self) -> &mut S {
        &mut self.0
    }
    pub fn peer_certificate(&self) -> Result<Option<Certificate>> {
        Ok(None)
    }
    pub fn tls_server_end_point(&self) -> Result<Option<Vec<u8>>> {
        Ok(None)
    }
    pub fn negotiated_alpn(&self) -> Result<Option<Vec<u8>>> {
        Ok(None)
    }
    pub fn buffered_read_size(&self) -> Result<usize> {
        Ok(0)
    }
    pub fn shutdown(&mut self) -> io::Result<()> {
        Ok(())
    }
}
impl<S: fmt::Debug> fmt::Debug for TlsStream<S> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_tuple("TlsStream").field(&self.0).finish()
    }
}
impl<S: Read + Write> Read for TlsStream<S> {
    fn read(&mut self, _buf: &mut [u8]) -> io::Result<usize> {
        Err(io::Error::other(Error))
    }
}
impl<S: Read + Write> Write for TlsStream<S> {
    fn write(&mut self, _buf: &[u8]) -> io::Result<usize> {
        Err(io::Error::other(Error))
    }
    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

pub struct MidHandshakeTlsStream<S>(S);
impl<S> MidHandshakeTlsStream<S> {
    pub fn get_ref(&self) -> &S {
        &self.0
    }
    pub fn get_mut(&mut self) -> &mut S {
        &mut self.0
    }
    pub fn handshake(self) -> std::result::Result<TlsStream<S>, HandshakeError<S>> {
        Err(HandshakeError::Failure(Error))
    }
}
impl<S> fmt::Debug for MidHandshakeTlsStream<S> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("MidHandshakeTlsStream")
    }
}

pub enum HandshakeError<S> {
    Failure(Error),
    WouldBlock(MidHandshakeTlsStream<S>),
}
impl<S> fmt::Debug for HandshakeError<S> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(UNAVAILABLE)
    }
}
impl<S> fmt::Display for HandshakeError<S> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(UNAVAILABLE)
    }
}
impl<S> std::error::Error for HandshakeError<S> {}
impl<S> From<Error> for HandshakeError<S> {
    fn from(e: Error) -> Self {
        HandshakeError::Failure(e)
    }
}
