//! The keychain in the browser: what Picacho keeps in the system's keychain
//! elsewhere (an account's sign-in, PGP keys, Pinal's zero-access keys).
//!
//! Entries live in memory, shared by every thread, and are saved in the
//! browser's `localStorage` for this site, which only the page's main
//! thread can reach: the page loads them before Picacho starts and saves
//! changes a moment later ([`flush`], from the window's loop). Browser
//! storage is the site's, readable by anything running on its pages, so the
//! page's content security policy runs only Picacho's own scripts.
//!
//! The interface is keyring's `Entry`, which `manage::store` uses.
use std::collections::BTreeMap;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Mutex, MutexGuard, OnceLock};

const PREFIX: &str = "picacho-secret:";

#[derive(Debug)]
pub enum Error {
    NoEntry,
}
impl std::fmt::Display for Error {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("No such entry in the browser's storage")
    }
}
impl std::error::Error for Error {}

fn entries() -> MutexGuard<'static, BTreeMap<String, Option<String>>> {
    // `None`: removed, until the removal is saved.
    static ENTRIES: OnceLock<Mutex<BTreeMap<String, Option<String>>>> = OnceLock::new();
    ENTRIES.get_or_init(|| Mutex::new(BTreeMap::new())).lock().unwrap_or_else(|e| e.into_inner())
}
static DIRTY: AtomicBool = AtomicBool::new(false);

fn storage() -> Option<web_sys::Storage> {
    web_sys::window()?.local_storage().ok()?
}

/// Reads what earlier visits saved. Main thread, before Picacho starts.
pub fn load() {
    let Some(storage) = storage() else { return };
    let mut map = entries();
    let n = storage.length().unwrap_or(0);
    for i in 0..n {
        let Some(key) = storage.key(i).ok().flatten() else { continue };
        if let Some(id) = key.strip_prefix(PREFIX)
            && let Some(value) = storage.get_item(&key).ok().flatten()
        {
            map.insert(id.to_owned(), Some(value));
        }
    }
}

/// Saves changes since the last time. Main thread.
pub fn flush() {
    if !DIRTY.swap(false, Ordering::AcqRel) {
        return;
    }
    let Some(storage) = storage() else { return };
    let mut map = entries();
    map.retain(|id, value| {
        let key = format!("{PREFIX}{id}");
        match value {
            Some(v) => {
                let _ = storage.set_item(&key, v);
                true
            }
            None => {
                let _ = storage.remove_item(&key);
                false
            }
        }
    });
}

/// Forgets every entry (signing out of the site).
pub fn clear() {
    let mut map = entries();
    for value in map.values_mut() {
        *value = None;
    }
    DIRTY.store(true, Ordering::Release);
}

pub struct Entry {
    id: String,
}
impl Entry {
    pub fn new(_service: &str, id: &str) -> Result<Self, Error> {
        Ok(Self { id: id.to_owned() })
    }
    pub fn get_password(&self) -> Result<String, Error> {
        entries().get(&self.id).cloned().flatten().ok_or(Error::NoEntry)
    }
    pub fn set_password(&self, value: &str) -> Result<(), Error> {
        entries().insert(self.id.clone(), Some(value.to_owned()));
        DIRTY.store(true, Ordering::Release);
        Ok(())
    }
    pub fn delete_credential(&self) -> Result<(), Error> {
        let mut map = entries();
        match map.get_mut(&self.id) {
            Some(v @ Some(_)) => {
                *v = None;
                DIRTY.store(true, Ordering::Release);
                Ok(())
            }
            _ => Err(Error::NoEntry),
        }
    }
}
