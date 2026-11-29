//! Picacho in a web page (mail.pinal.tech, or any site that serves it; see
//! web/README.md). The app is the same one; this module is what the page
//! does for it, or what stands in for the computer it doesn't have:
//!
//! - `fs`: files, in memory for the visit.
//! - `secrets`: the keychain, kept in the browser's storage.
//! - `sqlite`: SQLite's mutexes and files, shared by the page's threads.
//! - `page`: the page around the canvas (its settings, loading screen,
//!   theme, sign-in and the account card).
//! - Requests to other sites go through the page's relay (web/crates/http).
pub mod fs;
pub mod page;
pub mod secrets;
pub mod sqlite;

use wasm_bindgen::JsCast;

/// Says `message` in the browser's console (a page's standard error goes nowhere).
pub fn log(message: &str) {
    web_sys::console::warn_1(&message.into());
}

/// Shows a notification with the browser's own, when the page may.
pub fn notify(title: &str, body: &str) {
    let global = js_sys::global();
    let Ok(ctor) = js_sys::Reflect::get(&global, &"Notification".into()) else {
        return;
    };
    let Some(ctor) = ctor.dyn_ref::<js_sys::Function>() else {
        return;
    };
    let granted = js_sys::Reflect::get(ctor, &"permission".into())
        .ok()
        .and_then(|p| p.as_string())
        .is_some_and(|p| p == "granted");
    if !granted {
        return;
    }
    let options = js_sys::Object::new();
    let _ = js_sys::Reflect::set(&options, &"body".into(), &body.into());
    let _ = js_sys::Reflect::set(&options, &"icon".into(), &"/icon.png".into());
    let args = js_sys::Array::of2(&title.into(), &options);
    let _ = js_sys::Reflect::construct(ctor, &args);
}

/// Opens `url` in a new tab (links, help pages). Main thread only.
pub fn open_url(url: &str) -> std::io::Result<()> {
    let Some(window) = web_sys::window() else {
        return Err(std::io::Error::other("Links open from the page's main thread"));
    };
    window
        .open_with_url_and_target_and_features(url, "_blank", "noopener")
        .map(|_| ())
        .map_err(|_| std::io::Error::other("The browser didn't open the link"))
}
