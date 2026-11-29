//! Pinal's zero-access storage, for Pinal Mail: the app's side of the key
//! grant (the Zero-Access Storage and Access Spec, §7.5; docs/ZERO-ACCESS.md §5).
//!
//! Pinal Accounts never holds the keys that open a person's data: their own
//! browser does, from their root key. An app gets the keys for the services
//! its scopes cover (`mail.*` → Pinal Mail) by sending an X25519 public key
//! with its authorization request (`zk_pub`); the person's browser, on the
//! consent screen, seals the keys to it and signs them with the account's
//! identity key, and Pinal only relays the sealed grant. This module makes
//! that key, opens the grant and checks every signature in it.
//!
//! The formats are Pinal's `za.js` (Pinal Technologies/zero-access) byte for
//! byte, as Mitten's `pinal_za.rs` (its Rust port, tested against za.js's
//! vectors) has them: HPKE is RFC 9180 base mode with DHKEM(X25519,
//! HKDF-SHA256), HKDF-SHA256 and AES-256-GCM; records are signed with
//! Ed25519 over canonical JSON.
//!
//! The keys are kept with the account's sign-in in the system keychain
//! (`Secret::za_keys`), never in the mail database.
use anyhow::{Context, Result, bail, ensure};
use hpke::{Deserializable, Kem as _, OpModeR, Serializable, aead::AesGcm256, kdf::HkdfSha256, kem::X25519HkdfSha256};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use sha2::{Digest, Sha256};

type Kem = X25519HkdfSha256;
type PrivateKey = <Kem as hpke::Kem>::PrivateKey;
type EncappedKey = <Kem as hpke::Kem>::EncappedKey;

const TAG: usize = 16;

/// The Pinal service mail keys are granted for.
pub const MAIL: &str = "mail";

// ── Encoding (za.js's) ──────────────────────────────────────────────────────

/// base64url without padding.
pub fn b64(bytes: &[u8]) -> String {
    use base64::Engine as _;
    base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(bytes)
}
pub fn unb64(s: &str) -> Result<Vec<u8>> {
    use base64::Engine as _;
    base64::engine::general_purpose::URL_SAFE_NO_PAD
        .decode(s.trim_end_matches('='))
        .context("Not base64url")
}
fn array32(bytes: &[u8]) -> Result<[u8; 32]> {
    bytes.try_into().ok().context("Expected 32 bytes")
}

/// JSON with sorted keys and no spaces: the bytes `za.js` signs.
pub fn canonical(value: &Value) -> String {
    match value {
        Value::Object(map) => {
            let mut keys: Vec<&String> = map.keys().collect();
            keys.sort();
            let fields: Vec<String> = keys
                .into_iter()
                .map(|k| format!("{}:{}", Value::String(k.clone()), canonical(&map[k])))
                .collect();
            format!("{{{}}}", fields.join(","))
        }
        Value::Array(items) => format!("[{}]", items.iter().map(canonical).collect::<Vec<_>>().join(",")),
        other => other.to_string(),
    }
}

// ── Keys ────────────────────────────────────────────────────────────────────

/// A fresh X25519 keypair for one sign-in: (private, public).
pub fn keypair() -> ([u8; 32], [u8; 32]) {
    let ikm: [u8; 32] = rand::random();
    let (sk, pk) = Kem::derive_keypair(&ikm);
    let private = array32(&sk.to_bytes()).expect("X25519 keys are 32 bytes");
    let public = array32(&pk.to_bytes()).expect("X25519 keys are 32 bytes");
    (private, public)
}
pub fn public_of(private: &[u8; 32]) -> Result<[u8; 32]> {
    let sk = PrivateKey::from_bytes(private).ok().context("Bad private key")?;
    array32(&<Kem as hpke::Kem>::sk_to_pk(&sk).to_bytes())
}

/// HPKE single-shot open (base mode).
pub fn open(private: &[u8; 32], sealed: &[u8], info: &str, aad: &str) -> Result<Vec<u8>> {
    ensure!(sealed.len() >= 32 + TAG, "Sealed data too short");
    let sk = PrivateKey::from_bytes(private).ok().context("Bad private key")?;
    let enc = EncappedKey::from_bytes(&sealed[..32]).ok().context("Bad sealed key")?;
    hpke::single_shot_open::<AesGcm256, HkdfSha256, Kem>(&OpModeR::Base, &sk, &enc, info.as_bytes(), &sealed[32..], aad.as_bytes())
        .ok()
        .context("This grant could not be opened with this sign-in's key")
}

/// Whether `record` carries a valid Ed25519 signature (`sig`) by `identity`.
fn verify(identity: &[u8; 32], record: &Value) -> bool {
    let Some(sig) = record["sig"].as_str().and_then(|s| unb64(s).ok()) else { return false };
    let mut body = record.clone();
    if let Some(m) = body.as_object_mut() {
        m.remove("sig");
    }
    let (Ok(key), Ok(sig)) = (
        ed25519_dalek::VerifyingKey::from_bytes(identity),
        ed25519_dalek::Signature::from_slice(&sig),
    ) else {
        return false;
    };
    key.verify_strict(canonical(&body).as_bytes(), &sig).is_ok()
}

// ── Grants (spec §7.5) ──────────────────────────────────────────────────────

/// The ID a grant is looked up by (`GET /api/keys/grants/<id>`), derived
/// from the sign-in's public key.
pub fn grant_id(public: &[u8; 32]) -> String {
    let mut h = Sha256::new();
    h.update(b"pinal-za/v1 grant-id:");
    h.update(public);
    b64(&h.finalize())
}

/// The short code Pinal's consent screen shows beside the keys it hands
/// over (za.js `confirmationCode`): the same here says they go to this app.
pub fn confirmation(public: &[u8; 32]) -> String {
    let d = Sha256::digest(public);
    let n = ((d[0] as u32) << 16 | (d[1] as u32) << 8 | d[2] as u32) % 1_000_000;
    format!("{:03} {:03}", n / 1000, n % 1000)
}

/// How a service's data is kept (spec §6): `Private`, readable only with
/// the person's keys, or `Open`, which standard mail apps reach with an
/// app password while the server opens it for them.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Mode {
    Private,
    Open,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ServiceKey {
    pub version: u64,
    /// base64url X25519 keys.
    pub public: String,
    pub private: String,
}

/// One service's keys, as granted: kept in the keychain beside the
/// account's sign-in.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Keys {
    /// The Pinal account (its subject) the keys are of.
    pub user: String,
    /// Its identity key (base64url Ed25519), which signs every key record.
    pub identity: String,
    pub service: String,
    pub mode: Mode,
    /// The service's current key version.
    pub version: u64,
    pub keys: Vec<ServiceKey>,
}
#[cfg_attr(not(test), allow(dead_code))]
impl Keys {
    pub fn newest(&self) -> u64 {
        self.keys.iter().map(|k| k.version).max().unwrap_or(0)
    }
    /// A version's private key.
    pub fn private(&self, version: u64) -> Option<[u8; 32]> {
        let k = self.keys.iter().find(|k| k.version == version)?;
        array32(&unb64(&k.private).ok()?).ok()
    }
}

/// What a grant held.
pub enum Granted {
    /// The service's keys, every signature checked.
    Keys(Keys),
    /// The grant is the account's, but it has no keys for the service: its
    /// data there isn't zero-access (Pinal Mail is opt-in).
    NotZeroAccess,
}

/// Opens a grant sealed to `device` (this sign-in's private key) for the
/// app `client_id`, and takes `service`'s keys from it.
pub fn open_grant(device: &[u8; 32], sealed: &[u8], client_id: &str, service: &str) -> Result<Granted> {
    let plain = open(device, sealed, "pinal-za/v1 grant", &format!("grant:{client_id}"))?;
    let payload: Value = serde_json::from_slice(&plain).context("Unreadable grant")?;
    ensure!(payload["v"] == 1, "Unknown grant version");
    let user = payload["user"].as_str().context("Grant without an account")?.to_owned();
    let identity_b64 = payload["identity"].as_str().context("Grant without an identity key")?.to_owned();
    let identity = array32(&unb64(&identity_b64)?)?;
    // Signed by the account, so a grant anybody else (the server included)
    // sealed to this key is refused.
    ensure!(verify(&identity, &payload), "This grant isn’t signed by your Pinal account");
    ensure!(payload["client"].as_str().is_none_or(|c| c == client_id), "This grant is for another app");
    let granted = &payload["services"][service];
    if granted.is_null() {
        return Ok(Granted::NotZeroAccess);
    }
    let mode = match granted["mode"].as_str() {
        Some("open") => Mode::Open,
        Some("private") | None => Mode::Private,
        Some(other) => bail!("Unknown mode “{other}” in this grant"),
    };
    let mut keys = Vec::new();
    for k in granted["keys"].as_array().context("No keys in this grant")? {
        let version = k["version"].as_u64().unwrap_or(0);
        let public = k["pub"].as_str().unwrap_or("");
        let private = k["priv"].as_str().unwrap_or("");
        let r = &k["record"];
        ensure!(
            r["user"] == user.as_str()
                && r["service"] == service
                && r["version"] == version
                && r["publicKey"] == public
                && verify(&identity, r),
            "A key in this grant isn’t signed by your Pinal account"
        );
        ensure!(
            public_of(&array32(&unb64(private)?)?)? == array32(&unb64(public)?)?,
            "A key in this grant doesn’t match its public half"
        );
        keys.push(ServiceKey { version, public: public.into(), private: private.into() });
    }
    ensure!(!keys.is_empty(), "No keys in this grant");
    let version = granted["version"].as_u64().unwrap_or_else(|| keys.iter().map(|k| k.version).max().unwrap_or(0));
    Ok(Granted::Keys(Keys { user, identity: identity_b64, service: service.into(), mode, version, keys }))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Made by za.js (tests/fixtures/za-vectors.json, by Pinal's
    /// zero-access/test/make-vectors.js, as Mitten's): Rust opens exactly
    /// what the browser seals, and refuses a forged grant.
    #[test]
    fn opens_what_za_js_seals() {
        let v: Value = serde_json::from_str(include_str!("../../tests/fixtures/za-vectors.json")).unwrap();
        let device = array32(&unb64(v["device"]["priv"].as_str().unwrap()).unwrap()).unwrap();
        assert_eq!(b64(&public_of(&device).unwrap()), v["device"]["pub"].as_str().unwrap());
        let grant = unb64(v["grant"].as_str().unwrap()).unwrap();
        let Granted::Keys(keys) = open_grant(&device, &grant, "test-client", "photos").unwrap() else {
            panic!("the vectors' grant has Photos keys");
        };
        assert_eq!(keys.user, "user-1");
        assert_eq!(keys.newest(), 2);
        assert!(keys.private(2).is_some());
        // Mail wasn't granted there: not zero-access, not an error.
        assert!(matches!(open_grant(&device, &grant, "test-client", MAIL).unwrap(), Granted::NotZeroAccess));
        // Sealed for another app.
        assert!(open_grant(&device, &grant, "other-client", "photos").is_err());
        // A tampered grant (a server-made key) is refused.
        let forged = unb64(v["forged_grant"].as_str().unwrap()).unwrap();
        assert!(open_grant(&device, &forged, "test-client", "photos").is_err());
    }

    #[test]
    fn keys_codes_and_canonical_json() {
        let (private, public) = keypair();
        assert_eq!(public_of(&private).unwrap(), public);
        assert_eq!(confirmation(&public).len(), 7);
        assert_eq!(unb64(&b64(&public)).unwrap(), public);
        let v: Value = serde_json::from_str(r#"{"b":1,"a":{"d":[1,"x"],"c":true}}"#).unwrap();
        assert_eq!(canonical(&v), r#"{"a":{"c":true,"d":[1,"x"]},"b":1}"#);
        // Grant ids don't depend on anything but the key.
        assert_eq!(grant_id(&public), grant_id(&public));
    }
}
